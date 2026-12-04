#![forbid(unsafe_code)]
//! Comprehensive regression tests for all 22 verified findings in `tools/wtime-component-host/`:
//! - #1: Core Wasm exceptions cannot cross flat scalar component boundaries into caller `try_table`.
//! - #2: `may_leave` enforced across `cabi_realloc` and `post-return` (sync, typed, async, flat).
//! - #3: 7-arg `i32` component export + `TypedComponentFunc::call_async` `cabi_realloc`/`post-return`
//!   suspend cooperatively under `call_async`.
//! - #4: `call_async` on a re-exported async host function invokes its async callback directly.
//! - #5: Dropping/cancelling a pending async host call receiving `own<R>` leaves zero leaked handles.
//! - #6: Deterministic monotonic clock (`auto_step = 0`) completes async `pollable.block` cleanly.
//! - #7: Nonblocking TCP output streams buffer under backpressure (> 2 MiB) with zero dropped bytes.
//! - #8: Published `wasi:http/types@0.2.0` 39-case `error-code` (unit-tested in `src/wasi_http.rs`).
//! - #9: TCP `start-bind` does not listen prematurely, `set-listen-backlog-size` checks state, and
//!   `start-connect` rejects explicitly bound local endpoints instead of dropping them.
//! - #10: TCP socket quota stays held until derived `input-stream`/`output-stream` handles drop.
//! - #11: UDP `stream(None)` disassociates old peer and invalidates earlier stream pairs.
//! - #12: UDP `outgoing-datagram-stream.send` enforces `check-send` permits.
//! - #13: HTTP client skips `1xx` informational responses (`103 Early Hints` -> `200 OK`).
//! - #14: HTTP server obeys RFC 9110 framing/no-body rules for `HEAD` and `204 No Content`.
//! - #15: Incoming chunked request trailers and outgoing request/response trailers roundtrip cleanly.
//! - #16: Unfinished HTTP request body fails on timeout/abort instead of sending a partial prefix.
//! - #17: HTTP `first-byte-timeout` and `between-bytes-timeout` are enforced independently.
//! - #18: HTTP/1.1 requests with missing or duplicate `Host` header get `400 Bad Request`.
//! - #19: Completed HTTP requests release their in-flight quota even while the future is retained.
//! - #20: `wasi:random/insecure*` state is isolated per Store even when sharing one linker.
//! - #21: HTTP server honors configured `max_http_headers` > 256 without failing with 500.
//! - #22: `wtime-run serve` rejects invalid `--dir`/`--ro-dir` preopens (unit-tested in `src/main.rs`).

use std::future::Future;
use std::io::{Read, Write};
use std::net::{SocketAddr, TcpListener, TcpStream, UdpSocket};
use std::pin::Pin;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::task::{Context, Poll, Waker};
use std::thread;
use std::time::{Duration, Instant};

use wtime_aot_host::{Config, Engine, Store};
use wtime_component_host::{
    AsyncComponentRuntime, COMPONENT_HEADER, CORE_WASM_HEADER, ComponentFuncType, ComponentVal,
    HttpServerConfig, NativeComponent, NativeComponentLinker, NativeResourceDestructor,
    TypedComponentFunc, ValType, WASI_CLOCKS_MONOTONIC, WASI_HTTP_INCOMING_HANDLER,
    WASI_HTTP_OUTGOING_HANDLER, WASI_HTTP_TYPES, WASI_IO_POLL, WASI_IO_STREAMS,
    WASI_RANDOM_INSECURE, WASI_RANDOM_INSECURE_SEED, WASI_SOCKETS_INSTANCE_NETWORK,
    WASI_SOCKETS_TCP, WASI_SOCKETS_TCP_CREATE_SOCKET, WASI_SOCKETS_UDP,
    WASI_SOCKETS_UDP_CREATE_SOCKET, WasiHostCtx, WasiHostCtxBuilder, WasiNetPolicy, WasiP2Config,
    add_wasi_p2_with_config_async_to_linker, add_wasi_p2_with_config_to_linker, block_on,
    serve_wasi_http,
};
use wtime_wasi_host::{DeterministicClock, WasiClock};

// =============================================================================
// Minimal Zero-Dep Core Wasm & Component Builders
// =============================================================================

const CORE_I32: u8 = 0x7f;

const COMP_BOOL: u8 = 0x7f;
const COMP_S32: u8 = 0x7a;
const COMP_U32: u8 = 0x79;
const COMP_STRING: u8 = 0x73;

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

#[derive(Clone, Copy)]
enum CoreImportKind {
    Func(u32),
    Memory(u32),
}

type CoreFuncDef = (u32, Vec<(u32, u8)>, Vec<u8>);

#[derive(Default)]
struct CoreMod {
    types: Vec<(Vec<u8>, Vec<u8>)>,
    imports: Vec<(String, String, CoreImportKind)>,
    funcs: Vec<CoreFuncDef>,
    has_memory: Option<u32>,
    tags: Vec<u32>,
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

    fn import_func(&mut self, module: &str, name: &str, type_idx: u32) -> u32 {
        let idx = self
            .imports
            .iter()
            .filter(|(_, _, k)| matches!(k, CoreImportKind::Func(_)))
            .count() as u32;
        self.imports.push((
            module.to_owned(),
            name.to_owned(),
            CoreImportKind::Func(type_idx),
        ));
        idx
    }

    fn import_memory(&mut self, module: &str, name: &str, min_pages: u32) {
        self.imports.push((
            module.to_owned(),
            name.to_owned(),
            CoreImportKind::Memory(min_pages),
        ));
    }

    fn func(&mut self, type_idx: u32, locals: &[(u32, u8)], body: Vec<u8>) -> u32 {
        let imported = self
            .imports
            .iter()
            .filter(|(_, _, k)| matches!(k, CoreImportKind::Func(_)))
            .count() as u32;
        let idx = imported + self.funcs.len() as u32;
        self.funcs.push((type_idx, locals.to_vec(), body));
        idx
    }

    fn memory(&mut self, pages: u32) {
        self.has_memory = Some(pages);
    }

    fn tag(&mut self, type_idx: u32) -> u32 {
        let idx = self.tags.len() as u32;
        self.tags.push(type_idx);
        idx
    }

    fn global_i32_mut(&mut self, init: i32) -> u32 {
        let idx = self.globals.len() as u32;
        let mut expr = Vec::new();
        push_i32_const(&mut expr, init);
        expr.push(0x0b);
        self.globals.push((CORE_I32, true, expr));
        idx
    }

    fn export_func(&mut self, name: &str, idx: u32) {
        self.exports.push((name.to_owned(), 0x00, idx));
    }

    fn export_memory(&mut self, name: &str) {
        self.exports.push((name.to_owned(), 0x02, 0));
    }

    fn data(&mut self, offset: u32, bytes: &[u8]) {
        self.data.push((offset, bytes.to_vec()));
    }

    fn add_bump_realloc(&mut self, start: i32) -> u32 {
        let g = self.global_i32_mut(start);
        let ty = self.ty(&[CORE_I32, CORE_I32, CORE_I32, CORE_I32], &[CORE_I32]);
        let mut body = Vec::new();
        // ptr = (g + align - 1) & !(align - 1); g = ptr + new_size; return ptr
        push_global_get(&mut body, g);
        push_local_get(&mut body, 2);
        push_i32_const(&mut body, 1);
        body.push(0x6b); // sub
        body.push(0x6a); // add
        push_local_get(&mut body, 2);
        push_i32_const(&mut body, 1);
        body.push(0x6b);
        push_i32_const(&mut body, -1);
        body.push(0x73); // xor
        body.push(0x71); // and
        push_local_set(&mut body, 4);
        push_local_get(&mut body, 4);
        push_local_get(&mut body, 3);
        body.push(0x6a);
        push_global_set(&mut body, g);
        push_local_get(&mut body, 4);
        body.push(0x0b);
        let idx = self.func(ty, &[(1, CORE_I32)], body);
        self.export_func("cabi_realloc", idx);
        idx
    }

    fn finish(self) -> Vec<u8> {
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
            for (m, n, k) in &self.imports {
                push_str(&mut s, m);
                push_str(&mut s, n);
                match k {
                    CoreImportKind::Func(t) => {
                        s.push(0x00);
                        push_leb_u32(&mut s, *t);
                    }
                    CoreImportKind::Memory(min) => {
                        s.push(0x02);
                        s.push(0x00);
                        push_leb_u32(&mut s, *min);
                    }
                }
            }
            push_section(&mut out, 2, &s);
        }
        if !self.funcs.is_empty() {
            let mut s = Vec::new();
            push_leb_u32(&mut s, self.funcs.len() as u32);
            for (t, _, _) in &self.funcs {
                push_leb_u32(&mut s, *t);
            }
            push_section(&mut out, 3, &s);
        }
        if let Some(pages) = self.has_memory {
            let mut s = Vec::new();
            push_leb_u32(&mut s, 1);
            s.push(0x00);
            push_leb_u32(&mut s, pages);
            push_section(&mut out, 5, &s);
        }
        if !self.tags.is_empty() {
            let mut s = Vec::new();
            push_leb_u32(&mut s, self.tags.len() as u32);
            for &ty in &self.tags {
                s.push(0x00); // exception attribute
                push_leb_u32(&mut s, ty);
            }
            push_section(&mut out, 13, &s);
        }
        if !self.globals.is_empty() {
            let mut s = Vec::new();
            push_leb_u32(&mut s, self.globals.len() as u32);
            for (vt, mutable, init) in &self.globals {
                s.push(*vt);
                s.push(u8::from(*mutable));
                s.extend_from_slice(init);
            }
            push_section(&mut out, 6, &s);
        }
        if !self.exports.is_empty() {
            let mut s = Vec::new();
            push_leb_u32(&mut s, self.exports.len() as u32);
            for (n, k, idx) in &self.exports {
                push_str(&mut s, n);
                s.push(*k);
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
            for (off, bytes) in &self.data {
                s.push(0x00);
                push_i32_const(&mut s, *off as i32);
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
    Prim(u8),
    Idx(u32),
}

impl ValTypeEnc {
    fn encode(self, out: &mut Vec<u8>) {
        match self {
            Self::Prim(b) => out.push(b),
            Self::Idx(i) => push_s33(out, i64::from(i)),
        }
    }
}

#[derive(Clone, Copy)]
enum CanonOptEnc {
    Utf8,
    Memory(u32),
    Realloc(u32),
    PostReturn(u32),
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
            Self::PostReturn(f) => {
                out.push(0x05);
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
    core_memories: u32,
    components: u32,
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
            core_memories: 0,
            components: 0,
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

    fn nested_component(&mut self, comp: &[u8]) -> u32 {
        push_section(&mut self.bytes, 4, comp);
        let idx = self.components;
        self.components += 1;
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

    fn instantiate_component(&mut self, comp_idx: u32, args: &[(&str, u8, u32)]) -> u32 {
        let mut s = Vec::new();
        push_leb_u32(&mut s, 1);
        s.push(0x00);
        push_leb_u32(&mut s, comp_idx);
        push_leb_u32(&mut s, args.len() as u32);
        for (name, sort, idx) in args {
            push_str(&mut s, name);
            s.push(*sort);
            push_leb_u32(&mut s, *idx);
        }
        push_section(&mut self.bytes, 5, &s);
        let idx = self.instances;
        self.instances += 1;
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

    fn alias_core_func(&mut self, core_inst: u32, name: &str) -> u32 {
        let mut s = Vec::new();
        push_leb_u32(&mut s, 1);
        s.push(0x00);
        s.push(0x00);
        s.push(0x01);
        push_leb_u32(&mut s, core_inst);
        push_str(&mut s, name);
        push_section(&mut self.bytes, 6, &s);
        let idx = self.core_funcs;
        self.core_funcs += 1;
        idx
    }

    fn alias_core_memory(&mut self, core_inst: u32, name: &str) -> u32 {
        let mut s = Vec::new();
        push_leb_u32(&mut s, 1);
        s.push(0x00);
        s.push(0x02);
        s.push(0x01);
        push_leb_u32(&mut s, core_inst);
        push_str(&mut s, name);
        push_section(&mut self.bytes, 6, &s);
        let idx = self.core_memories;
        self.core_memories += 1;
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

    fn instance_type_with_resources(&mut self, resources: &[&str]) -> u32 {
        let mut s = Vec::new();
        push_leb_u32(&mut s, 1);
        s.push(0x42);
        push_leb_u32(&mut s, resources.len() as u32);
        for name in resources {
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

    fn own_type(&mut self, res_type_idx: u32) -> u32 {
        let mut s = Vec::new();
        push_leb_u32(&mut s, 1);
        s.push(0x69);
        push_leb_u32(&mut s, res_type_idx);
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
        for (name, vt) in params {
            push_str(&mut s, name);
            vt.encode(&mut s);
        }
        match result {
            Some(vt) => {
                s.push(0x00);
                vt.encode(&mut s);
            }
            None => {
                s.push(0x01);
                push_leb_u32(&mut s, 0);
            }
        }
        push_section(&mut self.bytes, 7, &s);
        let idx = self.types;
        self.types += 1;
        idx
    }

    fn import_interface(&mut self, name: &str, inst_type_idx: u32) -> u32 {
        let mut s = Vec::new();
        push_leb_u32(&mut s, 1);
        s.push(0x01);
        push_str(&mut s, name);
        s.push(0x05);
        push_leb_u32(&mut s, inst_type_idx);
        push_section(&mut self.bytes, 10, &s);
        let idx = self.instances;
        self.instances += 1;
        idx
    }

    fn import_func(&mut self, name: &str, func_type_idx: u32) -> u32 {
        let mut s = Vec::new();
        push_leb_u32(&mut s, 1);
        s.push(0x00);
        push_str(&mut s, name);
        s.push(0x01);
        push_leb_u32(&mut s, func_type_idx);
        push_section(&mut self.bytes, 10, &s);
        let idx = self.funcs;
        self.funcs += 1;
        idx
    }

    fn import_resource(&mut self, name: &str) -> u32 {
        let mut s = Vec::new();
        push_leb_u32(&mut s, 1);
        s.push(0x00);
        push_str(&mut s, name);
        s.push(0x03);
        s.push(0x01);
        push_section(&mut self.bytes, 10, &s);
        let idx = self.types;
        self.types += 1;
        idx
    }

    fn canon_lift(&mut self, core_func: u32, opts: &[CanonOptEnc], func_type: u32) -> u32 {
        let mut s = Vec::new();
        push_leb_u32(&mut s, 1);
        s.push(0x00);
        s.push(0x00);
        push_leb_u32(&mut s, core_func);
        push_leb_u32(&mut s, opts.len() as u32);
        for o in opts {
            o.encode(&mut s);
        }
        push_leb_u32(&mut s, func_type);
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

    fn lift_core(&mut self, ci: u32, name: &str, opts: &[CanonOptEnc], func_type: u32) -> u32 {
        let cf = self.alias_core_func(ci, name);
        self.canon_lift(cf, opts, func_type)
    }

    fn lower_iface(&mut self, iface: u32, name: &str, opts: &[CanonOptEnc]) -> u32 {
        let f = self.alias_instance_func(iface, name);
        self.canon_lower(f, opts)
    }

    fn export_func(&mut self, name: &str, func_idx: u32) {
        let mut s = Vec::new();
        push_leb_u32(&mut s, 1);
        s.push(0x00);
        push_str(&mut s, name);
        s.push(0x01);
        push_leb_u32(&mut s, func_idx);
        s.push(0x00);
        push_section(&mut self.bytes, 11, &s);
        self.funcs += 1;
    }

    fn export_interface(&mut self, name: &str, inst_idx: u32) {
        let mut s = Vec::new();
        push_leb_u32(&mut s, 1);
        s.push(0x01);
        push_str(&mut s, name);
        s.push(0x05);
        push_leb_u32(&mut s, inst_idx);
        s.push(0x00);
        push_section(&mut self.bytes, 11, &s);
        self.instances += 1;
    }
}

/// Builds a lightweight passthrough component that imports and re-exports the specified WASI
/// interfaces so tests can invoke any WASI method directly on a real `NativeComponentInstance`.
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

fn extract_ipv4_port(val: &ComponentVal) -> u16 {
    let ComponentVal::Variant {
        payload: Some(p), ..
    } = val
    else {
        panic!("expected ipv4 variant, got {val:?}");
    };
    let ComponentVal::Record(fields) = p.as_ref() else {
        panic!("expected ipv4 record");
    };
    let ComponentVal::U16(port) = fields[0].1 else {
        panic!("expected port u16");
    };
    port
}

fn variant_disc(val: &ComponentVal) -> u32 {
    match val {
        ComponentVal::Variant { discriminant, .. } | ComponentVal::Enum { discriminant, .. } => {
            *discriminant
        }
        other => panic!("expected variant or enum, got {other:?}"),
    }
}

struct YieldOnce {
    yielded: bool,
    value: u32,
}

impl Future for YieldOnce {
    type Output = u32;
    fn poll(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<u32> {
        if !self.yielded {
            self.yielded = true;
            cx.waker().wake_by_ref();
            Poll::Pending
        } else {
            Poll::Ready(self.value)
        }
    }
}

struct PendingForever;
impl Future for PendingForever {
    type Output = ();
    fn poll(self: Pin<&mut Self>, _cx: &mut Context<'_>) -> Poll<()> {
        Poll::Pending
    }
}

// =============================================================================
// Finding #1: Core Wasm exceptions CANNOT cross flat scalar component boundaries
// =============================================================================

#[test]
fn finding_1_core_wasm_exception_cannot_cross_flat_scalar_component_boundary() {
    let mut cfg = Config::new();
    cfg.wasm_exceptions(true);
    let engine = Engine::new(&cfg).unwrap();

    // Inner Component B: exports `throw_s32(s32) -> s32` (DirectIdentical) and
    // `throw_bool(bool) -> bool` (UnboxedNormalized), both throwing core Wasm tag 0.
    let comp_b = {
        let mut m = CoreMod::new();
        let ty_tag = m.ty(&[], &[]);
        let tag_boom = m.tag(ty_tag);
        let ty_i32_i32 = m.ty(&[CORE_I32], &[CORE_I32]);
        let mut throw_body = vec![0x08];
        push_leb_u32(&mut throw_body, tag_boom);
        push_i32_const(&mut throw_body, 0);
        throw_body.push(0x0b);
        let f_s32 = m.func(ty_i32_i32, &[], throw_body.clone());
        let f_bool = m.func(ty_i32_i32, &[], throw_body);
        m.export_func("throw_s32", f_s32);
        m.export_func("throw_bool", f_bool);

        let mut cb = CompBuilder::new();
        let cm = cb.core_module(&m.finish());
        let ci = cb.instantiate_core(cm, &[]);
        let t_s32 = cb.func_type(
            &[("x", ValTypeEnc::Prim(COMP_S32))],
            Some(ValTypeEnc::Prim(COMP_S32)),
        );
        let t_bool = cb.func_type(
            &[("x", ValTypeEnc::Prim(COMP_BOOL))],
            Some(ValTypeEnc::Prim(COMP_BOOL)),
        );
        let l_s32 = cb.lift_core(ci, "throw_s32", &[], t_s32);
        let l_bool = cb.lift_core(ci, "throw_bool", &[], t_bool);
        cb.export_func("throw-s32", l_s32);
        cb.export_func("throw-bool", l_bool);
        cb.finish()
    };

    // Outer Component A: wraps calls to B inside `try_table (catch_all $handler)` returning 999
    // if an exception is ever caught.
    let comp_a = {
        let mut m = CoreMod::new();
        let ty_i32_i32 = m.ty(&[CORE_I32], &[CORE_I32]);
        let imp_s32 = m.import_func("b", "throw_s32", ty_i32_i32);
        let imp_bool = m.import_func("b", "throw_bool", ty_i32_i32);

        let make_catcher = |callee: u32| {
            let mut body = Vec::new();
            body.extend_from_slice(&[0x02, 0x40]); // block $handler
            body.extend_from_slice(&[0x1f, 0x40, 0x01, 0x02, 0x00]); // try_table (catch_all 0)
            push_local_get(&mut body, 0);
            push_call(&mut body, callee);
            body.push(0x0f); // return
            body.push(0x0b); // end try_table
            body.push(0x0b); // end block $handler
            push_i32_const(&mut body, 999);
            body.push(0x0b); // end func
            body
        };

        let f_try_s32 = m.func(ty_i32_i32, &[], make_catcher(imp_s32));
        let f_try_bool = m.func(ty_i32_i32, &[], make_catcher(imp_bool));
        m.export_func("try_s32", f_try_s32);
        m.export_func("try_bool", f_try_bool);

        let mut cb = CompBuilder::new();
        let t_s32 = cb.func_type(
            &[("x", ValTypeEnc::Prim(COMP_S32))],
            Some(ValTypeEnc::Prim(COMP_S32)),
        );
        let t_bool = cb.func_type(
            &[("x", ValTypeEnc::Prim(COMP_BOOL))],
            Some(ValTypeEnc::Prim(COMP_BOOL)),
        );
        let f_b_s32 = cb.import_func("b-s32", t_s32);
        let f_b_bool = cb.import_func("b-bool", t_bool);
        let low_s32 = cb.canon_lower(f_b_s32, &[]);
        let low_bool = cb.canon_lower(f_b_bool, &[]);
        let bag_b = cb.core_instance_from_exports(&[
            ("throw_s32", 0x00, low_s32),
            ("throw_bool", 0x00, low_bool),
        ]);
        let cm = cb.core_module(&m.finish());
        let ci = cb.instantiate_core(cm, &[("b", bag_b)]);
        let l_s32 = cb.lift_core(ci, "try_s32", &[], t_s32);
        let l_bool = cb.lift_core(ci, "try_bool", &[], t_bool);
        cb.export_func("try-s32", l_s32);
        cb.export_func("try-bool", l_bool);
        cb.finish()
    };

    // Composed top-level component wiring B -> A.
    let mut top = CompBuilder::new();
    let nc_b = top.nested_component(&comp_b);
    let nc_a = top.nested_component(&comp_a);
    let inst_b = top.instantiate_component(nc_b, &[]);
    let fn_b_s32 = top.alias_instance_func(inst_b, "throw-s32");
    let fn_b_bool = top.alias_instance_func(inst_b, "throw-bool");
    let inst_a = top.instantiate_component(
        nc_a,
        &[("b-s32", 0x01, fn_b_s32), ("b-bool", 0x01, fn_b_bool)],
    );
    let fn_try_s32 = top.alias_instance_func(inst_a, "try-s32");
    let fn_try_bool = top.alias_instance_func(inst_a, "try-bool");
    top.export_func("try-s32", fn_try_s32);
    top.export_func("try-bool", fn_try_bool);

    let comp = NativeComponent::from_binary(&engine, &top.finish()).unwrap();
    let linker = NativeComponentLinker::<()>::new(&engine);
    let mut store = Store::new(&engine, ());
    let inst = linker.instantiate(&mut store, &comp).unwrap();

    let err_s32 = inst
        .call(&mut store, "try-s32", &[ComponentVal::S32(1)])
        .expect_err("DirectIdentical flat scalar boundary MUST trap uncaught core exception");
    assert!(
        err_s32
            .to_string()
            .contains("uncaught core WebAssembly exception"),
        "unexpected error for try-s32: {err_s32}"
    );

    let err_bool = inst
        .call(&mut store, "try-bool", &[ComponentVal::Bool(true)])
        .expect_err("UnboxedNormalized flat scalar boundary MUST trap uncaught core exception");
    assert!(
        err_bool
            .to_string()
            .contains("uncaught core WebAssembly exception"),
        "unexpected error for try-bool: {err_bool}"
    );
}

// =============================================================================
// Finding #2: `may_leave` enforced during `cabi_realloc` AND `post-return`
// =============================================================================

#[test]
fn finding_2_may_leave_blocks_lowered_imports_inside_realloc_and_post_return() {
    let engine = Engine::new(&Config::new()).unwrap();

    // Component with toggleable globals:
    // - g_realloc_leave == 1 -> cabi_realloc calls lowered import `ping`
    // - g_post_leave == 1 -> post_return calls lowered import `ping`
    let mut m = CoreMod::new();
    m.memory(1);
    m.export_memory("memory");
    let ty_void_i32 = m.ty(&[], &[CORE_I32]);
    let ty_i32_void = m.ty(&[CORE_I32], &[]);
    let ty_i32_i32_i32 = m.ty(&[CORE_I32, CORE_I32], &[CORE_I32]);
    let ty_realloc = m.ty(&[CORE_I32, CORE_I32, CORE_I32, CORE_I32], &[CORE_I32]);

    let imp_ping = m.import_func("host", "ping", ty_void_i32);
    let g_heap = m.global_i32_mut(1024);
    let g_realloc_leave = m.global_i32_mut(0);
    let g_post_leave = m.global_i32_mut(0);

    // realloc: if g_realloc_leave != 0 { drop(call ping); } bump alloc
    let mut realloc_body = Vec::new();
    push_global_get(&mut realloc_body, g_realloc_leave);
    realloc_body.extend_from_slice(&[0x04, 0x40]); // if
    push_call(&mut realloc_body, imp_ping);
    realloc_body.push(0x1a); // drop
    realloc_body.push(0x0b); // end if
    push_global_get(&mut realloc_body, g_heap);
    push_local_set(&mut realloc_body, 4);
    push_local_get(&mut realloc_body, 4);
    push_local_get(&mut realloc_body, 3);
    realloc_body.push(0x6a);
    push_global_set(&mut realloc_body, g_heap);
    push_local_get(&mut realloc_body, 4);
    realloc_body.push(0x0b);
    let f_realloc = m.func(ty_realloc, &[(1, CORE_I32)], realloc_body);

    // post_return(i32): if g_post_leave != 0 { drop(call ping); }
    let mut pr_body = Vec::new();
    push_global_get(&mut pr_body, g_post_leave);
    pr_body.extend_from_slice(&[0x04, 0x40]);
    push_call(&mut pr_body, imp_ping);
    pr_body.push(0x1a);
    pr_body.push(0x0b);
    pr_body.push(0x0b);
    let f_post = m.func(ty_i32_void, &[], pr_body);

    // echo_len(ptr, len) -> len + call ping()
    let mut echo_body = Vec::new();
    push_local_get(&mut echo_body, 1);
    push_call(&mut echo_body, imp_ping);
    echo_body.push(0x6a);
    echo_body.push(0x0b);
    let f_echo = m.func(ty_i32_i32_i32, &[], echo_body);

    // set_modes(r_mode, p_mode) -> ()
    let ty_set = m.ty(&[CORE_I32, CORE_I32], &[]);
    let mut set_body = Vec::new();
    push_local_get(&mut set_body, 0);
    push_global_set(&mut set_body, g_realloc_leave);
    push_local_get(&mut set_body, 1);
    push_global_set(&mut set_body, g_post_leave);
    set_body.push(0x0b);
    let f_set = m.func(ty_set, &[], set_body);

    m.export_func("cabi_realloc", f_realloc);
    m.export_func("post_ret", f_post);
    m.export_func("echo_len", f_echo);
    m.export_func("set_modes", f_set);

    let mut cb = CompBuilder::new();
    let t_ping = cb.func_type(&[], Some(ValTypeEnc::Prim(COMP_U32)));
    let f_ping = cb.import_func("ping", t_ping);
    let low_ping = cb.canon_lower(f_ping, &[]);
    let bag_host = cb.core_instance_from_exports(&[("ping", 0x00, low_ping)]);
    let cm = cb.core_module(&m.finish());
    let ci = cb.instantiate_core(cm, &[("host", bag_host)]);
    let mem = cb.alias_core_memory(ci, "memory");
    let realloc = cb.alias_core_func(ci, "cabi_realloc");
    let post_ret = cb.alias_core_func(ci, "post_ret");

    let t_echo = cb.func_type(
        &[("s", ValTypeEnc::Prim(COMP_STRING))],
        Some(ValTypeEnc::Prim(COMP_U32)),
    );
    let t_set = cb.func_type(
        &[
            ("r", ValTypeEnc::Prim(COMP_U32)),
            ("p", ValTypeEnc::Prim(COMP_U32)),
        ],
        None,
    );
    let lf_echo = cb.lift_core(
        ci,
        "echo_len",
        &[
            CanonOptEnc::Utf8,
            CanonOptEnc::Memory(mem),
            CanonOptEnc::Realloc(realloc),
            CanonOptEnc::PostReturn(post_ret),
        ],
        t_echo,
    );
    let lf_set = cb.lift_core(ci, "set_modes", &[], t_set);
    cb.export_func("echo-len", lf_echo);
    cb.export_func("set-modes", lf_set);

    let comp = NativeComponent::from_binary(&engine, &cb.finish()).unwrap();
    let mut linker = NativeComponentLinker::<()>::new(&engine);
    linker
        .func(
            "ping",
            ComponentFuncType::new(vec![], Some(ValType::U32)),
            |_ctx, _args| Ok(Some(ComponentVal::U32(100))),
        )
        .unwrap();

    let mut store = Store::new(&engine, ());
    let inst = linker.instantiate(&mut store, &comp).unwrap();
    let typed_echo: TypedComponentFunc<&str, u32> =
        inst.get_typed_func(&store, "echo-len").unwrap();
    let typed_set: TypedComponentFunc<(u32, u32), ()> =
        inst.get_typed_func(&store, "set-modes").unwrap();

    // Baseline: both modes disabled -> normal call works.
    assert_eq!(typed_echo.call(&mut store, "hello").unwrap(), 105);

    // Mode 1: cabi_realloc calls lowered import -> MUST trap on boxed, typed, AND async!
    typed_set.call(&mut store, (1, 0)).unwrap();
    let err_box = inst
        .call(
            &mut store,
            "echo-len",
            &[ComponentVal::String("abc".into())],
        )
        .unwrap_err();
    assert!(
        err_box
            .to_string()
            .contains("cannot leave component instance"),
        "boxed call realloc error: {err_box}"
    );
    let err_typed = typed_echo.call(&mut store, "abc").unwrap_err();
    assert!(
        err_typed
            .to_string()
            .contains("cannot leave component instance"),
        "typed call realloc error: {err_typed}"
    );
    let err_async = block_on(typed_echo.call_async(&mut store, "abc")).unwrap_err();
    assert!(
        err_async
            .to_string()
            .contains("cannot leave component instance"),
        "async typed call realloc error: {err_async}"
    );

    // Restore normal mode -> may_leave MUST be restored to true!
    typed_set.call(&mut store, (0, 0)).unwrap();
    assert_eq!(typed_echo.call(&mut store, "ok").unwrap(), 102);

    // Mode 2: post-return calls lowered import -> MUST trap on boxed, typed, AND async!
    typed_set.call(&mut store, (0, 1)).unwrap();
    let err_pr_box = inst
        .call(&mut store, "echo-len", &[ComponentVal::String("xy".into())])
        .unwrap_err();
    assert!(
        err_pr_box
            .to_string()
            .contains("cannot leave component instance"),
        "boxed call post-return error: {err_pr_box}"
    );
    let err_pr_typed = typed_echo.call(&mut store, "xy").unwrap_err();
    assert!(
        err_pr_typed
            .to_string()
            .contains("cannot leave component instance"),
        "typed call post-return error: {err_pr_typed}"
    );
    let err_pr_async = block_on(typed_echo.call_async(&mut store, "xy")).unwrap_err();
    assert!(
        err_pr_async
            .to_string()
            .contains("cannot leave component instance"),
        "async typed call post-return error: {err_pr_async}"
    );

    // Restore normal mode again -> subsequent call succeeds!
    typed_set.call(&mut store, (0, 0)).unwrap();
    assert_eq!(
        block_on(typed_echo.call_async(&mut store, "done")).unwrap(),
        104
    );
}

// =============================================================================
// Finding #3: 7-arg `i32` export & typed async `cabi_realloc`/`post-return`
// =============================================================================

#[test]
fn finding_3_seven_arg_call_async_and_typed_async_realloc_post_return_suspend() {
    let mut cfg = Config::new();
    cfg.consume_fuel(true);
    let engine = Engine::new(&cfg).unwrap();

    // Module exporting:
    // - sum7(a0..a6) -> calls async host `bump(sum)` (7 i32 params!)
    // - str_work(ptr, len) -> len, with looping `cabi_realloc` and `post_ret` that consume fuel
    let mut m = CoreMod::new();
    m.memory(1);
    m.export_memory("memory");
    let ty_i32_i32 = m.ty(&[CORE_I32], &[CORE_I32]);
    let ty_7 = m.ty(&[CORE_I32; 7], &[CORE_I32]);
    let ty_realloc = m.ty(&[CORE_I32, CORE_I32, CORE_I32, CORE_I32], &[CORE_I32]);
    let ty_i32_void = m.ty(&[CORE_I32], &[]);
    let ty_i32_i32_i32 = m.ty(&[CORE_I32, CORE_I32], &[CORE_I32]);

    let imp_bump = m.import_func("host", "bump", ty_i32_i32);
    let g_heap = m.global_i32_mut(1024);

    // sum7: sum all 7 args then call async `bump`
    let mut s7 = Vec::new();
    push_local_get(&mut s7, 0);
    for i in 1..7 {
        push_local_get(&mut s7, i);
        s7.push(0x6a);
    }
    push_call(&mut s7, imp_bump);
    s7.push(0x0b);
    let f_sum7 = m.func(ty_7, &[], s7);

    // Fuel-burning helper loop (200 iterations) embedded in realloc and post-return.
    let push_burn_loop = |body: &mut Vec<u8>, counter_local: u32| {
        push_i32_const(body, 200);
        push_local_set(body, counter_local);
        body.extend_from_slice(&[0x03, 0x40]); // loop
        push_local_get(body, counter_local);
        push_i32_const(body, 1);
        body.push(0x6b);
        body.push(0x22); // local.tee
        push_leb_u32(body, counter_local);
        body.extend_from_slice(&[0x0d, 0x00]); // br_if 0
        body.push(0x0b); // end loop
    };

    let mut r_body = Vec::new();
    push_burn_loop(&mut r_body, 5);
    push_global_get(&mut r_body, g_heap);
    push_local_set(&mut r_body, 4);
    push_local_get(&mut r_body, 4);
    push_local_get(&mut r_body, 3);
    r_body.push(0x6a);
    push_global_set(&mut r_body, g_heap);
    push_local_get(&mut r_body, 4);
    r_body.push(0x0b);
    let f_realloc = m.func(ty_realloc, &[(2, CORE_I32)], r_body);

    let mut pr_body = Vec::new();
    push_burn_loop(&mut pr_body, 1);
    pr_body.push(0x0b);
    let f_post = m.func(ty_i32_void, &[(1, CORE_I32)], pr_body);

    let mut str_body = Vec::new();
    push_local_get(&mut str_body, 1);
    str_body.push(0x0b);
    let f_str = m.func(ty_i32_i32_i32, &[], str_body);

    let mut pass_body = Vec::new();
    push_local_get(&mut pass_body, 0);
    pass_body.push(0x0b);
    let f_pass = m.func(ty_i32_i32, &[], pass_body);

    m.export_func("sum7", f_sum7);
    m.export_func("cabi_realloc", f_realloc);
    m.export_func("post_ret", f_post);
    m.export_func("str_len", f_str);
    m.export_func("bump_pass", f_pass);

    let mut cb = CompBuilder::new();
    let t_bump = cb.func_type(
        &[("x", ValTypeEnc::Prim(COMP_U32))],
        Some(ValTypeEnc::Prim(COMP_U32)),
    );
    let f_bump = cb.import_func("bump", t_bump);
    let low_bump = cb.canon_lower(f_bump, &[]);
    let bag_host = cb.core_instance_from_exports(&[("bump", 0x00, low_bump)]);
    let cm = cb.core_module(&m.finish());
    let ci = cb.instantiate_core(cm, &[("host", bag_host)]);
    let mem = cb.alias_core_memory(ci, "memory");
    let realloc = cb.alias_core_func(ci, "cabi_realloc");
    let post_ret = cb.alias_core_func(ci, "post_ret");

    let t_sum7 = cb.func_type(
        &[
            ("a", ValTypeEnc::Prim(COMP_U32)),
            ("b", ValTypeEnc::Prim(COMP_U32)),
            ("c", ValTypeEnc::Prim(COMP_U32)),
            ("d", ValTypeEnc::Prim(COMP_U32)),
            ("e", ValTypeEnc::Prim(COMP_U32)),
            ("f", ValTypeEnc::Prim(COMP_U32)),
            ("g", ValTypeEnc::Prim(COMP_U32)),
        ],
        Some(ValTypeEnc::Prim(COMP_U32)),
    );
    let t_str = cb.func_type(
        &[("s", ValTypeEnc::Prim(COMP_STRING))],
        Some(ValTypeEnc::Prim(COMP_U32)),
    );
    let lf_sum7 = cb.lift_core(ci, "sum7", &[], t_sum7);
    let lf_str_realloc_only = cb.lift_core(
        ci,
        "str_len",
        &[
            CanonOptEnc::Utf8,
            CanonOptEnc::Memory(mem),
            CanonOptEnc::Realloc(realloc),
        ],
        t_str,
    );
    let t_u32_to_u32 = cb.func_type(
        &[("x", ValTypeEnc::Prim(COMP_U32))],
        Some(ValTypeEnc::Prim(COMP_U32)),
    );
    let lf_post_only = cb.lift_core(
        ci,
        "bump_pass",
        &[CanonOptEnc::PostReturn(post_ret)],
        t_u32_to_u32,
    );
    let lf_str = cb.lift_core(
        ci,
        "str_len",
        &[
            CanonOptEnc::Utf8,
            CanonOptEnc::Memory(mem),
            CanonOptEnc::Realloc(realloc),
            CanonOptEnc::PostReturn(post_ret),
        ],
        t_str,
    );
    cb.export_func("sum7", lf_sum7);
    cb.export_func("str-len", lf_str);
    cb.export_func("str-realloc-only", lf_str_realloc_only);
    cb.export_func("post-return-only", lf_post_only);

    let comp = NativeComponent::from_binary(&engine, &cb.finish()).unwrap();
    let mut linker = NativeComponentLinker::<()>::new(&engine);
    linker
        .func_async(
            "bump",
            ComponentFuncType::new(vec![("x".into(), ValType::U32)], Some(ValType::U32)),
            |ctx, args| {
                let ComponentVal::U32(x) = args[0] else {
                    unreachable!()
                };
                Box::pin(async move {
                    let y = YieldOnce {
                        yielded: false,
                        value: x + 100,
                    }
                    .await;
                    Ok((ctx, Some(ComponentVal::U32(y))))
                })
            },
        )
        .unwrap();

    let mut store = Store::new(&engine, ());
    store.set_fuel(1_000_000).unwrap();
    let inst = linker.instantiate(&mut store, &comp).unwrap();

    // Part A: 7-arg i32 component export cooperatively yields Poll::Pending under `call_async`!
    let waker = Waker::noop();
    let mut cx = Context::from_waker(waker);
    let args7 = vec![
        ComponentVal::U32(1),
        ComponentVal::U32(2),
        ComponentVal::U32(3),
        ComponentVal::U32(4),
        ComponentVal::U32(5),
        ComponentVal::U32(6),
        ComponentVal::U32(7),
    ];
    let mut fut7 = inst.call_async(&mut store, "sum7", &args7);
    assert!(
        matches!(Pin::new(&mut fut7).poll(&mut cx), Poll::Pending),
        "7-arg call_async MUST suspend cooperatively instead of falling back to sync Func::call"
    );
    let Poll::Ready(res7) = Pin::new(&mut fut7).poll(&mut cx) else {
        panic!("expected Ready on second poll");
    };
    assert_eq!(res7.unwrap(), Some(ComponentVal::U32(128)));
    drop(fut7);

    // Part B: TypedComponentFunc::call_async executes BOTH cabi_realloc AND post-return on
    // managed fibers (independently verifying cooperative fuel yields inside each phase!).
    store.fuel_async_yield_interval(Some(50)).unwrap();

    // B1: cabi_realloc alone yields cooperatively on fiber.
    let typed_realloc_only: TypedComponentFunc<&str, u32> =
        inst.get_typed_func(&store, "str-realloc-only").unwrap();
    let mut fut_ro = typed_realloc_only.call_async(&mut store, "async-realloc");
    let mut ro_yields = 0usize;
    let ro_out = loop {
        match Pin::new(&mut fut_ro).poll(&mut cx) {
            Poll::Pending => ro_yields += 1,
            Poll::Ready(r) => break r.unwrap(),
        }
    };
    assert_eq!(ro_out, 13);
    assert!(
        ro_yields >= 1,
        "expected cooperative fuel yield inside async cabi_realloc, got {ro_yields}"
    );
    drop(fut_ro);

    // B2: post-return alone yields cooperatively on fiber.
    let typed_post_only: TypedComponentFunc<u32, u32> =
        inst.get_typed_func(&store, "post-return-only").unwrap();
    let mut fut_po = typed_post_only.call_async(&mut store, 42);
    let mut po_yields = 0usize;
    let po_out = loop {
        match Pin::new(&mut fut_po).poll(&mut cx) {
            Poll::Pending => po_yields += 1,
            Poll::Ready(r) => break r.unwrap(),
        }
    };
    assert_eq!(po_out, 42);
    assert!(
        po_yields >= 1,
        "expected cooperative fuel yield inside async post-return, got {po_yields}"
    );
    drop(fut_po);

    // B3: both cabi_realloc and post-return together yield cooperatively.
    let typed_str: TypedComponentFunc<&str, u32> = inst.get_typed_func(&store, "str-len").unwrap();
    let mut fut_str = typed_str.call_async(&mut store, "async-realloc-and-post-return");
    let mut pending_polls = 0usize;
    let out = loop {
        match Pin::new(&mut fut_str).poll(&mut cx) {
            Poll::Pending => pending_polls += 1,
            Poll::Ready(r) => break r.unwrap(),
        }
    };
    assert_eq!(out, 29);
    assert!(
        pending_polls >= 2,
        "expected >= 2 cooperative fuel yields across async cabi_realloc and post-return, got {pending_polls}"
    );
}

// =============================================================================
// Finding #4: `call_async` on a re-exported async host function
// =============================================================================

#[test]
fn finding_4_call_async_on_reexported_async_host_function() {
    let engine = Engine::new(&Config::new()).unwrap();

    // Component directly imports and re-exports async host function `delay-double`.
    let mut cb = CompBuilder::new();
    let t_fn = cb.func_type(
        &[("x", ValTypeEnc::Prim(COMP_U32))],
        Some(ValTypeEnc::Prim(COMP_U32)),
    );
    let imp = cb.import_func("delay-double", t_fn);
    cb.export_func("delay-double", imp);

    let comp = NativeComponent::from_binary(&engine, &cb.finish()).unwrap();
    let mut linker = NativeComponentLinker::<u32>::new(&engine);
    linker
        .func_async(
            "delay-double",
            ComponentFuncType::new(vec![("x".into(), ValType::U32)], Some(ValType::U32)),
            |mut ctx, args| {
                let ComponentVal::U32(x) = args[0] else {
                    unreachable!()
                };
                Box::pin(async move {
                    *ctx.data_mut() += 1;
                    let y = YieldOnce {
                        yielded: false,
                        value: x * 2,
                    }
                    .await;
                    Ok((ctx, Some(ComponentVal::U32(y))))
                })
            },
        )
        .unwrap();

    let mut store = Store::new(&engine, 0u32);
    let inst = linker.instantiate(&mut store, &comp).unwrap();

    // Sync `call` still rejects async host function cleanly, while `call_async` awaits it directly.
    assert!(
        inst.call(&mut store, "delay-double", &[ComponentVal::U32(21)])
            .is_err()
    );

    let waker = Waker::noop();
    let mut cx = Context::from_waker(waker);
    let mut fut = inst.call_async(&mut store, "delay-double", &[ComponentVal::U32(21)]);
    assert!(matches!(Pin::new(&mut fut).poll(&mut cx), Poll::Pending));
    let Poll::Ready(res) = Pin::new(&mut fut).poll(&mut cx) else {
        panic!("expected Ready");
    };
    assert_eq!(res.unwrap(), Some(ComponentVal::U32(42)));
    drop(fut);
    assert_eq!(*store.data(), 1);
}

// =============================================================================
// Finding #5: Cancellation of pending async host call receiving `own<R>`
// =============================================================================

#[test]
fn finding_5_cancelling_pending_async_call_with_own_resource_leaks_zero_handles() {
    let engine = Engine::new(&Config::new()).unwrap();
    let dtor_hits = Arc::new(AtomicUsize::new(0));

    let mut m = CoreMod::new();
    let ty_i32_void = m.ty(&[CORE_I32], &[]);
    let imp_take = m.import_func("host", "take_async", ty_i32_void);
    let mut body = Vec::new();
    push_local_get(&mut body, 0);
    push_call(&mut body, imp_take);
    body.push(0x0b);
    let f_run = m.func(ty_i32_void, &[], body);
    m.export_func("forward", f_run);

    let mut cb = CompBuilder::new();
    let res_ty = cb.import_resource("tok");
    let own_tok = cb.own_type(res_ty);
    let t_take = cb.func_type(&[("t", ValTypeEnc::Idx(own_tok))], None);
    let imp_fn = cb.import_func("take-async", t_take);
    let low_fn = cb.canon_lower(imp_fn, &[]);
    let bag = cb.core_instance_from_exports(&[("take_async", 0x00, low_fn)]);
    let cm = cb.core_module(&m.finish());
    let ci = cb.instantiate_core(cm, &[("host", bag)]);
    let lf = cb.lift_core(ci, "forward", &[], t_take);
    cb.export_func("forward", lf);

    let comp = NativeComponent::from_binary(&engine, &cb.finish()).unwrap();
    let mut linker = NativeComponentLinker::<()>::new(&engine);
    let dtor_hits_cb = Arc::clone(&dtor_hits);
    let tok_id = linker
        .define_resource(
            "tok",
            NativeResourceDestructor::host(move |_rep, _payload| {
                dtor_hits_cb.fetch_add(1, Ordering::SeqCst);
            }),
        )
        .unwrap();
    linker
        .func_async(
            "take-async",
            ComponentFuncType::new(vec![("t".into(), ValType::Own(tok_id))], None),
            |ctx, _args| {
                Box::pin(async move {
                    PendingForever.await;
                    Ok((ctx, None))
                })
            },
        )
        .unwrap();

    let mut store = Store::new(&engine, ());
    let inst = linker.instantiate(&mut store, &comp).unwrap();

    let h = inst
        .resources()
        .lock()
        .unwrap()
        .new_host_own(tok_id, 777u32)
        .unwrap();
    assert_eq!(inst.resources().lock().unwrap().live_count(), 1);

    let waker = Waker::noop();
    let mut cx = Context::from_waker(waker);
    {
        let mut fut = inst.call_async(&mut store, "forward", &[ComponentVal::Own(h)]);
        assert!(matches!(Pin::new(&mut fut).poll(&mut cx), Poll::Pending));
        // Cancel by dropping `fut` while `take-async` is still suspended with `own<tok>`!
    }

    assert_eq!(
        inst.resources().lock().unwrap().live_count(),
        0,
        "cancelling a pending async host call receiving own<R> must not strand table entries"
    );
    assert_eq!(
        dtor_hits.load(Ordering::SeqCst),
        1,
        "host destructor must run when pending transferred own<R> is disposed on cancellation"
    );
}

// =============================================================================
// Finding #6: Deterministic monotonic timer (`auto_step = 0`) in async mode
// =============================================================================

#[test]
fn finding_6_deterministic_monotonic_timer_auto_step_zero_does_not_hang() {
    let engine = Engine::new(&Config::new()).unwrap();
    let comp = NativeComponent::from_binary(
        &engine,
        &build_wasi_passthrough_component(&[WASI_CLOCKS_MONOTONIC, WASI_IO_POLL]),
    )
    .unwrap();

    let mut linker = NativeComponentLinker::<WasiHostCtx>::new(&engine);
    add_wasi_p2_with_config_async_to_linker(&mut linker, WasiP2Config::new(), |c| c).unwrap();

    let det_clock = DeterministicClock::new(0, 1_000_000).with_auto_step_ns(0);
    let mut builder = WasiHostCtxBuilder::new();
    builder.clock(WasiClock::Deterministic(det_clock.clone()));
    let mut store = Store::new(&engine, builder.build());
    let inst = linker.instantiate(&mut store, &comp).unwrap();

    // Subscribe to a 5-second virtual duration on an auto_step=0 deterministic clock.
    let Some(ComponentVal::Own(poll_h)) = inst
        .call_interface(
            &mut store,
            WASI_CLOCKS_MONOTONIC,
            "subscribe-duration",
            &[ComponentVal::U64(5_000_000_000)],
        )
        .unwrap()
    else {
        panic!("expected pollable");
    };

    let start = Instant::now();
    let rt = AsyncComponentRuntime::new();
    rt.block_on(inst.call_interface_async(
        &mut store,
        WASI_IO_POLL,
        "[method]pollable.block",
        &[ComponentVal::Borrow(poll_h)],
    ))
    .unwrap();
    let elapsed = start.elapsed();

    assert!(
        elapsed < Duration::from_secs(1),
        "deterministic monotonic timer with auto_step=0 took too long: {elapsed:?}"
    );
    assert!(
        det_clock.monotonic_ns() >= 5_001_000_000,
        "expected virtual clock >= 5_001_000_000, got {}",
        det_clock.monotonic_ns()
    );
    inst.drop_resource(&mut store, poll_h).unwrap();
}

// =============================================================================
// Finding #7: Nonblocking TCP output streams lose zero bytes (> 2 MiB)
// =============================================================================

#[test]
fn finding_7_nonblocking_tcp_output_buffers_over_2mib_with_zero_silent_drops() {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let srv_addr = listener.local_addr().unwrap();

    const TOTAL_BYTES: usize = 2 * 1024 * 1024 + 137;
    let payload: Vec<u8> = (0..TOTAL_BYTES)
        .map(|i| ((i.wrapping_mul(31) ^ (i >> 7)) & 0xff) as u8)
        .collect();

    // Slow reader thread: delays initially so the OS TCP send buffer fills and applies
    // backpressure, then reads slowly in 8 KiB chunks until EOF.
    let reader_handle = thread::spawn(move || {
        let (mut stream, _) = listener.accept().unwrap();
        thread::sleep(Duration::from_millis(60));
        let mut received = Vec::with_capacity(TOTAL_BYTES);
        let mut chunk = [0u8; 8192];
        loop {
            match stream.read(&mut chunk) {
                Ok(0) => break,
                Ok(n) => {
                    received.extend_from_slice(&chunk[..n]);
                    if received.len() % (256 * 1024) < n {
                        thread::sleep(Duration::from_millis(5));
                    }
                }
                Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
                Err(e) => panic!("reader error: {e}"),
            }
        }
        received
    });

    let engine = Engine::new(&Config::new()).unwrap();
    let comp = NativeComponent::from_binary(
        &engine,
        &build_wasi_passthrough_component(&[
            WASI_SOCKETS_INSTANCE_NETWORK,
            WASI_SOCKETS_TCP_CREATE_SOCKET,
            WASI_SOCKETS_TCP,
            WASI_IO_STREAMS,
            WASI_IO_POLL,
        ]),
    )
    .unwrap();
    let mut linker = NativeComponentLinker::<WasiHostCtx>::new(&engine);
    add_wasi_p2_with_config_to_linker(
        &mut linker,
        WasiP2Config::new().with_net_policy(WasiNetPolicy::AllowLoopbackOnly),
        |c| c,
    )
    .unwrap();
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
        panic!("expected network");
    };
    let Some(ComponentVal::Result(Ok(Some(sock_v)))) = inst
        .call_interface(
            &mut store,
            WASI_SOCKETS_TCP_CREATE_SOCKET,
            "create-tcp-socket",
            &[ComponentVal::Enum {
                discriminant: 0,
                name: "ipv4".into(),
            }],
        )
        .unwrap()
    else {
        panic!("expected tcp socket");
    };
    let ComponentVal::Own(sock_h) = *sock_v else {
        panic!("expected socket handle");
    };

    let res = inst
        .call_interface(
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
    assert!(matches!(res, Some(ComponentVal::Result(Ok(_)))));

    let Some(ComponentVal::Own(sock_poll)) = inst
        .call_interface(
            &mut store,
            WASI_SOCKETS_TCP,
            "[method]tcp-socket.subscribe",
            &[ComponentVal::Borrow(sock_h)],
        )
        .unwrap()
    else {
        panic!("expected pollable");
    };
    inst.call_interface(
        &mut store,
        WASI_IO_POLL,
        "[method]pollable.block",
        &[ComponentVal::Borrow(sock_poll)],
    )
    .unwrap();
    inst.drop_resource(&mut store, sock_poll).unwrap();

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
    let ComponentVal::Tuple(elems) = *pair_v else {
        panic!("expected tuple");
    };
    let (ComponentVal::Own(in_h), ComponentVal::Own(out_h)) = (elems[0].clone(), elems[1].clone())
    else {
        panic!("expected streams");
    };

    let Some(ComponentVal::Own(out_poll)) = inst
        .call_interface(
            &mut store,
            WASI_IO_STREAMS,
            "[method]output-stream.subscribe",
            &[ComponentVal::Borrow(out_h)],
        )
        .unwrap()
    else {
        panic!("expected output pollable");
    };

    // Send ALL > 2 MiB strictly via nonblocking `check-write` + `write` + `pollable.block`!
    let mut offset = 0usize;
    let mut saw_backpressure = false;
    while offset < payload.len() {
        let Some(ComponentVal::Result(Ok(Some(p_val)))) = inst
            .call_interface(
                &mut store,
                WASI_IO_STREAMS,
                "[method]output-stream.check-write",
                &[ComponentVal::Borrow(out_h)],
            )
            .unwrap()
        else {
            panic!("check-write failed at offset {offset}");
        };
        let ComponentVal::U64(permit) = *p_val else {
            panic!("expected u64 permit");
        };
        if permit == 0 {
            saw_backpressure = true;
            inst.call_interface(
                &mut store,
                WASI_IO_POLL,
                "[method]pollable.block",
                &[ComponentVal::Borrow(out_poll)],
            )
            .unwrap();
            continue;
        }
        let step = (permit as usize).min(payload.len() - offset);
        let wr = inst
            .call_interface(
                &mut store,
                WASI_IO_STREAMS,
                "[method]output-stream.write",
                &[
                    ComponentVal::Borrow(out_h),
                    ComponentVal::bytes(&payload[offset..offset + step]),
                ],
            )
            .unwrap();
        assert!(matches!(wr, Some(ComponentVal::Result(Ok(_)))));
        offset += step;
    }

    // Drain any remaining buffered bytes via `blocking-flush` before closing.
    let fl = inst
        .call_interface(
            &mut store,
            WASI_IO_STREAMS,
            "[method]output-stream.blocking-flush",
            &[ComponentVal::Borrow(out_h)],
        )
        .unwrap();
    assert!(matches!(fl, Some(ComponentVal::Result(Ok(_)))));

    inst.drop_resource(&mut store, out_poll).unwrap();
    inst.drop_resource(&mut store, out_h).unwrap();
    inst.drop_resource(&mut store, in_h).unwrap();
    inst.drop_resource(&mut store, sock_h).unwrap();
    inst.drop_resource(&mut store, net_h).unwrap();

    let received = reader_handle.join().unwrap();
    assert_eq!(
        received.len(),
        payload.len(),
        "byte count mismatch (silent drop detected!)"
    );
    assert_eq!(received, payload, "payload bytes corrupted or out of order");
    let _ = saw_backpressure;
}

// =============================================================================
// Findings #9 & #10: TCP bind/listen/connect state & stream-retained socket quota
// =============================================================================

#[test]
fn finding_9_and_10_tcp_bind_listen_backlog_and_stream_quota_lifetime() {
    let engine = Engine::new(&Config::new()).unwrap();
    let comp = NativeComponent::from_binary(
        &engine,
        &build_wasi_passthrough_component(&[
            WASI_SOCKETS_INSTANCE_NETWORK,
            WASI_SOCKETS_TCP_CREATE_SOCKET,
            WASI_SOCKETS_TCP,
            WASI_IO_STREAMS,
            WASI_IO_POLL,
        ]),
    )
    .unwrap();

    // --- Finding #9 ---
    {
        let mut linker = NativeComponentLinker::<WasiHostCtx>::new(&engine);
        add_wasi_p2_with_config_to_linker(
            &mut linker,
            WasiP2Config::new().with_net_policy(WasiNetPolicy::AllowLoopbackOnly),
            |c| c,
        )
        .unwrap();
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
            panic!("expected network");
        };
        let create_tcp = |store: &mut Store<WasiHostCtx>| {
            let Some(ComponentVal::Result(Ok(Some(v)))) = inst
                .call_interface(
                    store,
                    WASI_SOCKETS_TCP_CREATE_SOCKET,
                    "create-tcp-socket",
                    &[ComponentVal::Enum {
                        discriminant: 0,
                        name: "ipv4".into(),
                    }],
                )
                .unwrap()
            else {
                panic!("expected tcp socket");
            };
            let ComponentVal::Own(h) = *v else {
                panic!("expected handle");
            };
            h
        };

        let srv = create_tcp(&mut store);
        assert!(matches!(
            inst.call_interface(
                &mut store,
                WASI_SOCKETS_TCP,
                "[method]tcp-socket.start-bind",
                &[
                    ComponentVal::Borrow(srv),
                    ComponentVal::Borrow(net_h),
                    ipv4_val(127, 0, 0, 1, 0),
                ],
            )
            .unwrap(),
            Some(ComponentVal::Result(Ok(_)))
        ));
        assert!(matches!(
            inst.call_interface(
                &mut store,
                WASI_SOCKETS_TCP,
                "[method]tcp-socket.finish-bind",
                &[ComponentVal::Borrow(srv)],
            )
            .unwrap(),
            Some(ComponentVal::Result(Ok(_)))
        ));

        let Some(ComponentVal::Result(Ok(Some(la)))) = inst
            .call_interface(
                &mut store,
                WASI_SOCKETS_TCP,
                "[method]tcp-socket.local-address",
                &[ComponentVal::Borrow(srv)],
            )
            .unwrap()
        else {
            panic!("local-address failed");
        };
        let bound_port = extract_ipv4_port(&la);
        assert_ne!(bound_port, 0);

        // Bound-but-NOT-listening socket MUST NOT accept TCP connections yet!
        assert!(
            TcpStream::connect_timeout(
                &SocketAddr::from(([127, 0, 0, 1], bound_port)),
                Duration::from_millis(200),
            )
            .is_err(),
            "bound TCP socket must not listen before start-listen"
        );

        // set-listen-backlog-size succeeds before start-listen.
        assert!(matches!(
            inst.call_interface(
                &mut store,
                WASI_SOCKETS_TCP,
                "[method]tcp-socket.set-listen-backlog-size",
                &[ComponentVal::Borrow(srv), ComponentVal::U64(32)],
            )
            .unwrap(),
            Some(ComponentVal::Result(Ok(_)))
        ));

        // Transition to listening.
        assert!(matches!(
            inst.call_interface(
                &mut store,
                WASI_SOCKETS_TCP,
                "[method]tcp-socket.start-listen",
                &[ComponentVal::Borrow(srv)],
            )
            .unwrap(),
            Some(ComponentVal::Result(Ok(_)))
        ));
        assert!(matches!(
            inst.call_interface(
                &mut store,
                WASI_SOCKETS_TCP,
                "[method]tcp-socket.finish-listen",
                &[ComponentVal::Borrow(srv)],
            )
            .unwrap(),
            Some(ComponentVal::Result(Ok(_)))
        ));

        // set-listen-backlog-size AFTER start-listen MUST fail with InvalidState (9)!
        let Some(ComponentVal::Result(Err(Some(e)))) = inst
            .call_interface(
                &mut store,
                WASI_SOCKETS_TCP,
                "[method]tcp-socket.set-listen-backlog-size",
                &[ComponentVal::Borrow(srv), ComponentVal::U64(16)],
            )
            .unwrap()
        else {
            panic!("expected Err after start-listen");
        };
        assert_eq!(variant_disc(&e), 9); // InvalidState

        // Explicitly bound socket calling `start-connect` MUST return NotSupported (2) instead of
        // silently dropping the bound endpoint.
        let cli = create_tcp(&mut store);
        assert!(matches!(
            inst.call_interface(
                &mut store,
                WASI_SOCKETS_TCP,
                "[method]tcp-socket.start-bind",
                &[
                    ComponentVal::Borrow(cli),
                    ComponentVal::Borrow(net_h),
                    ipv4_val(127, 0, 0, 1, 0),
                ],
            )
            .unwrap(),
            Some(ComponentVal::Result(Ok(_)))
        ));
        assert!(matches!(
            inst.call_interface(
                &mut store,
                WASI_SOCKETS_TCP,
                "[method]tcp-socket.finish-bind",
                &[ComponentVal::Borrow(cli)],
            )
            .unwrap(),
            Some(ComponentVal::Result(Ok(_)))
        ));
        let Some(ComponentVal::Result(Err(Some(ce)))) = inst
            .call_interface(
                &mut store,
                WASI_SOCKETS_TCP,
                "[method]tcp-socket.start-connect",
                &[
                    ComponentVal::Borrow(cli),
                    ComponentVal::Borrow(net_h),
                    ipv4_val(127, 0, 0, 1, bound_port),
                ],
            )
            .unwrap()
        else {
            panic!("expected Err on start-connect after explicit start-bind");
        };
        assert_eq!(variant_disc(&ce), 2); // NotSupported

        inst.drop_resource(&mut store, cli).unwrap();
        inst.drop_resource(&mut store, srv).unwrap();
        inst.drop_resource(&mut store, net_h).unwrap();
    }

    // --- Finding #10: max_sockets = 1 held while returned streams stay alive ---
    {
        let host_listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = host_listener.local_addr().unwrap();
        let acceptor = thread::spawn(move || host_listener.accept().unwrap());

        let mut linker = NativeComponentLinker::<WasiHostCtx>::new(&engine);
        add_wasi_p2_with_config_to_linker(
            &mut linker,
            WasiP2Config::new()
                .with_net_policy(WasiNetPolicy::AllowLoopbackOnly)
                .with_max_sockets(1),
            |c| c,
        )
        .unwrap();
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
            panic!("expected network");
        };
        let Some(ComponentVal::Result(Ok(Some(v)))) = inst
            .call_interface(
                &mut store,
                WASI_SOCKETS_TCP_CREATE_SOCKET,
                "create-tcp-socket",
                &[ComponentVal::Enum {
                    discriminant: 0,
                    name: "ipv4".into(),
                }],
            )
            .unwrap()
        else {
            panic!("first socket should succeed");
        };
        let ComponentVal::Own(sock_h) = *v else {
            panic!("expected handle");
        };

        inst.call_interface(
            &mut store,
            WASI_SOCKETS_TCP,
            "[method]tcp-socket.start-connect",
            &[
                ComponentVal::Borrow(sock_h),
                ComponentVal::Borrow(net_h),
                ipv4_val(127, 0, 0, 1, addr.port()),
            ],
        )
        .unwrap();
        let Some(ComponentVal::Own(poll_h)) = inst
            .call_interface(
                &mut store,
                WASI_SOCKETS_TCP,
                "[method]tcp-socket.subscribe",
                &[ComponentVal::Borrow(sock_h)],
            )
            .unwrap()
        else {
            panic!("expected pollable");
        };
        inst.call_interface(
            &mut store,
            WASI_IO_POLL,
            "[method]pollable.block",
            &[ComponentVal::Borrow(poll_h)],
        )
        .unwrap();
        inst.drop_resource(&mut store, poll_h).unwrap();

        let Some(ComponentVal::Result(Ok(Some(pair)))) = inst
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
        let ComponentVal::Tuple(elems) = *pair else {
            panic!("expected tuple");
        };
        let (ComponentVal::Own(in_h), ComponentVal::Own(out_h)) =
            (elems[0].clone(), elems[1].clone())
        else {
            panic!("expected stream handles");
        };

        // Drop the `tcp-socket` AND `output-stream`, keeping ONLY `input-stream` alive!
        inst.drop_resource(&mut store, sock_h).unwrap();
        inst.drop_resource(&mut store, out_h).unwrap();

        // Creating a second socket MUST still fail with NewSocketLimit (10) while `in_h` is alive!
        let Some(ComponentVal::Result(Err(Some(limit_err)))) = inst
            .call_interface(
                &mut store,
                WASI_SOCKETS_TCP_CREATE_SOCKET,
                "create-tcp-socket",
                &[ComponentVal::Enum {
                    discriminant: 0,
                    name: "ipv4".into(),
                }],
            )
            .unwrap()
        else {
            panic!("expected NewSocketLimit while input-stream still holds native socket");
        };
        assert_eq!(variant_disc(&limit_err), 10); // NewSocketLimit

        // Once `in_h` is also dropped, the quota slot is released and creation succeeds!
        inst.drop_resource(&mut store, in_h).unwrap();
        let Some(ComponentVal::Result(Ok(Some(v2)))) = inst
            .call_interface(
                &mut store,
                WASI_SOCKETS_TCP_CREATE_SOCKET,
                "create-tcp-socket",
                &[ComponentVal::Enum {
                    discriminant: 0,
                    name: "ipv4".into(),
                }],
            )
            .unwrap()
        else {
            panic!("socket creation should succeed after all streams drop");
        };
        let ComponentVal::Own(sock2) = *v2 else {
            panic!("expected handle");
        };
        inst.drop_resource(&mut store, sock2).unwrap();
        inst.drop_resource(&mut store, net_h).unwrap();
        let _ = acceptor.join().unwrap();
    }
}

// =============================================================================
// Findings #11 & #12: UDP reassociation, stale streams, & `check-send` permits
// =============================================================================

#[test]
fn finding_11_and_12_udp_reassociation_stale_streams_and_check_send_permits() {
    let peer1 = UdpSocket::bind("127.0.0.1:0").unwrap();
    let peer1_addr = peer1.local_addr().unwrap();
    let peer2 = UdpSocket::bind("127.0.0.1:0").unwrap();
    let peer2_addr = peer2.local_addr().unwrap();

    let engine = Engine::new(&Config::new()).unwrap();
    let comp = NativeComponent::from_binary(
        &engine,
        &build_wasi_passthrough_component(&[
            WASI_SOCKETS_INSTANCE_NETWORK,
            WASI_SOCKETS_UDP_CREATE_SOCKET,
            WASI_SOCKETS_UDP,
        ]),
    )
    .unwrap();
    let mut linker = NativeComponentLinker::<WasiHostCtx>::new(&engine);
    add_wasi_p2_with_config_to_linker(
        &mut linker,
        WasiP2Config::new().with_net_policy(WasiNetPolicy::AllowLoopbackOnly),
        |c| c,
    )
    .unwrap();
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
        panic!("expected network");
    };
    let Some(ComponentVal::Result(Ok(Some(v)))) = inst
        .call_interface(
            &mut store,
            WASI_SOCKETS_UDP_CREATE_SOCKET,
            "create-udp-socket",
            &[ComponentVal::Enum {
                discriminant: 0,
                name: "ipv4".into(),
            }],
        )
        .unwrap()
    else {
        panic!("create-udp-socket failed");
    };
    let ComponentVal::Own(udp_h) = *v else {
        panic!("expected udp handle");
    };

    assert!(matches!(
        inst.call_interface(
            &mut store,
            WASI_SOCKETS_UDP,
            "[method]udp-socket.start-bind",
            &[
                ComponentVal::Borrow(udp_h),
                ComponentVal::Borrow(net_h),
                ipv4_val(127, 0, 0, 1, 0),
            ],
        )
        .unwrap(),
        Some(ComponentVal::Result(Ok(_)))
    ));
    assert!(matches!(
        inst.call_interface(
            &mut store,
            WASI_SOCKETS_UDP,
            "[method]udp-socket.finish-bind",
            &[ComponentVal::Borrow(udp_h)],
        )
        .unwrap(),
        Some(ComponentVal::Result(Ok(_)))
    ));
    let Some(ComponentVal::Result(Ok(Some(la)))) = inst
        .call_interface(
            &mut store,
            WASI_SOCKETS_UDP,
            "[method]udp-socket.local-address",
            &[ComponentVal::Borrow(udp_h)],
        )
        .unwrap()
    else {
        panic!("local-address failed");
    };
    let udp_port = extract_ipv4_port(&la);

    // First stream(Some(peer1))
    let Some(ComponentVal::Result(Ok(Some(s1)))) = inst
        .call_interface(
            &mut store,
            WASI_SOCKETS_UDP,
            "[method]udp-socket.stream",
            &[
                ComponentVal::Borrow(udp_h),
                ComponentVal::some(ipv4_val(127, 0, 0, 1, peer1_addr.port())),
            ],
        )
        .unwrap()
    else {
        panic!("stream(Some(peer1)) failed");
    };
    let ComponentVal::Tuple(e1) = *s1 else {
        panic!("expected tuple");
    };
    let (ComponentVal::Own(in1), ComponentVal::Own(out1)) = (e1[0].clone(), e1[1].clone()) else {
        panic!("expected handles");
    };

    // Finding #12: `send` WITHOUT prior `check-send` MUST trap!
    let dg = ComponentVal::Record(vec![
        ("data".into(), ComponentVal::bytes(b"hello")),
        ("remote-address".into(), ComponentVal::none()),
    ]);
    assert!(
        inst.call_interface(
            &mut store,
            WASI_SOCKETS_UDP,
            "[method]outgoing-datagram-stream.send",
            &[
                ComponentVal::Borrow(out1),
                ComponentVal::List(vec![dg.clone()]),
            ],
        )
        .is_err(),
        "UDP send without check-send permit must trap"
    );

    // Grant permit via `check-send` -> send(1) succeeds -> second send without check-send traps!
    let Some(ComponentVal::Result(Ok(Some(perm_v)))) = inst
        .call_interface(
            &mut store,
            WASI_SOCKETS_UDP,
            "[method]outgoing-datagram-stream.check-send",
            &[ComponentVal::Borrow(out1)],
        )
        .unwrap()
    else {
        panic!("check-send failed");
    };
    let ComponentVal::U64(permit) = *perm_v else {
        panic!("expected u64");
    };
    assert!(permit >= 1);

    // Sending `permit + 1` datagrams MUST trap!
    let too_many = vec![dg.clone(); (permit as usize) + 1];
    assert!(
        inst.call_interface(
            &mut store,
            WASI_SOCKETS_UDP,
            "[method]outgoing-datagram-stream.send",
            &[ComponentVal::Borrow(out1), ComponentVal::List(too_many)],
        )
        .is_err(),
        "UDP send exceeding check-send permit must trap"
    );

    // Now send 1 valid datagram to peer1.
    let send_ok = inst
        .call_interface(
            &mut store,
            WASI_SOCKETS_UDP,
            "[method]outgoing-datagram-stream.send",
            &[
                ComponentVal::Borrow(out1),
                ComponentVal::List(vec![dg.clone()]),
            ],
        )
        .unwrap();
    assert_eq!(send_ok, Some(ComponentVal::ok(Some(ComponentVal::U64(1)))));

    // Permit was consumed -> calling send again without check-send traps!
    assert!(
        inst.call_interface(
            &mut store,
            WASI_SOCKETS_UDP,
            "[method]outgoing-datagram-stream.send",
            &[ComponentVal::Borrow(out1), ComponentVal::List(vec![dg])],
        )
        .is_err(),
        "consumed UDP check-send permit must require a fresh check-send"
    );

    // Finding #11: Reassociate with `stream(None)` -> disassociates from peer1 & invalidates (in1, out1)!
    let Some(ComponentVal::Result(Ok(Some(s2)))) = inst
        .call_interface(
            &mut store,
            WASI_SOCKETS_UDP,
            "[method]udp-socket.stream",
            &[ComponentVal::Borrow(udp_h), ComponentVal::none()],
        )
        .unwrap()
    else {
        panic!("stream(None) failed");
    };
    let ComponentVal::Tuple(e2) = *s2 else {
        panic!("expected tuple");
    };
    let (ComponentVal::Own(in2), ComponentVal::Own(out2)) = (e2[0].clone(), e2[1].clone()) else {
        panic!("expected handles");
    };

    // remote-address() MUST now fail with InvalidState (9)!
    let Some(ComponentVal::Result(Err(Some(re)))) = inst
        .call_interface(
            &mut store,
            WASI_SOCKETS_UDP,
            "[method]udp-socket.remote-address",
            &[ComponentVal::Borrow(udp_h)],
        )
        .unwrap()
    else {
        panic!("expected InvalidState for remote-address after stream(None)");
    };
    assert_eq!(variant_disc(&re), 9);

    // Old stale streams (in1, out1) MUST fail with InvalidState (9)!
    let Some(ComponentVal::Result(Err(Some(e_in1)))) = inst
        .call_interface(
            &mut store,
            WASI_SOCKETS_UDP,
            "[method]incoming-datagram-stream.receive",
            &[ComponentVal::Borrow(in1), ComponentVal::U64(4)],
        )
        .unwrap()
    else {
        panic!("expected InvalidState on stale in1.receive");
    };
    assert_eq!(variant_disc(&e_in1), 9);

    let Some(ComponentVal::Result(Err(Some(e_out1)))) = inst
        .call_interface(
            &mut store,
            WASI_SOCKETS_UDP,
            "[method]outgoing-datagram-stream.check-send",
            &[ComponentVal::Borrow(out1)],
        )
        .unwrap()
    else {
        panic!("expected InvalidState on stale out1.check-send");
    };
    assert_eq!(variant_disc(&e_out1), 9);

    // Verify OS UDP socket is TRULY disassociated from peer1: peer2 sends a datagram to udp_port,
    // and in2 receives it cleanly!
    peer2
        .send_to(b"from-peer2", SocketAddr::from(([127, 0, 0, 1], udp_port)))
        .unwrap();
    let mut got_peer2 = false;
    for _ in 0..50 {
        let Some(ComponentVal::Result(Ok(Some(list_v)))) = inst
            .call_interface(
                &mut store,
                WASI_SOCKETS_UDP,
                "[method]incoming-datagram-stream.receive",
                &[ComponentVal::Borrow(in2), ComponentVal::U64(4)],
            )
            .unwrap()
        else {
            panic!("in2.receive failed");
        };
        if let ComponentVal::List(items) = *list_v
            && !items.is_empty()
        {
            let ComponentVal::Record(fields) = &items[0] else {
                panic!("expected incoming-datagram record");
            };
            assert_eq!(fields[0].1.as_bytes().unwrap(), b"from-peer2");
            assert_eq!(extract_ipv4_port(&fields[1].1), peer2_addr.port());
            got_peer2 = true;
            break;
        }
        thread::sleep(Duration::from_millis(5));
    }
    assert!(
        got_peer2,
        "disassociated UDP socket must receive datagrams from peer2 (not stuck connected to peer1)"
    );

    inst.drop_resource(&mut store, in1).unwrap();
    inst.drop_resource(&mut store, out1).unwrap();
    inst.drop_resource(&mut store, in2).unwrap();
    inst.drop_resource(&mut store, out2).unwrap();
    inst.drop_resource(&mut store, udp_h).unwrap();
    inst.drop_resource(&mut store, net_h).unwrap();
}

// =============================================================================
// Findings #13, #15 (outbound), #16, #17, #19: Outbound HTTP client semantics
// =============================================================================

#[test]
fn findings_13_15_16_17_19_outbound_http_client_regressions() {
    let engine = Engine::new(&Config::new()).unwrap();
    let comp = NativeComponent::from_binary(
        &engine,
        &build_wasi_passthrough_component(&[
            WASI_HTTP_TYPES,
            WASI_HTTP_OUTGOING_HANDLER,
            WASI_IO_STREAMS,
            WASI_IO_POLL,
        ]),
    )
    .unwrap();

    // Local test server handling:
    // - /early-hints: sends 103 Early Hints followed by 200 OK "ok" (Finding #13)
    // - /echo-req: reads raw chunked request including trailers, replies 200 with raw request (Finding #15)
    // - /slow-mid-body: sends first bytes immediately, stalls 250ms mid-body (Finding #17)
    // - /quota-ok: immediately replies 200 OK "ok" (Finding #19)
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let srv_addr = listener.local_addr().unwrap();
    let partial_hits = Arc::new(AtomicUsize::new(0));
    let partial_hits_srv = Arc::clone(&partial_hits);
    let srv_stop = Arc::new(AtomicBool::new(false));
    let srv_stop_c = Arc::clone(&srv_stop);
    listener.set_nonblocking(true).unwrap();

    let srv_thread = thread::spawn(move || {
        while !srv_stop_c.load(Ordering::Acquire) {
            let Ok((mut s, _)) = listener.accept() else {
                thread::sleep(Duration::from_millis(2));
                continue;
            };
            let _ = s.set_nonblocking(false);
            let _ = s.set_read_timeout(Some(Duration::from_secs(2)));
            let mut req_buf = Vec::new();
            let mut tmp = [0u8; 4096];
            loop {
                match s.read(&mut tmp) {
                    Ok(0) => break,
                    Ok(n) => {
                        req_buf.extend_from_slice(&tmp[..n]);
                        let as_str = String::from_utf8_lossy(&req_buf);
                        if as_str.contains("\r\n\r\n")
                            && (!as_str
                                .to_ascii_lowercase()
                                .contains("transfer-encoding: chunked")
                                || as_str.contains("0\r\n") && as_str.ends_with("\r\n\r\n"))
                        {
                            break;
                        }
                    }
                    Err(_) => break,
                }
            }
            let req_text = String::from_utf8_lossy(&req_buf).into_owned();
            if req_text.starts_with("GET /early-hints ") {
                let _ = s.write_all(
                    b"HTTP/1.1 103 Early Hints\r\nLink: </a.css>\r\n\r\nHTTP/1.1 200 OK\r\nContent-Length: 2\r\nConnection: close\r\n\r\nok",
                );
            } else if req_text.starts_with("POST /echo-req ") {
                let resp = format!(
                    "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                    req_buf.len(),
                    req_text
                );
                let _ = s.write_all(resp.as_bytes());
            } else if req_text.starts_with("POST /never-sent ") {
                partial_hits_srv.fetch_add(1, Ordering::SeqCst);
                let _ = s.write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 0\r\n\r\n");
            } else if req_text.starts_with("GET /slow-mid-body ") {
                let _ = s.write_all(
                    b"HTTP/1.1 200 OK\r\nContent-Length: 10\r\nConnection: close\r\n\r\nabc",
                );
                let _ = s.flush();
                thread::sleep(Duration::from_millis(250));
                let _ = s.write_all(b"defghij");
            } else if req_text.starts_with("GET /quota-ok ") {
                let _ = s.write_all(
                    b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\nConnection: close\r\n\r\nok",
                );
            }
            let _ = s.flush();
        }
    });

    let mut linker = NativeComponentLinker::<WasiHostCtx>::new(&engine);
    add_wasi_p2_with_config_to_linker(
        &mut linker,
        WasiP2Config::new()
            .with_net_policy(WasiNetPolicy::AllowLoopbackOnly)
            .with_max_inflight_http_requests(1),
        |c| c,
    )
    .unwrap();
    let mut store = Store::new(&engine, WasiHostCtxBuilder::new().build());
    let inst = linker.instantiate(&mut store, &comp).unwrap();

    let authority = format!("127.0.0.1:{}", srv_addr.port());
    let new_fields = |store: &mut Store<WasiHostCtx>| {
        let Some(ComponentVal::Own(h)) = inst
            .call_interface(store, WASI_HTTP_TYPES, "[constructor]fields", &[])
            .unwrap()
        else {
            panic!("fields ctor failed");
        };
        h
    };
    let make_req =
        |store: &mut Store<WasiHostCtx>, method_disc: u32, method_name: &str, path: &str| {
            let hdrs = new_fields(&mut *store);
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
            inst.call_interface(
                &mut *store,
                WASI_HTTP_TYPES,
                "[method]outgoing-request.set-method",
                &[
                    ComponentVal::Borrow(req_h),
                    ComponentVal::variant(method_disc, method_name, None),
                ],
            )
            .unwrap();
            inst.call_interface(
                &mut *store,
                WASI_HTTP_TYPES,
                "[method]outgoing-request.set-scheme",
                &[
                    ComponentVal::Borrow(req_h),
                    ComponentVal::some(ComponentVal::variant(0, "HTTP", None)),
                ],
            )
            .unwrap();
            inst.call_interface(
                &mut *store,
                WASI_HTTP_TYPES,
                "[method]outgoing-request.set-authority",
                &[
                    ComponentVal::Borrow(req_h),
                    ComponentVal::some(ComponentVal::String(authority.clone())),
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
            req_h
        };
    let wait_future = |store: &mut Store<WasiHostCtx>, fut_h| {
        let Some(ComponentVal::Own(p)) = inst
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
            &[ComponentVal::Borrow(p)],
        )
        .unwrap();
        inst.drop_resource(&mut *store, p).unwrap();
        inst.call_interface(
            &mut *store,
            WASI_HTTP_TYPES,
            "[method]future-incoming-response.get",
            &[ComponentVal::Borrow(fut_h)],
        )
        .unwrap()
        .unwrap()
    };
    let read_resp = |store: &mut Store<WasiHostCtx>, resp_h| -> (u16, Vec<u8>) {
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
            panic!("expected body handle");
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
            panic!("stream failed");
        };
        let ComponentVal::Own(st_h) = *st_v else {
            panic!("expected stream handle");
        };
        let mut out = Vec::new();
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
                    out.extend_from_slice(&b.as_bytes().unwrap())
                }
                _ => break,
            }
        }
        inst.drop_resource(&mut *store, st_h).unwrap();
        inst.drop_resource(&mut *store, body_h).unwrap();
        inst.drop_resource(&mut *store, resp_h).unwrap();
        (status, out)
    };

    // --- Finding #13: 103 Early Hints skipped, final 200 "ok" returned ---
    {
        let req_h = make_req(&mut store, 0, "get", "/early-hints");
        let Some(ComponentVal::Result(Ok(Some(fut_v)))) = inst
            .call_interface(
                &mut store,
                WASI_HTTP_OUTGOING_HANDLER,
                "handle",
                &[ComponentVal::Own(req_h), ComponentVal::none()],
            )
            .unwrap()
        else {
            panic!("handle failed");
        };
        let ComponentVal::Own(fut_h) = *fut_v else {
            panic!("expected future");
        };
        let res = wait_future(&mut store, fut_h);
        let ComponentVal::Option(Some(outer)) = res else {
            panic!("expected Some");
        };
        let ComponentVal::Result(Ok(Some(inner))) = *outer else {
            panic!("expected Ok");
        };
        let ComponentVal::Result(Ok(Some(resp_v))) = *inner else {
            panic!("expected Ok(resp), got {inner:?}");
        };
        let ComponentVal::Own(resp_h) = *resp_v else {
            panic!("expected resp handle");
        };
        let (st, body) = read_resp(&mut store, resp_h);
        assert_eq!(st, 200);
        assert_eq!(body, b"ok");
        inst.drop_resource(&mut store, fut_h).unwrap();
    }

    // --- Finding #15 (outbound): outgoing-body.finish(Some(trailers)) sends chunked + trailers ---
    {
        let req_h = make_req(&mut store, 2, "post", "/echo-req");
        let Some(ComponentVal::Result(Ok(Some(ob_v)))) = inst
            .call_interface(
                &mut store,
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
                &mut store,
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
            &mut store,
            WASI_IO_STREAMS,
            "[method]output-stream.blocking-write-and-flush",
            &[ComponentVal::Borrow(os_h), ComponentVal::bytes(b"hello-tr")],
        )
        .unwrap();
        inst.drop_resource(&mut store, os_h).unwrap();

        let tr_fields = new_fields(&mut store);
        inst.call_interface(
            &mut store,
            WASI_HTTP_TYPES,
            "[method]fields.append",
            &[
                ComponentVal::Borrow(tr_fields),
                ComponentVal::String("x-out-trailer".into()),
                ComponentVal::bytes(b"sent-ok"),
            ],
        )
        .unwrap();
        inst.call_interface(
            &mut store,
            WASI_HTTP_TYPES,
            "[static]outgoing-body.finish",
            &[
                ComponentVal::Own(ob_h),
                ComponentVal::some(ComponentVal::Own(tr_fields)),
            ],
        )
        .unwrap();

        let Some(ComponentVal::Result(Ok(Some(fut_v)))) = inst
            .call_interface(
                &mut store,
                WASI_HTTP_OUTGOING_HANDLER,
                "handle",
                &[ComponentVal::Own(req_h), ComponentVal::none()],
            )
            .unwrap()
        else {
            panic!("handle failed");
        };
        let ComponentVal::Own(fut_h) = *fut_v else {
            panic!("expected future");
        };
        let res = wait_future(&mut store, fut_h);
        let ComponentVal::Option(Some(outer)) = res else {
            panic!("expected Some");
        };
        let ComponentVal::Result(Ok(Some(inner))) = *outer else {
            panic!("expected Ok");
        };
        let ComponentVal::Result(Ok(Some(resp_v))) = *inner else {
            panic!("expected Ok(resp)");
        };
        let ComponentVal::Own(resp_h) = *resp_v else {
            panic!("expected resp handle");
        };
        let (st, echoed) = read_resp(&mut store, resp_h);
        assert_eq!(st, 200);
        let echoed_str = String::from_utf8_lossy(&echoed);
        assert!(
            echoed_str
                .to_ascii_lowercase()
                .contains("transfer-encoding: chunked")
                && echoed_str.contains("hello-tr")
                && echoed_str
                    .to_ascii_lowercase()
                    .contains("x-out-trailer: sent-ok"),
            "expected chunked wire request with trailer, got:\n{echoed_str}"
        );
        inst.drop_resource(&mut store, fut_h).unwrap();
    }

    // --- Finding #16: Unfinished outgoing request body fails on timeout, NEVER sends partial ---
    {
        let req_h = make_req(&mut store, 2, "post", "/never-sent");
        let Some(ComponentVal::Result(Ok(Some(ob_v)))) = inst
            .call_interface(
                &mut store,
                WASI_HTTP_TYPES,
                "[method]outgoing-request.body",
                &[ComponentVal::Borrow(req_h)],
            )
            .unwrap()
        else {
            panic!("body failed");
        };
        let ComponentVal::Own(ob_h) = *ob_v else {
            panic!("expected body");
        };
        let Some(ComponentVal::Result(Ok(Some(os_v)))) = inst
            .call_interface(
                &mut store,
                WASI_HTTP_TYPES,
                "[method]outgoing-body.write",
                &[ComponentVal::Borrow(ob_h)],
            )
            .unwrap()
        else {
            panic!("write failed");
        };
        let ComponentVal::Own(os_h) = *os_v else {
            panic!("expected stream");
        };
        inst.call_interface(
            &mut store,
            WASI_IO_STREAMS,
            "[method]output-stream.blocking-write-and-flush",
            &[
                ComponentVal::Borrow(os_h),
                ComponentVal::bytes(b"partial-only"),
            ],
        )
        .unwrap();

        // Set short 50ms timeout; DO NOT call `outgoing-body.finish`!
        let Some(ComponentVal::Own(opt_h)) = inst
            .call_interface(
                &mut store,
                WASI_HTTP_TYPES,
                "[constructor]request-options",
                &[],
            )
            .unwrap()
        else {
            panic!("options ctor failed");
        };
        inst.call_interface(
            &mut store,
            WASI_HTTP_TYPES,
            "[method]request-options.set-between-bytes-timeout",
            &[
                ComponentVal::Borrow(opt_h),
                ComponentVal::some(ComponentVal::U64(50_000_000)),
            ],
        )
        .unwrap();

        let Some(ComponentVal::Result(Ok(Some(fut_v)))) = inst
            .call_interface(
                &mut store,
                WASI_HTTP_OUTGOING_HANDLER,
                "handle",
                &[
                    ComponentVal::Own(req_h),
                    ComponentVal::some(ComponentVal::Own(opt_h)),
                ],
            )
            .unwrap()
        else {
            panic!("handle failed");
        };
        let ComponentVal::Own(fut_h) = *fut_v else {
            panic!("expected future");
        };
        let res = wait_future(&mut store, fut_h);
        let ComponentVal::Option(Some(outer)) = res else {
            panic!("expected Some");
        };
        let ComponentVal::Result(Ok(Some(inner))) = *outer else {
            panic!("expected Ok");
        };
        let ComponentVal::Result(Err(Some(err_code))) = *inner else {
            panic!("unfinished body MUST fail with timeout error, got {inner:?}");
        };
        assert_eq!(variant_disc(&err_code), 10); // connection-write-timeout
        assert_eq!(
            partial_hits.load(Ordering::SeqCst),
            0,
            "unfinished request body must never be transmitted to server"
        );
        inst.drop_resource(&mut store, fut_h).unwrap();
        inst.drop_resource(&mut store, os_h).unwrap();
        inst.drop_resource(&mut store, ob_h).unwrap();
    }

    // --- Finding #17: first-byte-timeout (500ms) vs between-bytes-timeout (50ms) ---
    {
        let req_h = make_req(&mut store, 0, "get", "/slow-mid-body");
        let Some(ComponentVal::Own(opt_h)) = inst
            .call_interface(
                &mut store,
                WASI_HTTP_TYPES,
                "[constructor]request-options",
                &[],
            )
            .unwrap()
        else {
            panic!("options ctor failed");
        };
        inst.call_interface(
            &mut store,
            WASI_HTTP_TYPES,
            "[method]request-options.set-first-byte-timeout",
            &[
                ComponentVal::Borrow(opt_h),
                ComponentVal::some(ComponentVal::U64(500_000_000)),
            ],
        )
        .unwrap();
        inst.call_interface(
            &mut store,
            WASI_HTTP_TYPES,
            "[method]request-options.set-between-bytes-timeout",
            &[
                ComponentVal::Borrow(opt_h),
                ComponentVal::some(ComponentVal::U64(50_000_000)),
            ],
        )
        .unwrap();

        let t0 = Instant::now();
        let Some(ComponentVal::Result(Ok(Some(fut_v)))) = inst
            .call_interface(
                &mut store,
                WASI_HTTP_OUTGOING_HANDLER,
                "handle",
                &[
                    ComponentVal::Own(req_h),
                    ComponentVal::some(ComponentVal::Own(opt_h)),
                ],
            )
            .unwrap()
        else {
            panic!("handle failed");
        };
        let ComponentVal::Own(fut_h) = *fut_v else {
            panic!("expected future");
        };
        let res = wait_future(&mut store, fut_h);
        let elapsed = t0.elapsed();
        let ComponentVal::Option(Some(outer)) = res else {
            panic!("expected Some");
        };
        let ComponentVal::Result(Ok(Some(inner))) = *outer else {
            panic!("expected Ok");
        };
        let ComponentVal::Result(Err(Some(err_code))) = *inner else {
            panic!("expected between-bytes-timeout error, got {inner:?}");
        };
        assert_eq!(variant_disc(&err_code), 9); // connection-read-timeout
        assert!(
            elapsed < Duration::from_millis(240),
            "between-bytes-timeout (50ms) should fire before 250ms stall / 500ms first-byte-timeout, elapsed={elapsed:?}"
        );
        inst.drop_resource(&mut store, fut_h).unwrap();
    }

    // --- Finding #19: Completed HTTP request releases in-flight quota while future retained ---
    {
        // Note: max_inflight_http_requests == 1 on this linker!
        let req1 = make_req(&mut store, 0, "get", "/quota-ok");
        let Some(ComponentVal::Result(Ok(Some(f1_v)))) = inst
            .call_interface(
                &mut store,
                WASI_HTTP_OUTGOING_HANDLER,
                "handle",
                &[ComponentVal::Own(req1), ComponentVal::none()],
            )
            .unwrap()
        else {
            panic!("req1 failed");
        };
        let ComponentVal::Own(fut1) = *f1_v else {
            panic!("expected fut1");
        };
        // Wait for fut1 to complete, and INTENTIONALLY RETAIN `fut1` without dropping it!
        let _ = wait_future(&mut store, fut1);

        // Request 2 MUST succeed immediately even though `fut1` is still live!
        let req2 = make_req(&mut store, 0, "get", "/quota-ok");
        let Some(ComponentVal::Result(Ok(Some(f2_v)))) = inst
            .call_interface(
                &mut store,
                WASI_HTTP_OUTGOING_HANDLER,
                "handle",
                &[ComponentVal::Own(req2), ComponentVal::none()],
            )
            .unwrap()
        else {
            panic!("req2 failed with quota exhaustion while completed fut1 was retained!");
        };
        let ComponentVal::Own(fut2) = *f2_v else {
            panic!("expected fut2");
        };
        let res2 = wait_future(&mut store, fut2);
        let ComponentVal::Option(Some(outer)) = res2 else {
            panic!("expected Some");
        };
        let ComponentVal::Result(Ok(Some(inner))) = *outer else {
            panic!("expected Ok");
        };
        let ComponentVal::Result(Ok(Some(resp_v))) = *inner else {
            panic!("expected Ok(resp2)");
        };
        let ComponentVal::Own(resp2) = *resp_v else {
            panic!("expected resp2");
        };
        let (st2, body2) = read_resp(&mut store, resp2);
        assert_eq!(st2, 200);
        assert_eq!(body2, b"ok");
        inst.drop_resource(&mut store, fut2).unwrap();
        inst.drop_resource(&mut store, fut1).unwrap();
    }

    srv_stop.store(true, Ordering::Release);
    srv_thread.join().unwrap();
}

// =============================================================================
// Findings #14, #15 (server), #18, #21: Live HTTP/1.1 server regressions
// =============================================================================

/// Builds a WASI HTTP `incoming-handler@0.2.0` component supporting:
/// - `/204`: returns 204 No Content with non-empty body written (server must strip framing & body)
/// - `/head`: returns 200 OK with `"body-hidden-on-head"` (server must omit body for HEAD)
/// - `/trailers`: reads incoming request trailers via `incoming-body.finish` -> `future-trailers.get`,
///   echoes `"tr=1"` or `"tr=0"` in body, AND attaches outgoing trailer `x-server-trailer: resp-ok`!
/// - `/many-headers`: returns 200 OK `"headers-ok"` (tests >256 header limit config!)
fn build_http_server_test_component() -> Vec<u8> {
    let mut m = CoreMod::new();
    m.import_memory("env", "memory", 4);
    m.data(100, b"body-hidden-on-head"); // 19 bytes
    m.data(140, b"x-server-trailer"); // 16 bytes
    m.data(160, b"resp-ok"); // 7 bytes
    m.data(180, b"tr=1"); // 4 bytes
    m.data(190, b"tr=0"); // 4 bytes
    m.data(200, b"headers-ok"); // 10 bytes

    let ty_i32_i32_void = m.ty(&[CORE_I32, CORE_I32], &[]);
    let ty_i32_i32 = m.ty(&[CORE_I32], &[CORE_I32]);
    let ty_void_i32 = m.ty(&[], &[CORE_I32]);
    let ty_append = m.ty(&[CORE_I32; 6], &[]);
    let ty_set_status = m.ty(&[CORE_I32, CORE_I32], &[CORE_I32]);
    let ty_bwrite = m.ty(&[CORE_I32, CORE_I32, CORE_I32, CORE_I32], &[]);
    let ty_ofin = m.ty(&[CORE_I32, CORE_I32, CORE_I32, CORE_I32], &[]);
    let ty_oset = m.ty(
        &[
            CORE_I32, CORE_I32, CORE_I32, CORE_I32, 0x7e, CORE_I32, CORE_I32, CORE_I32, CORE_I32,
        ],
        &[],
    );

    let imp_req_path = m.import_func("http", "req-path", ty_i32_i32_void);
    let imp_req_consume = m.import_func("http", "req-consume", ty_i32_i32_void);
    let imp_in_finish = m.import_func("http", "in-finish", ty_i32_i32);
    let imp_tr_get = m.import_func("http", "tr-get", ty_i32_i32_void);
    let imp_fields_new = m.import_func("http", "fields-new", ty_void_i32);
    let imp_fields_append = m.import_func("http", "fields-append", ty_append);
    let imp_resp_new = m.import_func("http", "resp-new", ty_i32_i32);
    let imp_resp_status = m.import_func("http", "resp-set-status", ty_set_status);
    let imp_resp_body = m.import_func("http", "resp-body", ty_i32_i32_void);
    let imp_out_write = m.import_func("http", "out-body-write", ty_i32_i32_void);
    let imp_out_finish = m.import_func("http", "out-body-finish", ty_ofin);
    let imp_out_set = m.import_func("http", "outparam-set", ty_oset);
    let imp_bwrite = m.import_func("streams", "blocking-write", ty_bwrite);

    // locals: 0=req, 1=outparam, 2=path_ptr, 3=first_char_after_slash, 4=status,
    // 5=body_ptr, 6=body_len, 7=send_tr, 8=resp_h, 9=ob_h, 10=os_h, 11=tr_h
    let mut b = Vec::new();
    // req.path-with-query(req, 1024) -> option<string> { disc@0, ptr@4, len@8 }
    push_local_get(&mut b, 0);
    push_i32_const(&mut b, 1024);
    push_call(&mut b, imp_req_path);
    push_i32_const(&mut b, 1024);
    push_i32_load(&mut b, 4);
    push_local_set(&mut b, 2);
    // Load byte at path[1] to distinguish:
    // '2' (50) => /204, 'h' (104) => /head, 't' (116) => /trailers, 'm' (109) => /many-headers
    push_local_get(&mut b, 2);
    push_i32_load8_u(&mut b, 1);
    push_local_set(&mut b, 3);

    // Default: 200, "headers-ok" (200, 10), send_tr=0
    push_i32_const(&mut b, 200);
    push_local_set(&mut b, 4);
    push_i32_const(&mut b, 200);
    push_local_set(&mut b, 5);
    push_i32_const(&mut b, 10);
    push_local_set(&mut b, 6);
    push_i32_const(&mut b, 0);
    push_local_set(&mut b, 7);

    // if ch == '2' (50) -> status=204, body="body-hidden-on-head" (100, 19)
    push_local_get(&mut b, 3);
    push_i32_const(&mut b, 50);
    b.extend_from_slice(&[0x46, 0x04, 0x40]);
    push_i32_const(&mut b, 204);
    push_local_set(&mut b, 4);
    push_i32_const(&mut b, 100);
    push_local_set(&mut b, 5);
    push_i32_const(&mut b, 19);
    push_local_set(&mut b, 6);
    b.push(0x0b);

    // if ch == 'h' (104) -> status=200, body="body-hidden-on-head" (100, 19)
    push_local_get(&mut b, 3);
    push_i32_const(&mut b, 104);
    b.extend_from_slice(&[0x46, 0x04, 0x40]);
    push_i32_const(&mut b, 200);
    push_local_set(&mut b, 4);
    push_i32_const(&mut b, 100);
    push_local_set(&mut b, 5);
    push_i32_const(&mut b, 19);
    push_local_set(&mut b, 6);
    b.push(0x0b);

    // if ch == 't' (116) -> consume incoming body -> finish -> future-trailers.get!
    push_local_get(&mut b, 3);
    push_i32_const(&mut b, 116);
    b.extend_from_slice(&[0x46, 0x04, 0x40]);
    push_local_get(&mut b, 0);
    push_i32_const(&mut b, 1200);
    push_call(&mut b, imp_req_consume);
    // in_body @ 1204 -> finish -> future-trailers
    push_i32_const(&mut b, 1200);
    push_i32_load(&mut b, 4);
    push_call(&mut b, imp_in_finish);
    // future-trailers.get(ft, 1312) (8-byte aligned):
    // option<result<result<option<fields>, error-code>, _>>:
    //   +0: outer option disc (1=Some)
    //   +8: outer result disc (0=Ok)
    //   +16: inner result disc (0=Ok)
    //   +24: option<fields> disc (1=Some, 0=None)
    push_i32_const(&mut b, 1312);
    push_call(&mut b, imp_tr_get);
    push_i32_const(&mut b, 1312);
    push_i32_load8_u(&mut b, 24);
    b.extend_from_slice(&[0x04, 0x40]); // if trailers present
    push_i32_const(&mut b, 180); // "tr=1"
    push_local_set(&mut b, 5);
    b.push(0x05); // else
    push_i32_const(&mut b, 190); // "tr=0"
    push_local_set(&mut b, 5);
    b.push(0x0b);
    push_i32_const(&mut b, 4);
    push_local_set(&mut b, 6);
    push_i32_const(&mut b, 1);
    push_local_set(&mut b, 7);
    b.push(0x0b);

    // Construct outgoing-response(fields::new())
    push_call(&mut b, imp_fields_new);
    push_call(&mut b, imp_resp_new);
    push_local_set(&mut b, 8);
    push_local_get(&mut b, 8);
    push_local_get(&mut b, 4);
    push_call(&mut b, imp_resp_status);
    b.push(0x1a);

    // outgoing-response.body(resp, 1400) -> ob_h @ 1404
    push_local_get(&mut b, 8);
    push_i32_const(&mut b, 1400);
    push_call(&mut b, imp_resp_body);
    push_i32_const(&mut b, 1400);
    push_i32_load(&mut b, 4);
    push_local_set(&mut b, 9);

    // outgoing-body.write(ob_h, 1424) -> os_h @ 1428
    push_local_get(&mut b, 9);
    push_i32_const(&mut b, 1424);
    push_call(&mut b, imp_out_write);
    push_i32_const(&mut b, 1424);
    push_i32_load(&mut b, 4);
    push_local_set(&mut b, 10);

    // blocking-write-and-flush(os_h, body_ptr, body_len, 1440)
    push_local_get(&mut b, 10);
    push_local_get(&mut b, 5);
    push_local_get(&mut b, 6);
    push_i32_const(&mut b, 1440);
    push_call(&mut b, imp_bwrite);

    // If send_tr == 1, construct trailer fields and pass Some(tr_h) to outgoing-body.finish
    push_local_get(&mut b, 7);
    b.extend_from_slice(&[0x04, 0x40]);
    push_call(&mut b, imp_fields_new);
    push_local_set(&mut b, 11);
    push_local_get(&mut b, 11);
    push_i32_const(&mut b, 140);
    push_i32_const(&mut b, 16);
    push_i32_const(&mut b, 160);
    push_i32_const(&mut b, 7);
    push_i32_const(&mut b, 1464);
    push_call(&mut b, imp_fields_append);
    push_local_get(&mut b, 9);
    push_i32_const(&mut b, 1); // Some
    push_local_get(&mut b, 11);
    push_i32_const(&mut b, 1480);
    push_call(&mut b, imp_out_finish);
    b.push(0x05); // else None
    push_local_get(&mut b, 9);
    push_i32_const(&mut b, 0); // None
    push_i32_const(&mut b, 0);
    push_i32_const(&mut b, 1480);
    push_call(&mut b, imp_out_finish);
    b.push(0x0b);

    // response-outparam.set(outparam, Ok(resp))
    push_local_get(&mut b, 1);
    push_i32_const(&mut b, 0);
    push_local_get(&mut b, 8);
    push_i32_const(&mut b, 0);
    b.push(0x42);
    b.push(0x00); // i64.const 0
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
    let c_bwrite = cb.lower_iface(
        i_streams,
        "[method]output-stream.blocking-write-and-flush",
        &opts,
    );

    let bag_env = cb.core_instance_from_exports(&[("memory", 0x02, mem)]);
    let bag_http = cb.core_instance_from_exports(&[
        ("req-path", 0x00, c_rpath),
        ("req-consume", 0x00, c_rcons),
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
fn findings_14_15_18_21_http_server_framing_trailers_host_and_header_limits() {
    let engine = Engine::new(&Config::new()).unwrap();
    let comp = NativeComponent::from_binary(&engine, &build_http_server_test_component()).unwrap();

    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();

    // Configure higher max_http_headers = 300 (Finding #21) & handle 6 requests total.
    let srv_engine = engine.clone();
    let srv_comp = comp.clone();
    let ctx_calls = Arc::new(AtomicUsize::new(0));
    let ctx_calls_srv = Arc::clone(&ctx_calls);
    let server = thread::spawn(move || {
        let cfg = HttpServerConfig {
            wasi_config: WasiP2Config::new()
                .with_max_http_headers(300)
                .with_max_http_header_bytes(128 * 1024),
            max_requests: Some(6),
            ..HttpServerConfig::default()
        };
        serve_wasi_http(&srv_engine, &srv_comp, listener, cfg, move || {
            ctx_calls_srv.fetch_add(1, Ordering::SeqCst);
            WasiHostCtxBuilder::new().build()
        })
        .unwrap();
    });

    let send_raw = |raw: &[u8]| -> String {
        let mut s = TcpStream::connect(addr).unwrap();
        s.write_all(raw).unwrap();
        s.flush().unwrap();
        let mut resp = Vec::new();
        s.read_to_end(&mut resp).unwrap();
        String::from_utf8(resp).unwrap()
    };

    // 1. Finding #14 (HEAD): must NOT emit body bytes!
    let r_head = send_raw(b"HEAD /head HTTP/1.1\r\nHost: localhost\r\n\r\n");
    assert!(r_head.starts_with("HTTP/1.1 200 OK\r\n"), "got: {r_head}");
    assert!(
        r_head.ends_with("\r\n\r\n"),
        "HEAD emitted body bytes: {r_head:?}"
    );

    // 2. Finding #14 (204): must NOT emit Content-Length, Transfer-Encoding, or body bytes!
    let r_204 = send_raw(b"GET /204 HTTP/1.1\r\nHost: localhost\r\n\r\n");
    assert!(
        r_204.starts_with("HTTP/1.1 204 No Content\r\n"),
        "got: {r_204}"
    );
    assert!(
        !r_204.to_ascii_lowercase().contains("content-length"),
        "got: {r_204}"
    );
    assert!(
        !r_204.to_ascii_lowercase().contains("transfer-encoding"),
        "got: {r_204}"
    );
    assert!(
        r_204.ends_with("\r\n\r\n"),
        "204 emitted body bytes: {r_204:?}"
    );

    // 3. Finding #15 (server incoming + outgoing trailers):
    let r_tr = send_raw(
        b"POST /trailers HTTP/1.1\r\nHost: localhost\r\nTransfer-Encoding: chunked\r\n\r\n2\r\nhi\r\n0\r\nX-Client-Trailer: req-ok\r\n\r\n",
    );
    assert!(r_tr.starts_with("HTTP/1.1 200 OK\r\n"), "got: {r_tr}");
    assert!(
        r_tr.to_ascii_lowercase()
            .contains("transfer-encoding: chunked")
            && r_tr.contains("4\r\ntr=1\r\n")
            && r_tr
                .to_ascii_lowercase()
                .contains("x-server-trailer: resp-ok"),
        "expected incoming trailer seen (`tr=1`) AND outgoing chunked trailer, got:\n{r_tr:?}"
    );

    // 4 & 5. Finding #18: missing Host and duplicate Host on HTTP/1.1 rejected with 400 BEFORE component!
    let before_bad_host = ctx_calls.load(Ordering::SeqCst);
    let r_no_host = send_raw(b"GET /head HTTP/1.1\r\nUser-Agent: test\r\n\r\n");
    assert!(
        r_no_host.starts_with("HTTP/1.1 400 Bad Request\r\n"),
        "got: {r_no_host}"
    );
    let r_dup_host = send_raw(b"GET /head HTTP/1.1\r\nHost: a.local\r\nHost: b.local\r\n\r\n");
    assert!(
        r_dup_host.starts_with("HTTP/1.1 400 Bad Request\r\n"),
        "got: {r_dup_host}"
    );
    assert_eq!(
        ctx_calls.load(Ordering::SeqCst),
        before_bad_host,
        "requests with missing/duplicate Host must not invoke the component"
    );

    // 6. Finding #21: 270 valid headers accepted under configured limit 300 (must NOT 500!)
    let mut big_req = b"GET /many-headers HTTP/1.1\r\nHost: localhost\r\n".to_vec();
    for i in 0..270 {
        big_req.extend_from_slice(format!("X-Custom-{i}: val{i}\r\n").as_bytes());
    }
    big_req.extend_from_slice(b"\r\n");
    let r_big = send_raw(&big_req);
    assert!(
        r_big.starts_with("HTTP/1.1 200 OK\r\n") && r_big.ends_with("headers-ok"),
        "270 headers under max_http_headers=300 must succeed with 200, got: {r_big:?}"
    );

    server.join().unwrap();
}

// =============================================================================
// Finding #20: `wasi:random/insecure*` isolated across independent Stores
// =============================================================================

#[test]
fn finding_20_insecure_random_state_is_isolated_per_store_sharing_one_linker() {
    let engine = Engine::new(&Config::new()).unwrap();
    let comp = NativeComponent::from_binary(
        &engine,
        &build_wasi_passthrough_component(&[WASI_RANDOM_INSECURE, WASI_RANDOM_INSECURE_SEED]),
    )
    .unwrap();

    // ONE shared linker reused across three independent Stores!
    let mut linker = NativeComponentLinker::<WasiHostCtx>::new(&engine);
    add_wasi_p2_with_config_to_linker(&mut linker, WasiP2Config::new(), |c| c).unwrap();

    let run_store = |seed: u64| {
        let mut b = WasiHostCtxBuilder::new();
        b.deterministic_random(seed);
        let mut store = Store::new(&engine, b.build());
        let inst = linker.instantiate(&mut store, &comp).unwrap();

        let seed_pair = inst
            .call_interface(&mut store, WASI_RANDOM_INSECURE_SEED, "insecure-seed", &[])
            .unwrap()
            .unwrap();
        // Second call in the same Store must return the same cached seed pair.
        let seed_pair_again = inst
            .call_interface(&mut store, WASI_RANDOM_INSECURE_SEED, "insecure-seed", &[])
            .unwrap()
            .unwrap();
        assert_eq!(seed_pair, seed_pair_again);

        let u1 = inst
            .call_interface(
                &mut store,
                WASI_RANDOM_INSECURE,
                "get-insecure-random-u64",
                &[],
            )
            .unwrap()
            .unwrap();
        let b1 = inst
            .call_interface(
                &mut store,
                WASI_RANDOM_INSECURE,
                "get-insecure-random-bytes",
                &[ComponentVal::U64(16)],
            )
            .unwrap()
            .unwrap();
        (seed_pair, u1, b1)
    };

    let (seed_a, u_a, bytes_a) = run_store(1111);
    let (seed_b, u_b, bytes_b) = run_store(2222);
    let (seed_a2, u_a2, bytes_a2) = run_store(1111);

    assert_ne!(
        seed_a, seed_b,
        "independent Stores with different seeds must not share insecure-seed"
    );
    assert_ne!(
        u_a, u_b,
        "independent Stores must not share get-insecure-random-u64 stream"
    );
    assert_ne!(
        bytes_a, bytes_b,
        "independent Stores must not share get-insecure-random-bytes stream"
    );
    assert_eq!(
        seed_a, seed_a2,
        "same deterministic seed must reproduce identical insecure-seed"
    );
    assert_eq!(
        u_a, u_a2,
        "same deterministic seed must reproduce identical insecure-u64"
    );
    assert_eq!(
        bytes_a, bytes_a2,
        "same deterministic seed must reproduce identical insecure-bytes"
    );
}

#[test]
fn finding_3b_twelve_param_mixed_call_async_suspends_on_managed_fiber() {
    const CORE_I64: u8 = 0x7e;
    const COMP_U64: u8 = 0x77;

    let engine = Engine::new(&Config::new()).unwrap();

    // Core module exporting `sum12` taking 12 flat params (>10 `WasmParams` tuple ceiling,
    // exercising `wtime_aot_host::Func::call_async` dynamic fiber dispatch) and calling an
    // async host import that yields `Poll::Pending` before returning.
    let mut m = CoreMod::new();
    let ty_i64_i64 = m.ty(&[CORE_I64], &[CORE_I64]);
    let ty_12 = m.ty(
        &[
            CORE_I32, CORE_I64, CORE_I32, CORE_I64, CORE_I32, CORE_I64, CORE_I32, CORE_I64,
            CORE_I32, CORE_I64, CORE_I32, CORE_I64,
        ],
        &[CORE_I64],
    );
    let imp_pause = m.import_func("host", "pause_add", ty_i64_i64);

    let mut body = Vec::new();
    // Accumulate all 12 params (extending even-indexed i32 params via i64.extend_i32_u).
    push_local_get(&mut body, 0);
    body.push(0xad); // i64.extend_i32_u
    for i in 1u32..12 {
        push_local_get(&mut body, i);
        if i % 2 == 0 {
            body.push(0xad); // i64.extend_i32_u
        }
        body.push(0x7c); // i64.add
    }
    push_call(&mut body, imp_pause);
    body.push(0x0b);
    let f_sum12 = m.func(ty_12, &[], body);
    m.export_func("sum12", f_sum12);

    let mut cb = CompBuilder::new();
    let t_pause = cb.func_type(
        &[("x", ValTypeEnc::Prim(COMP_U64))],
        Some(ValTypeEnc::Prim(COMP_U64)),
    );
    let f_pause = cb.import_func("pause-add", t_pause);
    let low_pause = cb.canon_lower(f_pause, &[]);
    let bag_host = cb.core_instance_from_exports(&[("pause_add", 0x00, low_pause)]);
    let cm = cb.core_module(&m.finish());
    let ci = cb.instantiate_core(cm, &[("host", bag_host)]);

    let t_sum12 = cb.func_type(
        &[
            ("a0", ValTypeEnc::Prim(COMP_U32)),
            ("a1", ValTypeEnc::Prim(COMP_U64)),
            ("a2", ValTypeEnc::Prim(COMP_U32)),
            ("a3", ValTypeEnc::Prim(COMP_U64)),
            ("a4", ValTypeEnc::Prim(COMP_U32)),
            ("a5", ValTypeEnc::Prim(COMP_U64)),
            ("a6", ValTypeEnc::Prim(COMP_U32)),
            ("a7", ValTypeEnc::Prim(COMP_U64)),
            ("a8", ValTypeEnc::Prim(COMP_U32)),
            ("a9", ValTypeEnc::Prim(COMP_U64)),
            ("a10", ValTypeEnc::Prim(COMP_U32)),
            ("a11", ValTypeEnc::Prim(COMP_U64)),
        ],
        Some(ValTypeEnc::Prim(COMP_U64)),
    );
    let lf_sum12 = cb.lift_core(ci, "sum12", &[], t_sum12);
    cb.export_func("sum12", lf_sum12);

    let comp = NativeComponent::from_binary(&engine, &cb.finish()).unwrap();
    let mut linker = NativeComponentLinker::<()>::new(&engine);
    let yield_count = Arc::new(AtomicUsize::new(0));
    let yc = Arc::clone(&yield_count);
    linker
        .func_async(
            "pause-add",
            ComponentFuncType::new(vec![("x".into(), ValType::U64)], Some(ValType::U64)),
            move |ctx, args| {
                let ComponentVal::U64(x) = args[0] else {
                    unreachable!("unexpected arg: {:?}", args[0])
                };
                let yc = Arc::clone(&yc);
                Box::pin(async move {
                    // Explicitly yield Pending once so any synchronous fallback would trap/panic!
                    let _ = YieldOnce {
                        yielded: false,
                        value: 0,
                    }
                    .await;
                    yc.fetch_add(1, Ordering::Relaxed);
                    Ok((ctx, Some(ComponentVal::U64(x + 1000))))
                })
            },
        )
        .unwrap();

    let mut store = Store::new(&engine, ());
    let inst = linker.instantiate(&mut store, &comp).unwrap();
    let rt = AsyncComponentRuntime::new();
    let out = rt
        .block_on(inst.call_async(
            &mut store,
            "sum12",
            &[
                ComponentVal::U32(1),
                ComponentVal::U64(2),
                ComponentVal::U32(3),
                ComponentVal::U64(4),
                ComponentVal::U32(5),
                ComponentVal::U64(6),
                ComponentVal::U32(7),
                ComponentVal::U64(8),
                ComponentVal::U32(9),
                ComponentVal::U64(10),
                ComponentVal::U32(11),
                ComponentVal::U64(12),
            ],
        ))
        .expect("12-param mixed async call must run on managed fiber without sync fallback");
    assert_eq!(out, Some(ComponentVal::U64(78 + 1000)));
    assert_eq!(yield_count.load(Ordering::Relaxed), 1);
}
