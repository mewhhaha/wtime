#![forbid(unsafe_code)]
//! Comprehensive end-to-end integration and security tests for `wtime-component-host`:
//! 1. Zero-allocation `TypedComponentFunc<P, R>` across scalars, unit, `&str`/`String`,
//!    `&[u8]`/`Vec<u8>`, `Option`, `Result`, tuples up to 8 elements, type-mismatch rejection,
//!    interface typed funcs, and direct core-to-core flat scalar adapter bypass.
//! 2. WASI Preview 2 `wasi:sockets@0.2.0` (TCP client/server, UDP echo, DNS `ip-name-lookup`,
//!    default-deny `WasiNetPolicy::DenyAll`, `AllowLoopbackOnly`, socket quota limits),
//!    `wasi:random/insecure*`, and `wasi:cli/terminal-*`.
//! 3. WASI Preview 2 `wasi:http@0.2.0` (`run_wasi_http_incoming_handler`,
//!    `wasi:http/outgoing-handler` against live loopback HTTP/1.1 server including chunked
//!    responses, CRLF injection rejection, CL+TE smuggling rejection, policy enforcement,
//!    and live `serve_wasi_http`).
//! 4. Cooperative single-threaded `AsyncComponentRuntime` executing 4 concurrent AOT WASI P2
//!    components over `call_async` + async `wasi:io/poll` + monotonic timers + loopback HTTP
//!    on one OS thread with overlapping wall-clock latency (~1x instead of 4x).

use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream};
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::thread;
use std::time::{Duration, Instant};

use wtime_aot_host::{Config, Engine, Store};
use wtime_component_host::{
    AsyncComponentRuntime, COMPONENT_HEADER, CORE_WASM_HEADER, ComponentErrorKind,
    ComponentFuncType, ComponentVal, HttpRequest, HttpServerConfig, NativeComponent,
    NativeComponentLinker, TypedComponentFunc, ValType, WASI_CLI_RUN, WASI_CLI_STDOUT,
    WASI_CLI_TERMINAL_INPUT, WASI_CLI_TERMINAL_OUTPUT, WASI_CLI_TERMINAL_STDERR,
    WASI_CLI_TERMINAL_STDIN, WASI_CLI_TERMINAL_STDOUT, WASI_CLOCKS_MONOTONIC,
    WASI_HTTP_INCOMING_HANDLER, WASI_HTTP_OUTGOING_HANDLER, WASI_HTTP_TYPES, WASI_IO_POLL,
    WASI_IO_STREAMS, WASI_RANDOM_INSECURE, WASI_RANDOM_INSECURE_SEED,
    WASI_SOCKETS_INSTANCE_NETWORK, WASI_SOCKETS_IP_NAME_LOOKUP, WASI_SOCKETS_TCP,
    WASI_SOCKETS_TCP_CREATE_SOCKET, WASI_SOCKETS_UDP, WASI_SOCKETS_UDP_CREATE_SOCKET, WasiHostCtx,
    WasiHostCtxBuilder, WasiNetPolicy, WasiP2Config, add_wasi_p2_to_linker,
    add_wasi_p2_with_config_async_to_linker, add_wasi_p2_with_config_to_linker,
    component_error_kind, encode_http_chunked, run_wasi_http_incoming_handler,
    run_wasi_p2_command_async, serve_wasi_http,
};

// =============================================================================
// Minimal Zero-Dep Core Wasm & Component Binary Builders
// =============================================================================

fn push_leb_u32(out: &mut Vec<u8>, mut v: u32) {
    loop {
        let byte = (v & 0x7f) as u8;
        v >>= 7;
        if v == 0 {
            out.push(byte);
            break;
        }
        out.push(byte | 0x80);
    }
}

fn push_leb_i32(out: &mut Vec<u8>, mut v: i32) {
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

fn push_leb_i64(out: &mut Vec<u8>, mut v: i64) {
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

fn push_s33(out: &mut Vec<u8>, mut v: i64) {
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
    push_leb_u32(out, s.len() as u32);
    out.extend_from_slice(s.as_bytes());
}

fn push_section(out: &mut Vec<u8>, id: u8, payload: &[u8]) {
    out.push(id);
    push_leb_u32(out, payload.len() as u32);
    out.extend_from_slice(payload);
}

const CORE_I32: u8 = 0x7f;
const CORE_I64: u8 = 0x7e;
const CORE_F32: u8 = 0x7d;
const CORE_F64: u8 = 0x7c;

const COMP_BOOL: u8 = 0x7f;
const COMP_S8: u8 = 0x7e;
const COMP_U8: u8 = 0x7d;
const COMP_S16: u8 = 0x7c;
const COMP_U16: u8 = 0x7b;
const COMP_U32: u8 = 0x79;
const COMP_S64: u8 = 0x78;
const COMP_F32: u8 = 0x76;
const COMP_F64: u8 = 0x75;
const COMP_CHAR: u8 = 0x74;
const COMP_STRING: u8 = 0x73;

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

    fn global_i32_mut(&mut self, init: i32) -> u32 {
        let idx = self.globals.len() as u32;
        let mut expr = vec![0x41];
        push_leb_i32(&mut expr, init);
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

    fn add_bump_realloc(&mut self, heap_start: i32) -> u32 {
        let heap_g = self.global_i32_mut(heap_start);
        let ty = self.ty(&[CORE_I32, CORE_I32, CORE_I32, CORE_I32], &[CORE_I32]);
        let mut body = Vec::new();
        body.push(0x23);
        push_leb_u32(&mut body, heap_g);
        body.extend_from_slice(&[0x20, 2, 0x41, 1, 0x6b, 0x6a]);
        body.extend_from_slice(&[0x20, 2, 0x41, 1, 0x6b, 0x41, 0x7f, 0x73, 0x71]);
        body.extend_from_slice(&[0x22, 4]);
        body.extend_from_slice(&[0x20, 3, 0x6a, 0x24]);
        push_leb_u32(&mut body, heap_g);
        body.extend_from_slice(&[0x20, 4, 0x0b]);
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
            for (m, n, kind) in &self.imports {
                push_str(&mut s, m);
                push_str(&mut s, n);
                match kind {
                    CoreImportKind::Func(idx) => {
                        s.push(0x00);
                        push_leb_u32(&mut s, *idx);
                    }
                    CoreImportKind::Memory(min_pages) => {
                        s.push(0x02);
                        s.push(0x00);
                        push_leb_u32(&mut s, *min_pages);
                    }
                }
            }
            push_section(&mut out, 2, &s);
        }
        if !self.funcs.is_empty() {
            let mut s = Vec::new();
            push_leb_u32(&mut s, self.funcs.len() as u32);
            for (ty, _, _) in &self.funcs {
                push_leb_u32(&mut s, *ty);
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
                let mut fn_bytes = Vec::new();
                push_leb_u32(&mut fn_bytes, locals.len() as u32);
                for (cnt, vt) in locals {
                    push_leb_u32(&mut fn_bytes, *cnt);
                    fn_bytes.push(*vt);
                }
                fn_bytes.extend_from_slice(body);
                push_leb_u32(&mut s, fn_bytes.len() as u32);
                s.extend_from_slice(&fn_bytes);
            }
            push_section(&mut out, 10, &s);
        }
        if !self.data.is_empty() {
            let mut s = Vec::new();
            push_leb_u32(&mut s, self.data.len() as u32);
            for (off, bytes) in &self.data {
                s.push(0x00);
                s.push(0x41);
                push_leb_i32(&mut s, *off as i32);
                s.push(0x0b);
                push_leb_u32(&mut s, bytes.len() as u32);
                s.extend_from_slice(bytes);
            }
            push_section(&mut out, 11, &s);
        }
        out
    }
}

struct CompBuilder {
    bytes: Vec<u8>,
    core_mods: u32,
    core_insts: u32,
    core_funcs: u32,
    core_mems: u32,
    types: u32,
    funcs: u32,
    insts: u32,
    comps: u32,
}

impl CompBuilder {
    fn new() -> Self {
        Self {
            bytes: COMPONENT_HEADER.to_vec(),
            core_mods: 0,
            core_insts: 0,
            core_funcs: 0,
            core_mems: 0,
            types: 0,
            funcs: 0,
            insts: 0,
            comps: 0,
        }
    }

    fn core_module(&mut self, wasm: &[u8]) -> u32 {
        push_section(&mut self.bytes, 1, wasm);
        let idx = self.core_mods;
        self.core_mods += 1;
        idx
    }

    fn nested_component(&mut self, comp_bytes: &[u8]) -> u32 {
        push_section(&mut self.bytes, 4, comp_bytes);
        let idx = self.comps;
        self.comps += 1;
        idx
    }

    fn instantiate_core(&mut self, mod_idx: u32, args: &[(&str, u32)]) -> u32 {
        let mut s = Vec::new();
        push_leb_u32(&mut s, 1);
        s.push(0x00);
        push_leb_u32(&mut s, mod_idx);
        push_leb_u32(&mut s, args.len() as u32);
        for (name, inst_idx) in args {
            push_str(&mut s, name);
            s.push(0x12);
            push_leb_u32(&mut s, *inst_idx);
        }
        push_section(&mut self.bytes, 2, &s);
        let idx = self.core_insts;
        self.core_insts += 1;
        idx
    }

    fn core_instance_from_exports(&mut self, items: &[(&str, u8, u32)]) -> u32 {
        let mut s = Vec::new();
        push_leb_u32(&mut s, 1);
        s.push(0x01);
        push_leb_u32(&mut s, items.len() as u32);
        for (name, core_sort, idx) in items {
            push_str(&mut s, name);
            s.push(*core_sort);
            push_leb_u32(&mut s, *idx);
        }
        push_section(&mut self.bytes, 2, &s);
        let idx = self.core_insts;
        self.core_insts += 1;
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
        let idx = self.insts;
        self.insts += 1;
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
        let idx = self.insts;
        self.insts += 1;
        idx
    }

    fn alias_core_func(&mut self, core_inst: u32, name: &str) -> u32 {
        let mut s = Vec::new();
        push_leb_u32(&mut s, 1);
        s.extend_from_slice(&[0x00, 0x00, 0x01]);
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
        s.extend_from_slice(&[0x00, 0x02, 0x01]);
        push_leb_u32(&mut s, core_inst);
        push_str(&mut s, name);
        push_section(&mut self.bytes, 6, &s);
        let idx = self.core_mems;
        self.core_mems += 1;
        idx
    }

    fn alias_instance_func(&mut self, inst: u32, name: &str) -> u32 {
        let mut s = Vec::new();
        push_leb_u32(&mut s, 1);
        s.extend_from_slice(&[0x01, 0x00]);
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
        s.extend_from_slice(&[0x03, 0x00]);
        push_leb_u32(&mut s, inst);
        push_str(&mut s, name);
        push_section(&mut self.bytes, 6, &s);
        let idx = self.types;
        self.types += 1;
        idx
    }

    fn raw_type(&mut self, body: &[u8]) -> u32 {
        let mut s = Vec::new();
        push_leb_u32(&mut s, 1);
        s.extend_from_slice(body);
        push_section(&mut self.bytes, 7, &s);
        let idx = self.types;
        self.types += 1;
        idx
    }

    fn func_type(&mut self, params: &[(&str, ValTypeEnc)], result: Option<ValTypeEnc>) -> u32 {
        let mut b = vec![0x40];
        push_leb_u32(&mut b, params.len() as u32);
        for (name, vt) in params {
            push_str(&mut b, name);
            vt.encode(&mut b);
        }
        match result {
            Some(rt) => {
                b.push(0x00);
                rt.encode(&mut b);
            }
            None => {
                b.push(0x01);
                b.push(0x00);
            }
        }
        self.raw_type(&b)
    }

    fn list_type(&mut self, elem: ValTypeEnc) -> u32 {
        let mut b = vec![0x70];
        elem.encode(&mut b);
        self.raw_type(&b)
    }

    fn tuple_type(&mut self, elems: &[ValTypeEnc]) -> u32 {
        let mut b = vec![0x6f];
        push_leb_u32(&mut b, elems.len() as u32);
        for e in elems {
            e.encode(&mut b);
        }
        self.raw_type(&b)
    }

    fn option_type(&mut self, inner: ValTypeEnc) -> u32 {
        let mut b = vec![0x6b];
        inner.encode(&mut b);
        self.raw_type(&b)
    }

    fn result_type(&mut self, ok: Option<ValTypeEnc>, err: Option<ValTypeEnc>) -> u32 {
        let mut b = vec![0x6a];
        match ok {
            Some(t) => {
                b.push(0x01);
                t.encode(&mut b);
            }
            None => b.push(0x00),
        }
        match err {
            Some(t) => {
                b.push(0x01);
                t.encode(&mut b);
            }
            None => b.push(0x00),
        }
        self.raw_type(&b)
    }

    fn own_type(&mut self, res_type_idx: u32) -> u32 {
        let mut b = vec![0x69];
        push_leb_u32(&mut b, res_type_idx);
        self.raw_type(&b)
    }

    fn empty_instance_type(&mut self) -> u32 {
        self.raw_type(&[0x42, 0x00])
    }

    fn instance_type_with_resources(&mut self, names: &[&str]) -> u32 {
        let mut b = vec![0x42];
        push_leb_u32(&mut b, names.len() as u32);
        for name in names {
            b.extend_from_slice(&[0x04, 0x00]);
            push_str(&mut b, name);
            b.extend_from_slice(&[0x03, 0x01]);
        }
        self.raw_type(&b)
    }

    fn canon_lift(&mut self, core_func: u32, opts: &[CanonOptEnc], type_idx: u32) -> u32 {
        let mut s = Vec::new();
        push_leb_u32(&mut s, 1);
        s.extend_from_slice(&[0x00, 0x00]);
        push_leb_u32(&mut s, core_func);
        push_leb_u32(&mut s, opts.len() as u32);
        for o in opts {
            o.encode(&mut s);
        }
        push_leb_u32(&mut s, type_idx);
        push_section(&mut self.bytes, 8, &s);
        let idx = self.funcs;
        self.funcs += 1;
        idx
    }

    fn canon_lower(&mut self, func_idx: u32, opts: &[CanonOptEnc]) -> u32 {
        let mut s = Vec::new();
        push_leb_u32(&mut s, 1);
        s.extend_from_slice(&[0x01, 0x00]);
        push_leb_u32(&mut s, func_idx);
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

    fn lift_core(&mut self, core_inst: u32, name: &str, opts: &[CanonOptEnc], ty: u32) -> u32 {
        let f = self.alias_core_func(core_inst, name);
        self.canon_lift(f, opts, ty)
    }

    fn canon_resource_drop(&mut self, res_ty: u32) -> u32 {
        let mut s = Vec::new();
        push_leb_u32(&mut s, 1);
        s.push(0x03);
        push_leb_u32(&mut s, res_ty);
        push_section(&mut self.bytes, 8, &s);
        let idx = self.core_funcs;
        self.core_funcs += 1;
        idx
    }

    fn import_func(&mut self, name: &str, type_idx: u32) -> u32 {
        let mut s = Vec::new();
        push_leb_u32(&mut s, 1);
        s.push(0x00);
        push_str(&mut s, name);
        s.push(0x01);
        push_leb_u32(&mut s, type_idx);
        push_section(&mut self.bytes, 10, &s);
        let idx = self.funcs;
        self.funcs += 1;
        idx
    }

    fn import_interface(&mut self, name: &str, inst_ty: u32) -> u32 {
        let mut s = Vec::new();
        push_leb_u32(&mut s, 1);
        s.push(0x01);
        push_str(&mut s, name);
        s.push(0x05);
        push_leb_u32(&mut s, inst_ty);
        push_section(&mut self.bytes, 10, &s);
        let idx = self.insts;
        self.insts += 1;
        idx
    }

    fn export_func(&mut self, name: &str, func_idx: u32) -> u32 {
        let mut s = Vec::new();
        push_leb_u32(&mut s, 1);
        s.push(0x00);
        push_str(&mut s, name);
        s.push(0x01);
        push_leb_u32(&mut s, func_idx);
        s.push(0x00);
        push_section(&mut self.bytes, 11, &s);
        let idx = self.funcs;
        self.funcs += 1;
        idx
    }

    fn export_interface(&mut self, name: &str, inst_idx: u32) -> u32 {
        let mut s = Vec::new();
        push_leb_u32(&mut s, 1);
        s.push(0x01);
        push_str(&mut s, name);
        s.push(0x05);
        push_leb_u32(&mut s, inst_idx);
        s.push(0x00);
        push_section(&mut self.bytes, 11, &s);
        let idx = self.insts;
        self.insts += 1;
        idx
    }

    fn finish(self) -> Vec<u8> {
        self.bytes
    }
}

fn push_i32_const(body: &mut Vec<u8>, v: i32) {
    body.push(0x41);
    push_leb_i32(body, v);
}

fn push_i64_const(body: &mut Vec<u8>, v: i64) {
    body.push(0x42);
    push_leb_i64(body, v);
}

fn push_call(body: &mut Vec<u8>, idx: u32) {
    body.push(0x10);
    push_leb_u32(body, idx);
}

fn push_local_get(body: &mut Vec<u8>, idx: u32) {
    body.push(0x20);
    push_leb_u32(body, idx);
}

fn push_local_set(body: &mut Vec<u8>, idx: u32) {
    body.push(0x21);
    push_leb_u32(body, idx);
}

fn push_local_tee(body: &mut Vec<u8>, idx: u32) {
    body.push(0x22);
    push_leb_u32(body, idx);
}

fn push_i32_store(body: &mut Vec<u8>, offset: u32) {
    body.push(0x36);
    push_leb_u32(body, 2);
    push_leb_u32(body, offset);
}

fn push_i32_store8(body: &mut Vec<u8>, offset: u32) {
    body.push(0x3a);
    push_leb_u32(body, 0);
    push_leb_u32(body, offset);
}

fn push_i64_store(body: &mut Vec<u8>, offset: u32) {
    body.push(0x37);
    push_leb_u32(body, 3);
    push_leb_u32(body, offset);
}

fn push_i32_load(body: &mut Vec<u8>, offset: u32) {
    body.push(0x28);
    push_leb_u32(body, 2);
    push_leb_u32(body, offset);
}

fn push_i32_load8_u(body: &mut Vec<u8>, offset: u32) {
    body.push(0x2d);
    push_leb_u32(body, 0);
    push_leb_u32(body, offset);
}

fn push_i32_load16_u(body: &mut Vec<u8>, offset: u32) {
    body.push(0x2f);
    push_leb_u32(body, 1);
    push_leb_u32(body, offset);
}

// =============================================================================
// 1. TypedComponentFunc<P, R> & Direct Core-to-Core Flat Adapter Fast Path
// =============================================================================

#[test]
fn typed_component_func_scalars_strings_bytes_option_result_tuples_and_mismatches() {
    let engine = Engine::new(&Config::new()).unwrap();

    // Build a core module exporting functions covering all typed signatures + post-return counter.
    let mut m = CoreMod::new();
    m.memory(2);
    m.export_memory("memory");
    m.add_bump_realloc(4096);
    let post_return_hits = m.global_i32_mut(0);

    // 0: noop() -> ()
    let ty_unit = m.ty(&[], &[]);
    let f_noop = m.func(ty_unit, &[], vec![0x0b]);
    m.export_func("noop", f_noop);

    // 1: mix8(bool, u8, i8, u16, i16, u32, i64, f64) -> f64
    let ty_mix8 = m.ty(
        &[
            CORE_I32, CORE_I32, CORE_I32, CORE_I32, CORE_I32, CORE_I32, CORE_I64, CORE_F64,
        ],
        &[CORE_F64],
    );
    // Compute: (p0 + p1 + p2 + p3 + p4 + p5) as f64 + (p6 as f64) + p7
    let f_mix8 = m.func(
        ty_mix8,
        &[],
        vec![
            0x20, 0, 0x20, 1, 0x6a, 0x20, 2, 0x6a, 0x20, 3, 0x6a, 0x20, 4, 0x6a, 0x20, 5, 0x6a,
            0xb7, // f64.convert_i32_s
            0x20, 6, 0xb9, // f64.convert_i64_s
            0xa0, // f64.add
            0x20, 7, 0xa0, // f64.add
            0x0b,
        ],
    );
    m.export_func("mix8", f_mix8);

    // 2: echo_char(char) -> char (returns raw i32; also lets us test invalid scalar)
    let ty_i32_i32 = m.ty(&[CORE_I32], &[CORE_I32]);
    let f_char = m.func(ty_i32_i32, &[], vec![0x20, 0, 0x0b]);
    m.export_func("echo_char", f_char);

    // 3: bad_char() -> char returning invalid surrogate 0xD800
    let ty_void_i32 = m.ty(&[], &[CORE_I32]);
    let mut bad_char_body = Vec::new();
    push_i32_const(&mut bad_char_body, 0xD800);
    bad_char_body.push(0x0b);
    let f_bad_char = m.func(ty_void_i32, &[], bad_char_body);
    m.export_func("bad_char", f_bad_char);

    // 4: echo_str(ptr, len) -> retptr (writes (ptr, len) to retptr=1024) + post_return increments global
    let ty_i32_i32_ret = m.ty(&[CORE_I32, CORE_I32], &[CORE_I32]);
    let mut echo_str_body = Vec::new();
    push_i32_const(&mut echo_str_body, 1024);
    push_local_get(&mut echo_str_body, 0);
    push_i32_store(&mut echo_str_body, 0);
    push_i32_const(&mut echo_str_body, 1024);
    push_local_get(&mut echo_str_body, 1);
    push_i32_store(&mut echo_str_body, 4);
    push_i32_const(&mut echo_str_body, 1024);
    echo_str_body.push(0x0b);
    let f_echo_str = m.func(ty_i32_i32_ret, &[], echo_str_body);
    m.export_func("echo_str", f_echo_str);

    let ty_pr = m.ty(&[CORE_I32], &[]);
    let mut pr_body = vec![0x23];
    push_leb_u32(&mut pr_body, post_return_hits);
    pr_body.extend_from_slice(&[0x41, 1, 0x6a, 0x24]);
    push_leb_u32(&mut pr_body, post_return_hits);
    pr_body.push(0x0b);
    let f_pr = m.func(ty_pr, &[], pr_body);
    m.export_func("pr_str", f_pr);

    let mut pr_count_body = vec![0x23];
    push_leb_u32(&mut pr_count_body, post_return_hits);
    pr_count_body.push(0x0b);
    let f_pr_count = m.func(ty_void_i32, &[], pr_count_body);
    m.export_func("pr_count", f_pr_count);

    // 5: xor_bytes(ptr, len) -> retptr (XORs every byte in place with 0x5A, writes (ptr, len) at 1056)
    let mut xor_body = Vec::new();
    // local 2 = i
    xor_body.extend_from_slice(&[
        0x02, 0x40, // block
        0x03, 0x40, // loop
        0x20, 2, 0x20, 1, 0x4f, // i >= len (u)
        0x0d, 1, // br_if 1
        0x20, 0, 0x20, 2, 0x6a, // ptr + i
        0x20, 0, 0x20, 2, 0x6a, 0x2d, 0, 0, // load8_u
        0x41, 0xda,
        0x00, // 0x5a (signed leb: 90 = 0x5a -> wait: 0x5a < 64? 90 = 0x5a has bit 6 set -> 0xda 0x00!)
        0x73, // xor
        0x3a, 0, 0, // store8
        0x20, 2, 0x41, 1, 0x6a, 0x21, 2, // i += 1
        0x0c, 0, // br 0
        0x0b, 0x0b,
    ]);
    push_i32_const(&mut xor_body, 1056);
    push_local_get(&mut xor_body, 0);
    push_i32_store(&mut xor_body, 0);
    push_i32_const(&mut xor_body, 1056);
    push_local_get(&mut xor_body, 1);
    push_i32_store(&mut xor_body, 4);
    push_i32_const(&mut xor_body, 1056);
    xor_body.push(0x0b);
    let f_xor_bytes = m.func(ty_i32_i32_ret, &[(1, CORE_I32)], xor_body);
    m.export_func("xor_bytes", f_xor_bytes);

    // 6: inc_opt(disc: i32, val: i32) -> retptr=1088 (option<u32> -> option<u32>, increments Some by 10)
    let mut opt_body = Vec::new();
    push_i32_const(&mut opt_body, 1088);
    push_local_get(&mut opt_body, 0);
    push_i32_store8(&mut opt_body, 0);
    push_i32_const(&mut opt_body, 1088);
    push_local_get(&mut opt_body, 1);
    push_i32_const(&mut opt_body, 10);
    opt_body.push(0x6a);
    push_i32_store(&mut opt_body, 4);
    push_i32_const(&mut opt_body, 1088);
    opt_body.push(0x0b);
    let f_inc_opt = m.func(ty_i32_i32_ret, &[], opt_body);
    m.export_func("inc_opt", f_inc_opt);

    // 7: div_res(a: u32, b: u32) -> retptr=1120 (result<u32, string>: Ok(a/b) or Err("div0"))
    m.data(200, b"div0");
    let mut res_body = Vec::new();
    push_local_get(&mut res_body, 1);
    res_body.extend_from_slice(&[0x45, 0x04, 0x40]); // if b == 0
    // Err("div0") at 1120: disc=1 @ +0, ptr=200 @ +4, len=4 @ +8
    push_i32_const(&mut res_body, 1120);
    push_i32_const(&mut res_body, 1);
    push_i32_store8(&mut res_body, 0);
    push_i32_const(&mut res_body, 1120);
    push_i32_const(&mut res_body, 200);
    push_i32_store(&mut res_body, 4);
    push_i32_const(&mut res_body, 1120);
    push_i32_const(&mut res_body, 4);
    push_i32_store(&mut res_body, 8);
    res_body.push(0x05); // else
    // Ok(a / b) at 1120: disc=0 @ +0, val=a/b @ +4
    push_i32_const(&mut res_body, 1120);
    push_i32_const(&mut res_body, 0);
    push_i32_store8(&mut res_body, 0);
    push_i32_const(&mut res_body, 1120);
    push_local_get(&mut res_body, 0);
    push_local_get(&mut res_body, 1);
    res_body.push(0x6e); // i32.div_u
    push_i32_store(&mut res_body, 4);
    res_body.push(0x0b); // end if
    push_i32_const(&mut res_body, 1120);
    res_body.push(0x0b);
    let f_div_res = m.func(ty_i32_i32_ret, &[], res_body);
    m.export_func("div_res", f_div_res);

    // 8: make_tuple(a: u32, b: i64, s_ptr: i32, s_len: i32) -> retptr=1152 (tuple<u32, s64, string>)
    // Layout of tuple<u32, s64, string>: u32@0 (align 4), s64@8 (align 8), string@(16, 20) (align 4), total=24
    let ty_tup = m.ty(&[CORE_I32, CORE_I64, CORE_I32, CORE_I32], &[CORE_I32]);
    let mut tup_body = Vec::new();
    push_i32_const(&mut tup_body, 1152);
    push_local_get(&mut tup_body, 0);
    push_i32_store(&mut tup_body, 0);
    push_i32_const(&mut tup_body, 1152);
    push_local_get(&mut tup_body, 1);
    push_i64_store(&mut tup_body, 8);
    push_i32_const(&mut tup_body, 1152);
    push_local_get(&mut tup_body, 2);
    push_i32_store(&mut tup_body, 16);
    push_i32_const(&mut tup_body, 1152);
    push_local_get(&mut tup_body, 3);
    push_i32_store(&mut tup_body, 20);
    push_i32_const(&mut tup_body, 1152);
    tup_body.push(0x0b);
    let f_make_tup = m.func(ty_tup, &[], tup_body);
    m.export_func("make_tuple", f_make_tup);

    // 9: unit_result(flag: i32) -> i32 (result<_, _>: 0=Ok(()), 1=Err(()))
    let f_unit_res = m.func(ty_i32_i32, &[], vec![0x20, 0, 0x0b]);
    m.export_func("unit_result", f_unit_res);

    // Build Component wrapping core module.
    let mut cb = CompBuilder::new();
    let cm = cb.core_module(&m.finish());
    let ci = cb.instantiate_core(cm, &[]);
    let mem = cb.alias_core_memory(ci, "memory");
    let realloc = cb.alias_core_func(ci, "cabi_realloc");

    let c_noop = cb.alias_core_func(ci, "noop");
    let c_mix8 = cb.alias_core_func(ci, "mix8");
    let c_char = cb.alias_core_func(ci, "echo_char");
    let c_bad_char = cb.alias_core_func(ci, "bad_char");
    let c_echo_str = cb.alias_core_func(ci, "echo_str");
    let c_pr = cb.alias_core_func(ci, "pr_str");
    let c_pr_count = cb.alias_core_func(ci, "pr_count");
    let c_xor = cb.alias_core_func(ci, "xor_bytes");
    let c_opt = cb.alias_core_func(ci, "inc_opt");
    let c_res = cb.alias_core_func(ci, "div_res");
    let c_tup = cb.alias_core_func(ci, "make_tuple");
    let c_unit_res = cb.alias_core_func(ci, "unit_result");

    let t_noop = cb.func_type(&[], None);
    let t_mix8 = cb.func_type(
        &[
            ("b", ValTypeEnc::Prim(COMP_BOOL)),
            ("u8", ValTypeEnc::Prim(COMP_U8)),
            ("s8", ValTypeEnc::Prim(COMP_S8)),
            ("u16", ValTypeEnc::Prim(COMP_U16)),
            ("s16", ValTypeEnc::Prim(COMP_S16)),
            ("u32", ValTypeEnc::Prim(COMP_U32)),
            ("s64", ValTypeEnc::Prim(COMP_S64)),
            ("f64", ValTypeEnc::Prim(COMP_F64)),
        ],
        Some(ValTypeEnc::Prim(COMP_F64)),
    );
    let t_char = cb.func_type(
        &[("c", ValTypeEnc::Prim(COMP_CHAR))],
        Some(ValTypeEnc::Prim(COMP_CHAR)),
    );
    let t_bad_char = cb.func_type(&[], Some(ValTypeEnc::Prim(COMP_CHAR)));
    let t_str = cb.func_type(
        &[("s", ValTypeEnc::Prim(COMP_STRING))],
        Some(ValTypeEnc::Prim(COMP_STRING)),
    );
    let t_pr_count = cb.func_type(&[], Some(ValTypeEnc::Prim(COMP_U32)));
    let list_u8 = cb.list_type(ValTypeEnc::Prim(COMP_U8));
    let t_bytes = cb.func_type(
        &[("b", ValTypeEnc::Idx(list_u8))],
        Some(ValTypeEnc::Idx(list_u8)),
    );
    let opt_u32 = cb.option_type(ValTypeEnc::Prim(COMP_U32));
    let t_opt = cb.func_type(
        &[("x", ValTypeEnc::Idx(opt_u32))],
        Some(ValTypeEnc::Idx(opt_u32)),
    );
    let res_u32_str = cb.result_type(
        Some(ValTypeEnc::Prim(COMP_U32)),
        Some(ValTypeEnc::Prim(COMP_STRING)),
    );
    let t_div_res = cb.func_type(
        &[
            ("a", ValTypeEnc::Prim(COMP_U32)),
            ("b", ValTypeEnc::Prim(COMP_U32)),
        ],
        Some(ValTypeEnc::Idx(res_u32_str)),
    );
    let tup_ty = cb.tuple_type(&[
        ValTypeEnc::Prim(COMP_U32),
        ValTypeEnc::Prim(COMP_S64),
        ValTypeEnc::Prim(COMP_STRING),
    ]);
    let t_tup = cb.func_type(
        &[
            ("a", ValTypeEnc::Prim(COMP_U32)),
            ("b", ValTypeEnc::Prim(COMP_S64)),
            ("s", ValTypeEnc::Prim(COMP_STRING)),
        ],
        Some(ValTypeEnc::Idx(tup_ty)),
    );
    let unit_res_ty = cb.result_type(None, None);
    let t_unit_res = cb.func_type(
        &[("r", ValTypeEnc::Idx(unit_res_ty))],
        Some(ValTypeEnc::Idx(unit_res_ty)),
    );

    let f0 = cb.canon_lift(c_noop, &[], t_noop);
    let f1 = cb.canon_lift(c_mix8, &[], t_mix8);
    let f2 = cb.canon_lift(c_char, &[], t_char);
    let f3 = cb.canon_lift(c_bad_char, &[], t_bad_char);
    let f4 = cb.canon_lift(
        c_echo_str,
        &[
            CanonOptEnc::Utf8,
            CanonOptEnc::Memory(mem),
            CanonOptEnc::Realloc(realloc),
            CanonOptEnc::PostReturn(c_pr),
        ],
        t_str,
    );
    let f5 = cb.canon_lift(c_pr_count, &[], t_pr_count);
    let f6 = cb.canon_lift(
        c_xor,
        &[CanonOptEnc::Memory(mem), CanonOptEnc::Realloc(realloc)],
        t_bytes,
    );
    let f7 = cb.canon_lift(c_opt, &[CanonOptEnc::Memory(mem)], t_opt);
    let f8 = cb.canon_lift(
        c_res,
        &[CanonOptEnc::Utf8, CanonOptEnc::Memory(mem)],
        t_div_res,
    );
    let f9 = cb.canon_lift(
        c_tup,
        &[
            CanonOptEnc::Utf8,
            CanonOptEnc::Memory(mem),
            CanonOptEnc::Realloc(realloc),
        ],
        t_tup,
    );
    let f10 = cb.canon_lift(c_unit_res, &[], t_unit_res);

    cb.export_func("noop", f0);
    cb.export_func("mix8", f1);
    cb.export_func("echo-char", f2);
    cb.export_func("bad-char", f3);
    cb.export_func("echo-str", f4);
    cb.export_func("pr-count", f5);
    cb.export_func("xor-bytes", f6);
    cb.export_func("inc-opt", f7);
    cb.export_func("div-res", f8);
    cb.export_func("make-tuple", f9);
    cb.export_func("unit-result", f10);

    let iface_inst = cb.instance_from_exports(&[("mix8", 0x01, f1)]);
    cb.export_interface("demo:typed/ops@0.1.0", iface_inst);

    let comp = NativeComponent::from_binary(&engine, &cb.finish()).unwrap();
    let linker = NativeComponentLinker::new(&engine);
    let mut store = Store::new(&engine, ());
    let inst = linker.instantiate(&mut store, &comp).unwrap();

    // Unit () -> ()
    let noop: TypedComponentFunc<(), ()> = inst.get_typed_func(&store, "noop").unwrap();
    assert!(noop.uses_direct_typed_func());
    noop.call(&mut store, ()).unwrap();

    // 8-element mixed scalar tuple -> f64 (direct TypedFunc, 0 heap allocs!)
    type Mix8Params = (bool, u8, i8, u16, i16, u32, i64, f64);
    let mix8: TypedComponentFunc<Mix8Params, f64> = inst.get_typed_func(&store, "mix8").unwrap();
    assert!(mix8.uses_direct_typed_func());
    let sum = mix8
        .call(
            &mut store,
            (true, 10u8, -3i8, 300u16, -100i16, 42u32, 1000i64, 0.5f64),
        )
        .unwrap();
    assert!((sum - (1.0 + 10.0 - 3.0 + 300.0 - 100.0 + 42.0 + 1000.0 + 0.5)).abs() < 1e-9);

    // Interface typed func resolution
    let iface_mix8: TypedComponentFunc<Mix8Params, f64> = inst
        .get_interface_typed_func(&store, "demo:typed/ops@0.1.0", "mix8")
        .unwrap();
    assert_eq!(
        iface_mix8
            .call(&mut store, (false, 1, 2, 3, 4, 5, 6, 7.0))
            .unwrap(),
        28.0
    );

    // char validation
    let echo_char: TypedComponentFunc<char, char> =
        inst.get_typed_func(&store, "echo-char").unwrap();
    assert_eq!(echo_char.call(&mut store, '🦀').unwrap(), '🦀');
    let bad_char: TypedComponentFunc<(), char> = inst.get_typed_func(&store, "bad-char").unwrap();
    let err = bad_char.call(&mut store, ()).unwrap_err();
    assert_eq!(
        component_error_kind(&err),
        Some(ComponentErrorKind::CanonicalAbi)
    );

    // Borrowed `&str` direct linear-memory lowering/lifting + post-return firing!
    let s1 = String::from("hello zero-copy component");
    let s2 = String::from("second borrowed string 🚀");
    let echo_str: TypedComponentFunc<&str, String> =
        inst.get_typed_func(&store, "echo-str").unwrap();
    assert!(echo_str.uses_direct_typed_func());
    assert_eq!(echo_str.call(&mut store, s1.as_str()).unwrap(), s1);
    assert_eq!(echo_str.call(&mut store, s2.as_str()).unwrap(), s2);
    let pr_count: TypedComponentFunc<(), u32> = inst.get_typed_func(&store, "pr-count").unwrap();
    assert_eq!(pr_count.call(&mut store, ()).unwrap(), 2);

    // Owned `String` parameter also works
    let echo_owned: TypedComponentFunc<String, String> =
        inst.get_typed_func(&store, "echo-str").unwrap();
    assert_eq!(
        echo_owned.call(&mut store, "owned".to_owned()).unwrap(),
        "owned"
    );

    // Borrowed `&[u8]` -> `Vec<u8>` direct linear-memory lowering/lifting
    let xor_bytes: TypedComponentFunc<&[u8], Vec<u8>> =
        inst.get_typed_func(&store, "xor-bytes").unwrap();
    assert!(xor_bytes.uses_direct_typed_func());
    let input = b"wtime-v0.4.0";
    let expected: Vec<u8> = input.iter().map(|b| b ^ 0x5A).collect();
    assert_eq!(xor_bytes.call(&mut store, &input[..]).unwrap(), expected);

    // Option<u32> -> Option<u32>
    let inc_opt: TypedComponentFunc<Option<u32>, Option<u32>> =
        inst.get_typed_func(&store, "inc-opt").unwrap();
    assert!(inc_opt.uses_direct_typed_func());
    assert_eq!(inc_opt.call(&mut store, Some(32)).unwrap(), Some(42));
    assert_eq!(inc_opt.call(&mut store, None).unwrap(), None);

    // Result<u32, String>
    let div_res: TypedComponentFunc<(u32, u32), Result<u32, String>> =
        inst.get_typed_func(&store, "div-res").unwrap();
    assert!(div_res.uses_direct_typed_func());
    assert_eq!(div_res.call(&mut store, (84, 2)).unwrap(), Ok(42));
    assert_eq!(
        div_res.call(&mut store, (10, 0)).unwrap(),
        Err("div0".to_owned())
    );

    // Tuple return `(u32, i64, String)`
    let make_tup: TypedComponentFunc<(u32, i64, &str), (u32, i64, String)> =
        inst.get_typed_func(&store, "make-tuple").unwrap();
    assert_eq!(
        make_tup.call(&mut store, (7, -99, "tuple-ok")).unwrap(),
        (7, -99, "tuple-ok".to_owned())
    );

    // Result<(), ()> flat 1-word param & return
    let unit_res: TypedComponentFunc<Result<(), ()>, Result<(), ()>> =
        inst.get_typed_func(&store, "unit-result").unwrap();
    assert!(unit_res.uses_direct_typed_func());
    assert_eq!(unit_res.call(&mut store, Ok(())).unwrap(), Ok(()));
    assert_eq!(unit_res.call(&mut store, Err(())).unwrap(), Err(()));

    // Type mismatch rejections at `get_typed_func` lookup time
    assert!(inst.get_typed_func::<u32, ()>(&store, "noop").is_err());
    assert!(inst.get_typed_func::<(), u32>(&store, "noop").is_err());
    assert!(
        inst.get_typed_func::<(u32, i64), u32>(&store, "div-res")
            .is_err()
    );
    assert!(
        inst.get_typed_func::<u32, String>(&store, "echo-str")
            .is_err()
    );
    assert!(
        inst.get_typed_func::<&str, u32>(&store, "echo-str")
            .is_err()
    );
}

#[test]
fn composed_component_direct_core_to_core_flat_scalar_adapter_bypass() {
    let engine = Engine::new(&Config::new()).unwrap();

    // Inner Component B: exports `add32(u32, u32) -> u32` (DirectIdentical bypass)
    // and `norm(bool, u8, f32) -> u32` (UnboxedNormalized stack-only bypass).
    let mut mod_b = CoreMod::new();
    let ty_add = mod_b.ty(&[CORE_I32, CORE_I32], &[CORE_I32]);
    let f_add = mod_b.func(ty_add, &[], vec![0x20, 0, 0x20, 1, 0x6a, 0x0b]);
    mod_b.export_func("add32", f_add);

    // norm(flag_i32, byte_i32, f32_val) -> (flag << 16) | (byte << 8) | (f32_bits == 0x7fc00000)
    let ty_norm = mod_b.ty(&[CORE_I32, CORE_I32, CORE_F32], &[CORE_I32]);
    let mut norm_body = Vec::new();
    // (p0 << 16) | (p1 << 8) | (i32.reinterpret_f32(p2) == 0x7fc00000)
    push_local_get(&mut norm_body, 0);
    push_i32_const(&mut norm_body, 16);
    norm_body.push(0x74); // shl
    push_local_get(&mut norm_body, 1);
    push_i32_const(&mut norm_body, 8);
    norm_body.push(0x74); // shl
    norm_body.push(0x72); // or
    push_local_get(&mut norm_body, 2);
    norm_body.push(0xbc); // i32.reinterpret_f32
    push_i32_const(&mut norm_body, 0x7fc0_0000u32 as i32);
    norm_body.push(0x46); // i32.eq
    norm_body.push(0x72); // or
    norm_body.push(0x0b);
    let f_norm = mod_b.func(ty_norm, &[], norm_body);
    mod_b.export_func("norm", f_norm);

    let mut comp_b = CompBuilder::new();
    let cm_b = comp_b.core_module(&mod_b.finish());
    let ci_b = comp_b.instantiate_core(cm_b, &[]);
    let cf_add = comp_b.alias_core_func(ci_b, "add32");
    let cf_norm = comp_b.alias_core_func(ci_b, "norm");
    let t_add = comp_b.func_type(
        &[
            ("a", ValTypeEnc::Prim(COMP_U32)),
            ("b", ValTypeEnc::Prim(COMP_U32)),
        ],
        Some(ValTypeEnc::Prim(COMP_U32)),
    );
    let t_norm = comp_b.func_type(
        &[
            ("flag", ValTypeEnc::Prim(COMP_BOOL)),
            ("byte", ValTypeEnc::Prim(COMP_U8)),
            ("flt", ValTypeEnc::Prim(COMP_F32)),
        ],
        Some(ValTypeEnc::Prim(COMP_U32)),
    );
    let lf_add = comp_b.canon_lift(cf_add, &[], t_add);
    let lf_norm = comp_b.canon_lift(cf_norm, &[], t_norm);
    comp_b.export_func("add32", lf_add);
    comp_b.export_func("norm", lf_norm);
    let comp_b_bytes = comp_b.finish();

    // Inner Component A: imports `add32` and `norm`, lowers both via `canon lower`, and calls them
    // in a tight loop + passes intentionally non-canonical `bool=42`, `u8=0x1ab`, non-canonical NaN.
    let mut mod_a = CoreMod::new();
    let ty_imp_add = mod_a.ty(&[CORE_I32, CORE_I32], &[CORE_I32]);
    let ty_imp_norm = mod_a.ty(&[CORE_I32, CORE_I32, CORE_F32], &[CORE_I32]);
    let imp_add = mod_a.import_func("b", "add32", ty_imp_add);
    let imp_norm = mod_a.import_func("b", "norm", ty_imp_norm);

    // run_add(n: u32) -> u32: loops n times adding 3 via B::add32
    let ty_run = mod_a.ty(&[CORE_I32], &[CORE_I32]);
    let mut run_body = Vec::new();
    // local 1 = acc, local 2 = i
    run_body.extend_from_slice(&[
        0x02, 0x40, // block
        0x03, 0x40, // loop
        0x20, 2, 0x20, 0, 0x4f, // i >= n
        0x0d, 1, // br_if 1
        0x20, 1, 0x41, 3,
    ]);
    push_call(&mut run_body, imp_add);
    run_body.extend_from_slice(&[
        0x21, 1, // acc = add32(acc, 3)
        0x20, 2, 0x41, 1, 0x6a, 0x21, 2, // i += 1
        0x0c, 0, // br 0
        0x0b, 0x0b, 0x20, 1, 0x0b,
    ]);
    let f_run_add = mod_a.func(ty_run, &[(2, CORE_I32)], run_body);
    mod_a.export_func("run_add", f_run_add);

    // check_norm() -> u32: calls norm(42, 0x1ab, signaling_nan 0x7fa12345)
    let ty_void_i32 = mod_a.ty(&[], &[CORE_I32]);
    let mut cn_body = Vec::new();
    push_i32_const(&mut cn_body, 42);
    push_i32_const(&mut cn_body, 0x1ab);
    push_i32_const(&mut cn_body, 0x7fa1_2345u32 as i32);
    cn_body.push(0xbe); // f32.reinterpret_i32
    push_call(&mut cn_body, imp_norm);
    cn_body.push(0x0b);
    let f_check_norm = mod_a.func(ty_void_i32, &[], cn_body);
    mod_a.export_func("check_norm", f_check_norm);

    let mut comp_a = CompBuilder::new();
    let t_a_add = comp_a.func_type(
        &[
            ("a", ValTypeEnc::Prim(COMP_U32)),
            ("b", ValTypeEnc::Prim(COMP_U32)),
        ],
        Some(ValTypeEnc::Prim(COMP_U32)),
    );
    let t_a_norm = comp_a.func_type(
        &[
            ("flag", ValTypeEnc::Prim(COMP_BOOL)),
            ("byte", ValTypeEnc::Prim(COMP_U8)),
            ("flt", ValTypeEnc::Prim(COMP_F32)),
        ],
        Some(ValTypeEnc::Prim(COMP_U32)),
    );
    let fn_imp_add = comp_a.import_func("add32", t_a_add);
    let fn_imp_norm = comp_a.import_func("norm", t_a_norm);
    let low_add = comp_a.canon_lower(fn_imp_add, &[]);
    let low_norm = comp_a.canon_lower(fn_imp_norm, &[]);
    let b_bag =
        comp_a.core_instance_from_exports(&[("add32", 0x00, low_add), ("norm", 0x00, low_norm)]);
    let cm_a = comp_a.core_module(&mod_a.finish());
    let ci_a = comp_a.instantiate_core(cm_a, &[("b", b_bag)]);
    let cf_run_add = comp_a.alias_core_func(ci_a, "run_add");
    let cf_check_norm = comp_a.alias_core_func(ci_a, "check_norm");
    let t_run = comp_a.func_type(
        &[("n", ValTypeEnc::Prim(COMP_U32))],
        Some(ValTypeEnc::Prim(COMP_U32)),
    );
    let t_cn = comp_a.func_type(&[], Some(ValTypeEnc::Prim(COMP_U32)));
    let lf_run = comp_a.canon_lift(cf_run_add, &[], t_run);
    let lf_cn = comp_a.canon_lift(cf_check_norm, &[], t_cn);
    comp_a.export_func("run-add", lf_run);
    comp_a.export_func("check-norm", lf_cn);
    let comp_a_bytes = comp_a.finish();

    // Outer Composed Component wiring B's lifted exports directly into A's lowered imports.
    let mut outer = CompBuilder::new();
    let nc_b = outer.nested_component(&comp_b_bytes);
    let nc_a = outer.nested_component(&comp_a_bytes);
    let inst_b = outer.instantiate_component(nc_b, &[]);
    let b_add = outer.alias_instance_func(inst_b, "add32");
    let b_norm = outer.alias_instance_func(inst_b, "norm");
    let inst_a =
        outer.instantiate_component(nc_a, &[("add32", 0x01, b_add), ("norm", 0x01, b_norm)]);
    let a_run = outer.alias_instance_func(inst_a, "run-add");
    let a_cn = outer.alias_instance_func(inst_a, "check-norm");
    outer.export_func("run-add", a_run);
    outer.export_func("check-norm", a_cn);

    let comp = NativeComponent::from_binary(&engine, &outer.finish()).unwrap();
    let linker = NativeComponentLinker::new(&engine);
    let mut store = Store::new(&engine, ());
    let inst = linker.instantiate(&mut store, &comp).unwrap();

    let run_add: TypedComponentFunc<u32, u32> = inst.get_typed_func(&store, "run-add").unwrap();
    assert_eq!(run_add.call(&mut store, 10_000).unwrap(), 30_000);

    // Non-canonical inputs normalized: bool(42)->1, u8(0x1ab)->0xab, signaling NaN -> 0x7fc00000 (1)
    let check_norm: TypedComponentFunc<(), u32> =
        inst.get_typed_func(&store, "check-norm").unwrap();
    assert_eq!(
        check_norm.call(&mut store, ()).unwrap(),
        (1 << 16) | (0xab << 8) | 1
    );
}

// =============================================================================
// 2. WASI Preview 2 Sockets (TCP, UDP, DNS, Default-Deny Policy) + Random/Terminal
// =============================================================================

#[test]
fn wasi_p2_sockets_default_deny_policy_and_loopback_tcp_udp_dns() {
    let engine = Engine::new(&Config::new()).unwrap();

    // Build a real WASI P2 component exercising:
    // - TCP start-bind -> finish-bind -> local-address -> start-listen -> finish-listen ->
    //   client start-connect -> poll -> finish-connect -> accept -> stream write/read echo!
    // - UDP server & client start-bind -> finish-bind -> stream -> send/receive echo!
    // - ip-name-lookup resolve-addresses("localhost") -> poll -> resolve-next-address!
    // Exports `test-tcp() -> u32`, `test-udp() -> u32`, `test-dns() -> u32`.
    let mut m = CoreMod::new();
    m.import_memory("env", "memory", 4);
    m.data(100, b"hello-tcp");
    m.data(120, b"ping-udp");
    m.data(140, b"localhost");

    // Core imports lowered from WASI sockets + io/poll + io/streams
    let ty_void_i32 = m.ty(&[], &[CORE_I32]);
    let ty_i32_i32_void = m.ty(&[CORE_I32, CORE_I32], &[]);
    let ty_i32_void = m.ty(&[CORE_I32], &[]);
    let ty_i32_i32 = m.ty(&[CORE_I32], &[CORE_I32]);
    // ip-socket-address flat params: (disc=0, port, a0, a1, a2, a3, pad0, pad1, pad2, pad3, pad4)
    // Wait: ipv4-socket-address = { port: u16, addr: (u8,u8,u8,u8) } -> 5 i32s
    //       ipv6-socket-address = { port: u16, flow: u32, addr: (u16x8), scope: u32 } -> 11 i32s
    // So variant ip-socket-address flattens to 1 + 11 = 12 i32s!
    // start-bind(self, net, addr[12], retptr) = 15 i32s!
    let ty_start_addr = m.ty(&[CORE_I32; 15], &[]);
    let ty_poll = m.ty(&[CORE_I32, CORE_I32, CORE_I32], &[]);
    let ty_write = m.ty(&[CORE_I32, CORE_I32, CORE_I32, CORE_I32], &[]);
    let ty_read = m.ty(&[CORE_I32, CORE_I64, CORE_I32], &[]);
    let ty_udp_stream = m.ty(&[CORE_I32; 15], &[]); // self + opt_disc + addr[12] + retptr = 15 i32s
    let ty_udp_send = m.ty(&[CORE_I32, CORE_I32, CORE_I32, CORE_I32], &[]);
    let ty_udp_recv = m.ty(&[CORE_I32, CORE_I64, CORE_I32], &[]);
    let ty_dns = m.ty(&[CORE_I32, CORE_I32, CORE_I32, CORE_I32], &[]);

    let imp_inst_net = m.import_func("net", "instance-network", ty_void_i32);
    let imp_create_tcp = m.import_func("tcpc", "create-tcp-socket", ty_i32_i32_void);
    let imp_tcp_start_bind = m.import_func("tcp", "start-bind", ty_start_addr);
    let imp_tcp_finish_bind = m.import_func("tcp", "finish-bind", ty_i32_i32_void);
    let imp_tcp_local_addr = m.import_func("tcp", "local-address", ty_i32_i32_void);
    let imp_tcp_start_listen = m.import_func("tcp", "start-listen", ty_i32_i32_void);
    let imp_tcp_finish_listen = m.import_func("tcp", "finish-listen", ty_i32_i32_void);
    let imp_tcp_start_connect = m.import_func("tcp", "start-connect", ty_start_addr);
    let imp_tcp_finish_connect = m.import_func("tcp", "finish-connect", ty_i32_i32_void);
    let imp_tcp_accept = m.import_func("tcp", "accept", ty_i32_i32_void);
    let imp_tcp_sub = m.import_func("tcp", "subscribe", ty_i32_i32);
    let imp_poll = m.import_func("poll", "poll", ty_poll);
    let imp_poll_drop = m.import_func("poll", "drop-poll", ty_i32_void);
    let imp_bwrite = m.import_func("streams", "blocking-write", ty_write);
    let imp_bread = m.import_func("streams", "blocking-read", ty_read);
    let imp_create_udp = m.import_func("udpc", "create-udp-socket", ty_i32_i32_void);
    let imp_udp_start_bind = m.import_func("udp", "start-bind", ty_start_addr);
    let imp_udp_finish_bind = m.import_func("udp", "finish-bind", ty_i32_i32_void);
    let imp_udp_local_addr = m.import_func("udp", "local-address", ty_i32_i32_void);
    let imp_udp_stream = m.import_func("udp", "stream", ty_udp_stream);
    let imp_udp_check_send = m.import_func("udp", "check-send", ty_i32_i32_void);
    let imp_udp_send = m.import_func("udp", "send", ty_udp_send);
    let imp_udp_recv = m.import_func("udp", "receive", ty_udp_recv);
    let imp_udp_in_sub = m.import_func("udp", "in-sub", ty_i32_i32);
    let imp_dns_resolve = m.import_func("dns", "resolve-addresses", ty_dns);
    let imp_dns_next = m.import_func("dns", "resolve-next-address", ty_i32_i32_void);
    let imp_dns_sub = m.import_func("dns", "subscribe", ty_i32_i32);

    // Helper: emit 12 flat args for IPv4 127.0.0.1:<port_local_or_const>
    let push_ipv4_args = |body: &mut Vec<u8>, port_local: Option<u32>| {
        push_i32_const(body, 0); // variant disc = ipv4
        match port_local {
            Some(l) => push_local_get(body, l),
            None => push_i32_const(body, 0),
        }
        push_i32_const(body, 127);
        push_i32_const(body, 0);
        push_i32_const(body, 0);
        push_i32_const(body, 1);
        for _ in 0..6 {
            push_i32_const(body, 0); // remaining ipv6 flat padding
        }
    };

    // test_tcp() -> u32:
    // Returns 0 on full loopback echo success, or `100 + err_code` if start-bind fails (so we can
    // assert DenyAll returns 101 = 100 + access-denied(1)!).
    let mut tcp_body = Vec::new();
    // locals: 0=net, 1=srv, 2=port, 3=cli, 4=poll, 5=cli_in, 6=cli_out, 7=acc_sock, 8=srv_in, 9=srv_out
    push_call(&mut tcp_body, imp_inst_net);
    push_local_set(&mut tcp_body, 0);

    // create server tcp socket (ipv4=0), retptr=2048 -> { disc@0, handle@4 }
    push_i32_const(&mut tcp_body, 0);
    push_i32_const(&mut tcp_body, 2048);
    push_call(&mut tcp_body, imp_create_tcp);
    push_i32_const(&mut tcp_body, 2048);
    push_i32_load(&mut tcp_body, 4);
    push_local_set(&mut tcp_body, 1);

    // start-bind(srv, net, 127.0.0.1:0, retptr=2048) -> result<_, error-code> { disc@0, err@1 }
    push_local_get(&mut tcp_body, 1);
    push_local_get(&mut tcp_body, 0);
    push_ipv4_args(&mut tcp_body, None);
    push_i32_const(&mut tcp_body, 2048);
    push_call(&mut tcp_body, imp_tcp_start_bind);
    // If start-bind returned Err, return 100 + error-code
    push_i32_const(&mut tcp_body, 2048);
    push_i32_load8_u(&mut tcp_body, 0);
    tcp_body.extend_from_slice(&[0x04, 0x40]); // if err
    push_i32_const(&mut tcp_body, 100);
    push_i32_const(&mut tcp_body, 2048);
    push_i32_load8_u(&mut tcp_body, 1);
    tcp_body.push(0x6a);
    tcp_body.push(0x0f); // return
    tcp_body.push(0x0b);

    // finish-bind(srv, 2048)
    push_local_get(&mut tcp_body, 1);
    push_i32_const(&mut tcp_body, 2048);
    push_call(&mut tcp_body, imp_tcp_finish_bind);

    // local-address(srv, 2048) -> result<ip-socket-address, error-code>
    // Layout: disc@0 (1B), payload align=4 -> ip-socket-address @ 4:
    //   variant disc@4 (1B), ipv4-socket-address align=2 -> @6: port:u16 @ 6!
    // Wait: ip-socket-address payload has ipv6-socket-address (align 4) -> variant payload_off = 4!
    // So variant starts at 4 (disc=0 @ 4), ipv4-socket-address starts at 4+4 = 8: port:u16 @ 8!
    push_local_get(&mut tcp_body, 1);
    push_i32_const(&mut tcp_body, 2048);
    push_call(&mut tcp_body, imp_tcp_local_addr);
    push_i32_const(&mut tcp_body, 2048);
    push_i32_load16_u(&mut tcp_body, 8);
    push_local_set(&mut tcp_body, 2);

    // start-listen + finish-listen
    push_local_get(&mut tcp_body, 1);
    push_i32_const(&mut tcp_body, 2048);
    push_call(&mut tcp_body, imp_tcp_start_listen);
    push_local_get(&mut tcp_body, 1);
    push_i32_const(&mut tcp_body, 2048);
    push_call(&mut tcp_body, imp_tcp_finish_listen);

    // create client tcp socket
    push_i32_const(&mut tcp_body, 0);
    push_i32_const(&mut tcp_body, 2048);
    push_call(&mut tcp_body, imp_create_tcp);
    push_i32_const(&mut tcp_body, 2048);
    push_i32_load(&mut tcp_body, 4);
    push_local_set(&mut tcp_body, 3);

    // client start-connect(cli, net, 127.0.0.1:port, 2048)
    push_local_get(&mut tcp_body, 3);
    push_local_get(&mut tcp_body, 0);
    push_ipv4_args(&mut tcp_body, Some(2));
    push_i32_const(&mut tcp_body, 2048);
    push_call(&mut tcp_body, imp_tcp_start_connect);

    // poll client connect until ready
    push_local_get(&mut tcp_body, 3);
    push_call(&mut tcp_body, imp_tcp_sub);
    push_local_tee(&mut tcp_body, 4);
    // store poll handle at 2200
    push_i32_const(&mut tcp_body, 2200);
    push_local_get(&mut tcp_body, 4);
    push_i32_store(&mut tcp_body, 0);
    tcp_body.push(0x1a); // drop tee
    push_i32_const(&mut tcp_body, 2200);
    push_i32_const(&mut tcp_body, 1);
    push_i32_const(&mut tcp_body, 2224);
    push_call(&mut tcp_body, imp_poll);
    push_local_get(&mut tcp_body, 4);
    push_call(&mut tcp_body, imp_poll_drop);

    // client finish-connect -> { disc@0, cli_in@4, cli_out@8 }
    push_local_get(&mut tcp_body, 3);
    push_i32_const(&mut tcp_body, 2048);
    push_call(&mut tcp_body, imp_tcp_finish_connect);
    push_i32_const(&mut tcp_body, 2048);
    push_i32_load(&mut tcp_body, 4);
    push_local_set(&mut tcp_body, 5);
    push_i32_const(&mut tcp_body, 2048);
    push_i32_load(&mut tcp_body, 8);
    push_local_set(&mut tcp_body, 6);

    // poll server listener until accept ready
    push_local_get(&mut tcp_body, 1);
    push_call(&mut tcp_body, imp_tcp_sub);
    push_local_set(&mut tcp_body, 4);
    push_i32_const(&mut tcp_body, 2200);
    push_local_get(&mut tcp_body, 4);
    push_i32_store(&mut tcp_body, 0);
    push_i32_const(&mut tcp_body, 2200);
    push_i32_const(&mut tcp_body, 1);
    push_i32_const(&mut tcp_body, 2224);
    push_call(&mut tcp_body, imp_poll);
    push_local_get(&mut tcp_body, 4);
    push_call(&mut tcp_body, imp_poll_drop);

    // server accept -> { disc@0, sock@4, srv_in@8, srv_out@12 }
    push_local_get(&mut tcp_body, 1);
    push_i32_const(&mut tcp_body, 2048);
    push_call(&mut tcp_body, imp_tcp_accept);
    push_i32_const(&mut tcp_body, 2048);
    push_i32_load(&mut tcp_body, 4);
    push_local_set(&mut tcp_body, 7);
    push_i32_const(&mut tcp_body, 2048);
    push_i32_load(&mut tcp_body, 8);
    push_local_set(&mut tcp_body, 8);
    push_i32_const(&mut tcp_body, 2048);
    push_i32_load(&mut tcp_body, 12);
    push_local_set(&mut tcp_body, 9);

    // client writes "hello-tcp" (ptr=100, len=9)
    push_local_get(&mut tcp_body, 6);
    push_i32_const(&mut tcp_body, 100);
    push_i32_const(&mut tcp_body, 9);
    push_i32_const(&mut tcp_body, 2048);
    push_call(&mut tcp_body, imp_bwrite);

    // server blocking-reads up to 64 bytes -> { disc@0, ptr@4, len@8 }
    push_local_get(&mut tcp_body, 8);
    push_i64_const(&mut tcp_body, 64);
    push_i32_const(&mut tcp_body, 2048);
    push_call(&mut tcp_body, imp_bread);
    // return byte count read (expect 9!)
    push_i32_const(&mut tcp_body, 2048);
    push_i32_load(&mut tcp_body, 8);
    tcp_body.push(0x0b);
    let f_test_tcp = m.func(ty_void_i32, &[(10, CORE_I32)], tcp_body);
    m.export_func("test_tcp", f_test_tcp);

    // test_udp() -> u32: binds two UDP sockets, sends "ping-udp" (8 bytes), polls & receives it!
    let mut udp_body = Vec::new();
    // locals: 0=net, 1=srv, 2=port, 3=srv_in, 4=srv_out, 5=cli, 6=cli_in, 7=cli_out, 8=poll
    push_call(&mut udp_body, imp_inst_net);
    push_local_set(&mut udp_body, 0);

    // create server udp
    push_i32_const(&mut udp_body, 0);
    push_i32_const(&mut udp_body, 2048);
    push_call(&mut udp_body, imp_create_udp);
    push_i32_const(&mut udp_body, 2048);
    push_i32_load(&mut udp_body, 4);
    push_local_set(&mut udp_body, 1);

    // start-bind server
    push_local_get(&mut udp_body, 1);
    push_local_get(&mut udp_body, 0);
    push_ipv4_args(&mut udp_body, None);
    push_i32_const(&mut udp_body, 2048);
    push_call(&mut udp_body, imp_udp_start_bind);
    push_i32_const(&mut udp_body, 2048);
    push_i32_load8_u(&mut udp_body, 0);
    udp_body.extend_from_slice(&[0x04, 0x40]);
    push_i32_const(&mut udp_body, 100);
    push_i32_const(&mut udp_body, 2048);
    push_i32_load8_u(&mut udp_body, 1);
    udp_body.push(0x6a);
    udp_body.push(0x0f);
    udp_body.push(0x0b);

    push_local_get(&mut udp_body, 1);
    push_i32_const(&mut udp_body, 2048);
    push_call(&mut udp_body, imp_udp_finish_bind);

    // server local-address -> port @ offset 8
    push_local_get(&mut udp_body, 1);
    push_i32_const(&mut udp_body, 2048);
    push_call(&mut udp_body, imp_udp_local_addr);
    push_i32_const(&mut udp_body, 2048);
    push_i32_load16_u(&mut udp_body, 8);
    push_local_set(&mut udp_body, 2);

    // server stream(None) -> { disc@0, in@4, out@8 }
    push_local_get(&mut udp_body, 1);
    push_i32_const(&mut udp_body, 0); // option None
    push_ipv4_args(&mut udp_body, None);
    push_i32_const(&mut udp_body, 2048);
    push_call(&mut udp_body, imp_udp_stream);
    push_i32_const(&mut udp_body, 2048);
    push_i32_load(&mut udp_body, 4);
    push_local_set(&mut udp_body, 3);
    push_i32_const(&mut udp_body, 2048);
    push_i32_load(&mut udp_body, 8);
    push_local_set(&mut udp_body, 4);

    // create client udp + bind 127.0.0.1:0 + stream(Some(127.0.0.1:port))
    push_i32_const(&mut udp_body, 0);
    push_i32_const(&mut udp_body, 2048);
    push_call(&mut udp_body, imp_create_udp);
    push_i32_const(&mut udp_body, 2048);
    push_i32_load(&mut udp_body, 4);
    push_local_set(&mut udp_body, 5);

    push_local_get(&mut udp_body, 5);
    push_local_get(&mut udp_body, 0);
    push_ipv4_args(&mut udp_body, None);
    push_i32_const(&mut udp_body, 2048);
    push_call(&mut udp_body, imp_udp_start_bind);
    push_local_get(&mut udp_body, 5);
    push_i32_const(&mut udp_body, 2048);
    push_call(&mut udp_body, imp_udp_finish_bind);

    push_local_get(&mut udp_body, 5);
    push_i32_const(&mut udp_body, 1); // option Some
    push_ipv4_args(&mut udp_body, Some(2));
    push_i32_const(&mut udp_body, 2048);
    push_call(&mut udp_body, imp_udp_stream);
    push_i32_const(&mut udp_body, 2048);
    push_i32_load(&mut udp_body, 4);
    push_local_set(&mut udp_body, 6);
    push_i32_const(&mut udp_body, 2048);
    push_i32_load(&mut udp_body, 8);
    push_local_set(&mut udp_body, 7);

    // Build 1 outgoing-datagram record in memory at 2400:
    // record outgoing-datagram { data: list<u8> (8B@0: ptr=120, len=8), remote-address: option<ip-socket-address> (disc=0 @ 8) }
    push_i32_const(&mut udp_body, 2400);
    push_i32_const(&mut udp_body, 120);
    push_i32_store(&mut udp_body, 0);
    push_i32_const(&mut udp_body, 2400);
    push_i32_const(&mut udp_body, 8);
    push_i32_store(&mut udp_body, 4);
    push_i32_const(&mut udp_body, 2400);
    push_i32_const(&mut udp_body, 0);
    push_i32_store8(&mut udp_body, 8);

    // client check-send -> retptr=2048, then send([dg]) -> retptr=2048
    push_local_get(&mut udp_body, 7);
    push_i32_const(&mut udp_body, 2048);
    push_call(&mut udp_body, imp_udp_check_send);
    push_local_get(&mut udp_body, 7);
    push_i32_const(&mut udp_body, 2400);
    push_i32_const(&mut udp_body, 1);
    push_i32_const(&mut udp_body, 2048);
    push_call(&mut udp_body, imp_udp_send);

    // poll srv_in until datagram arrives
    push_local_get(&mut udp_body, 3);
    push_call(&mut udp_body, imp_udp_in_sub);
    push_local_set(&mut udp_body, 8);
    push_i32_const(&mut udp_body, 2200);
    push_local_get(&mut udp_body, 8);
    push_i32_store(&mut udp_body, 0);
    push_i32_const(&mut udp_body, 2200);
    push_i32_const(&mut udp_body, 1);
    push_i32_const(&mut udp_body, 2224);
    push_call(&mut udp_body, imp_poll);
    push_local_get(&mut udp_body, 8);
    push_call(&mut udp_body, imp_poll_drop);

    // server receive(4) -> { disc@0, list_ptr@4, list_len@8 }
    // first incoming-datagram @ list_ptr: { data_ptr@0, data_len@4, ... }
    push_local_get(&mut udp_body, 3);
    push_i64_const(&mut udp_body, 4);
    push_i32_const(&mut udp_body, 2048);
    push_call(&mut udp_body, imp_udp_recv);
    push_i32_const(&mut udp_body, 2048);
    push_i32_load(&mut udp_body, 4); // list_ptr
    push_i32_load(&mut udp_body, 4); // data_len (expect 8!)
    udp_body.push(0x0b);
    let f_test_udp = m.func(ty_void_i32, &[(9, CORE_I32)], udp_body);
    m.export_func("test_udp", f_test_udp);

    // test_dns() -> u32: resolves "localhost", returns 1 if got Some(ip), or 100+err_code on error!
    let mut dns_body = Vec::new();
    // locals: 0=net, 1=stream, 2=poll
    push_call(&mut dns_body, imp_inst_net);
    push_local_set(&mut dns_body, 0);
    push_local_get(&mut dns_body, 0);
    push_i32_const(&mut dns_body, 140);
    push_i32_const(&mut dns_body, 9);
    push_i32_const(&mut dns_body, 2048);
    push_call(&mut dns_body, imp_dns_resolve);
    push_i32_const(&mut dns_body, 2048);
    push_i32_load8_u(&mut dns_body, 0);
    dns_body.extend_from_slice(&[0x04, 0x40]);
    push_i32_const(&mut dns_body, 100);
    push_i32_const(&mut dns_body, 2048);
    push_i32_load8_u(&mut dns_body, 1);
    dns_body.push(0x6a);
    dns_body.push(0x0f);
    dns_body.push(0x0b);
    push_i32_const(&mut dns_body, 2048);
    push_i32_load(&mut dns_body, 4);
    push_local_set(&mut dns_body, 1);

    push_local_get(&mut dns_body, 1);
    push_call(&mut dns_body, imp_dns_sub);
    push_local_set(&mut dns_body, 2);
    push_i32_const(&mut dns_body, 2200);
    push_local_get(&mut dns_body, 2);
    push_i32_store(&mut dns_body, 0);
    push_i32_const(&mut dns_body, 2200);
    push_i32_const(&mut dns_body, 1);
    push_i32_const(&mut dns_body, 2224);
    push_call(&mut dns_body, imp_poll);
    push_local_get(&mut dns_body, 2);
    push_call(&mut dns_body, imp_poll_drop);

    // resolve-next-address -> result<option<ip-address>, error-code>
    // disc@0 (0=Ok), payload align=2 -> option<ip-address> @ 2: opt_disc@2 (1=Some)!
    push_local_get(&mut dns_body, 1);
    push_i32_const(&mut dns_body, 2048);
    push_call(&mut dns_body, imp_dns_next);
    push_i32_const(&mut dns_body, 2048);
    push_i32_load8_u(&mut dns_body, 2);
    dns_body.push(0x0b);
    let f_test_dns = m.func(ty_void_i32, &[(3, CORE_I32)], dns_body);
    m.export_func("test_dns", f_test_dns);

    // test_limit() -> u32: creates 3 TCP sockets; returns 200 + err_code if any fails, else 0.
    let mut lim_body = Vec::new();
    for _ in 0..3 {
        push_i32_const(&mut lim_body, 0);
        push_i32_const(&mut lim_body, 2048);
        push_call(&mut lim_body, imp_create_tcp);
        push_i32_const(&mut lim_body, 2048);
        push_i32_load8_u(&mut lim_body, 0);
        lim_body.extend_from_slice(&[0x04, 0x40]);
        push_i32_const(&mut lim_body, 200);
        push_i32_const(&mut lim_body, 2048);
        push_i32_load8_u(&mut lim_body, 4); // result<own<tcp>, error-code>: payload @ 4!
        lim_body.push(0x6a);
        lim_body.push(0x0f);
        lim_body.push(0x0b);
    }
    push_i32_const(&mut lim_body, 0);
    lim_body.push(0x0b);
    let f_test_limit = m.func(ty_void_i32, &[], lim_body);
    m.export_func("test_limit", f_test_limit);

    // Assemble Component wiring all WASI socket + io interfaces!
    let mut cb = CompBuilder::new();
    let empty_inst = cb.empty_instance_type();
    let poll_inst_ty = cb.instance_type_with_resources(&["pollable"]);
    let i_inet = cb.import_interface(WASI_SOCKETS_INSTANCE_NETWORK, empty_inst);
    let i_tcpc = cb.import_interface(WASI_SOCKETS_TCP_CREATE_SOCKET, empty_inst);
    let i_tcp = cb.import_interface(WASI_SOCKETS_TCP, empty_inst);
    let i_udpc = cb.import_interface(WASI_SOCKETS_UDP_CREATE_SOCKET, empty_inst);
    let i_udp = cb.import_interface(WASI_SOCKETS_UDP, empty_inst);
    let i_dns = cb.import_interface(WASI_SOCKETS_IP_NAME_LOOKUP, empty_inst);
    let i_poll = cb.import_interface(WASI_IO_POLL, poll_inst_ty);
    let i_streams = cb.import_interface(WASI_IO_STREAMS, empty_inst);

    let poll_ty = cb.alias_instance_type(i_poll, "pollable");

    // Memory carrier module exporting `memory` + `cabi_realloc` before `canon lower`.
    let mut mem_mod = CoreMod::new();
    mem_mod.memory(4);
    mem_mod.export_memory("memory");
    mem_mod.add_bump_realloc(32_768);
    let cm_mem = cb.core_module(&mem_mod.finish());
    let ci_mem = cb.instantiate_core(cm_mem, &[]);
    let mem = cb.alias_core_memory(ci_mem, "memory");
    let realloc = cb.alias_core_func(ci_mem, "cabi_realloc");
    let mem_opts = [
        CanonOptEnc::Utf8,
        CanonOptEnc::Memory(mem),
        CanonOptEnc::Realloc(realloc),
    ];

    let f_inet = cb.alias_instance_func(i_inet, "instance-network");
    let f_ctcp = cb.alias_instance_func(i_tcpc, "create-tcp-socket");
    let f_tsb = cb.alias_instance_func(i_tcp, "[method]tcp-socket.start-bind");
    let f_tfb = cb.alias_instance_func(i_tcp, "[method]tcp-socket.finish-bind");
    let f_tla = cb.alias_instance_func(i_tcp, "[method]tcp-socket.local-address");
    let f_tsl = cb.alias_instance_func(i_tcp, "[method]tcp-socket.start-listen");
    let f_tfl = cb.alias_instance_func(i_tcp, "[method]tcp-socket.finish-listen");
    let f_tsc = cb.alias_instance_func(i_tcp, "[method]tcp-socket.start-connect");
    let f_tfc = cb.alias_instance_func(i_tcp, "[method]tcp-socket.finish-connect");
    let f_tac = cb.alias_instance_func(i_tcp, "[method]tcp-socket.accept");
    let f_tsub = cb.alias_instance_func(i_tcp, "[method]tcp-socket.subscribe");
    let f_poll = cb.alias_instance_func(i_poll, "poll");
    let f_bwrite =
        cb.alias_instance_func(i_streams, "[method]output-stream.blocking-write-and-flush");
    let f_bread = cb.alias_instance_func(i_streams, "[method]input-stream.blocking-read");
    let f_cudp = cb.alias_instance_func(i_udpc, "create-udp-socket");
    let f_usb = cb.alias_instance_func(i_udp, "[method]udp-socket.start-bind");
    let f_ufb = cb.alias_instance_func(i_udp, "[method]udp-socket.finish-bind");
    let f_ula = cb.alias_instance_func(i_udp, "[method]udp-socket.local-address");
    let f_ustr = cb.alias_instance_func(i_udp, "[method]udp-socket.stream");
    let f_ucsnd = cb.alias_instance_func(i_udp, "[method]outgoing-datagram-stream.check-send");
    let f_usnd = cb.alias_instance_func(i_udp, "[method]outgoing-datagram-stream.send");
    let f_urcv = cb.alias_instance_func(i_udp, "[method]incoming-datagram-stream.receive");
    let f_usub = cb.alias_instance_func(i_udp, "[method]incoming-datagram-stream.subscribe");
    let f_dres = cb.alias_instance_func(i_dns, "resolve-addresses");
    let f_dnxt =
        cb.alias_instance_func(i_dns, "[method]resolve-address-stream.resolve-next-address");
    let f_dsub = cb.alias_instance_func(i_dns, "[method]resolve-address-stream.subscribe");

    let c_inet = cb.canon_lower(f_inet, &[]);
    let c_ctcp = cb.canon_lower(f_ctcp, &mem_opts);
    let c_tsb = cb.canon_lower(f_tsb, &mem_opts);
    let c_tfb = cb.canon_lower(f_tfb, &mem_opts);
    let c_tla = cb.canon_lower(f_tla, &mem_opts);
    let c_tsl = cb.canon_lower(f_tsl, &mem_opts);
    let c_tfl = cb.canon_lower(f_tfl, &mem_opts);
    let c_tsc = cb.canon_lower(f_tsc, &mem_opts);
    let c_tfc = cb.canon_lower(f_tfc, &mem_opts);
    let c_tac = cb.canon_lower(f_tac, &mem_opts);
    let c_tsub = cb.canon_lower(f_tsub, &[]);
    let c_poll = cb.canon_lower(f_poll, &mem_opts);
    let c_pdrop = cb.canon_resource_drop(poll_ty);
    let c_bwrite = cb.canon_lower(f_bwrite, &mem_opts);
    let c_bread = cb.canon_lower(f_bread, &mem_opts);
    let c_cudp = cb.canon_lower(f_cudp, &mem_opts);
    let c_usb = cb.canon_lower(f_usb, &mem_opts);
    let c_ufb = cb.canon_lower(f_ufb, &mem_opts);
    let c_ula = cb.canon_lower(f_ula, &mem_opts);
    let c_ustr = cb.canon_lower(f_ustr, &mem_opts);
    let c_ucsnd = cb.canon_lower(f_ucsnd, &mem_opts);
    let c_usnd = cb.canon_lower(f_usnd, &mem_opts);
    let c_urcv = cb.canon_lower(f_urcv, &mem_opts);
    let c_usub = cb.canon_lower(f_usub, &[]);
    let c_dres = cb.canon_lower(f_dres, &mem_opts);
    let c_dnxt = cb.canon_lower(f_dnxt, &mem_opts);
    let c_dsub = cb.canon_lower(f_dsub, &[]);

    let bag_env = cb.core_instance_from_exports(&[("memory", 0x02, mem)]);
    let bag_net = cb.core_instance_from_exports(&[("instance-network", 0x00, c_inet)]);
    let bag_tcpc = cb.core_instance_from_exports(&[("create-tcp-socket", 0x00, c_ctcp)]);
    let bag_tcp = cb.core_instance_from_exports(&[
        ("start-bind", 0x00, c_tsb),
        ("finish-bind", 0x00, c_tfb),
        ("local-address", 0x00, c_tla),
        ("start-listen", 0x00, c_tsl),
        ("finish-listen", 0x00, c_tfl),
        ("start-connect", 0x00, c_tsc),
        ("finish-connect", 0x00, c_tfc),
        ("accept", 0x00, c_tac),
        ("subscribe", 0x00, c_tsub),
    ]);
    let bag_poll =
        cb.core_instance_from_exports(&[("poll", 0x00, c_poll), ("drop-poll", 0x00, c_pdrop)]);
    let bag_streams = cb.core_instance_from_exports(&[
        ("blocking-write", 0x00, c_bwrite),
        ("blocking-read", 0x00, c_bread),
    ]);
    let bag_udpc = cb.core_instance_from_exports(&[("create-udp-socket", 0x00, c_cudp)]);
    let bag_udp = cb.core_instance_from_exports(&[
        ("start-bind", 0x00, c_usb),
        ("finish-bind", 0x00, c_ufb),
        ("local-address", 0x00, c_ula),
        ("stream", 0x00, c_ustr),
        ("check-send", 0x00, c_ucsnd),
        ("send", 0x00, c_usnd),
        ("receive", 0x00, c_urcv),
        ("in-sub", 0x00, c_usub),
    ]);
    let bag_dns = cb.core_instance_from_exports(&[
        ("resolve-addresses", 0x00, c_dres),
        ("resolve-next-address", 0x00, c_dnxt),
        ("subscribe", 0x00, c_dsub),
    ]);

    let cm_main = cb.core_module(&m.finish());
    let ci_main = cb.instantiate_core(
        cm_main,
        &[
            ("env", bag_env),
            ("net", bag_net),
            ("tcpc", bag_tcpc),
            ("tcp", bag_tcp),
            ("poll", bag_poll),
            ("streams", bag_streams),
            ("udpc", bag_udpc),
            ("udp", bag_udp),
            ("dns", bag_dns),
        ],
    );

    let t_u32 = cb.func_type(&[], Some(ValTypeEnc::Prim(COMP_U32)));
    for name in ["test_tcp", "test_udp", "test_dns", "test_limit"] {
        let cf = cb.alias_core_func(ci_main, name);
        let lf = cb.canon_lift(cf, &[], t_u32);
        cb.export_func(name, lf);
    }
    let comp = NativeComponent::from_binary(&engine, &cb.finish()).unwrap();

    // (A) Default `add_wasi_p2_to_linker` has `WasiNetPolicy::DenyAll` -> TCP, UDP, DNS all rejected with access-denied (1)!
    {
        let mut linker: NativeComponentLinker<WasiHostCtx> = NativeComponentLinker::new(&engine);
        add_wasi_p2_to_linker(&mut linker, |s| s).unwrap();
        let mut store = Store::new(&engine, WasiHostCtxBuilder::new().build());
        let inst = linker.instantiate(&mut store, &comp).unwrap();

        let f_tcp: TypedComponentFunc<(), u32> = inst.get_typed_func(&store, "test_tcp").unwrap();
        let f_udp: TypedComponentFunc<(), u32> = inst.get_typed_func(&store, "test_udp").unwrap();
        let f_dns: TypedComponentFunc<(), u32> = inst.get_typed_func(&store, "test_dns").unwrap();
        assert_eq!(f_tcp.call(&mut store, ()).unwrap(), 101); // 100 + access-denied(1)
        assert_eq!(f_udp.call(&mut store, ()).unwrap(), 101);
        assert_eq!(f_dns.call(&mut store, ()).unwrap(), 101);
    }

    // (B) `WasiNetPolicy::AllowLoopbackOnly` -> TCP echo (9B), UDP echo (8B), DNS localhost (Some=1)!
    {
        let mut linker: NativeComponentLinker<WasiHostCtx> = NativeComponentLinker::new(&engine);
        let cfg = WasiP2Config::new().with_net_policy(WasiNetPolicy::AllowLoopbackOnly);
        add_wasi_p2_with_config_to_linker(&mut linker, cfg, |s| s).unwrap();
        let mut store = Store::new(&engine, WasiHostCtxBuilder::new().build());
        let inst = linker.instantiate(&mut store, &comp).unwrap();

        let f_tcp: TypedComponentFunc<(), u32> = inst.get_typed_func(&store, "test_tcp").unwrap();
        let f_udp: TypedComponentFunc<(), u32> = inst.get_typed_func(&store, "test_udp").unwrap();
        let f_dns: TypedComponentFunc<(), u32> = inst.get_typed_func(&store, "test_dns").unwrap();
        assert_eq!(f_tcp.call(&mut store, ()).unwrap(), 9);
        assert_eq!(f_udp.call(&mut store, ()).unwrap(), 8);
        assert_eq!(f_dns.call(&mut store, ()).unwrap(), 1);
    }

    // (C) Anti-DoS `max_sockets = 2` -> 3rd socket creation fails with `new-socket-limit` (10 -> 210)!
    {
        let mut linker: NativeComponentLinker<WasiHostCtx> = NativeComponentLinker::new(&engine);
        let cfg = WasiP2Config::new()
            .with_net_policy(WasiNetPolicy::AllowLoopbackOnly)
            .with_max_sockets(2);
        add_wasi_p2_with_config_to_linker(&mut linker, cfg, |s| s).unwrap();
        let mut store = Store::new(&engine, WasiHostCtxBuilder::new().build());
        let inst = linker.instantiate(&mut store, &comp).unwrap();

        let f_lim: TypedComponentFunc<(), u32> = inst.get_typed_func(&store, "test_limit").unwrap();
        assert_eq!(f_lim.call(&mut store, ()).unwrap(), 210); // 200 + new-socket-limit(10)
    }
}

#[test]
fn wasi_p2_random_insecure_and_cli_terminals() {
    let engine = Engine::new(&Config::new()).unwrap();

    let mut m = CoreMod::new();
    m.import_memory("env", "memory", 2);
    let ty_bytes = m.ty(&[CORE_I64, CORE_I32], &[]);
    let ty_u64 = m.ty(&[], &[CORE_I64]);
    let ty_retptr = m.ty(&[CORE_I32], &[]);
    let ty_void_i32 = m.ty(&[], &[CORE_I32]);

    let imp_rbytes = m.import_func("rand", "get-bytes", ty_bytes);
    let imp_ru64 = m.import_func("rand", "get-u64", ty_u64);
    let imp_seed = m.import_func("seed", "insecure-seed", ty_retptr);
    let imp_tin = m.import_func("term", "stdin", ty_retptr);
    let imp_tout = m.import_func("term", "stdout", ty_retptr);
    let imp_terr = m.import_func("term", "stderr", ty_retptr);

    // check_random() -> u32: verifies 32 bytes non-all-zero, two u64 calls differ, two seed calls identical!
    let mut rbody = Vec::new();
    // get-insecure-random-bytes(32, 1024) -> { ptr@0, len@4 }
    push_i64_const(&mut rbody, 32);
    push_i32_const(&mut rbody, 1024);
    push_call(&mut rbody, imp_rbytes);
    // local 0 = bitmask of checks: bit0=(len==32), bit1=(first_u64!=0), bit2=(u64_a!=u64_b), bit3=(seed1==seed2)
    push_i32_const(&mut rbody, 1024);
    push_i32_load(&mut rbody, 4);
    push_i32_const(&mut rbody, 32);
    rbody.push(0x46); // eq
    push_local_set(&mut rbody, 0);

    // Check first 8 bytes of generated buffer are not all zero
    push_i32_const(&mut rbody, 1024);
    push_i32_load(&mut rbody, 0);
    rbody.extend_from_slice(&[0x29, 3, 0]); // i64.load align=8 off=0
    push_i64_const(&mut rbody, 0);
    rbody.push(0x52); // i64.ne
    push_i32_const(&mut rbody, 1);
    rbody.push(0x74); // shl 1
    push_local_get(&mut rbody, 0);
    rbody.push(0x72); // or
    push_local_set(&mut rbody, 0);

    // Two u64 calls differ
    push_call(&mut rbody, imp_ru64);
    push_call(&mut rbody, imp_ru64);
    rbody.push(0x52); // i64.ne
    push_i32_const(&mut rbody, 2);
    rbody.push(0x74);
    push_local_get(&mut rbody, 0);
    rbody.push(0x72);
    push_local_set(&mut rbody, 0);

    // Two insecure-seed calls return identical (lo, hi)
    push_i32_const(&mut rbody, 1056);
    push_call(&mut rbody, imp_seed);
    push_i32_const(&mut rbody, 1088);
    push_call(&mut rbody, imp_seed);
    push_i32_const(&mut rbody, 1056);
    rbody.extend_from_slice(&[0x29, 3, 0]);
    push_i32_const(&mut rbody, 1088);
    rbody.extend_from_slice(&[0x29, 3, 0]);
    rbody.push(0x51); // i64.eq
    push_i32_const(&mut rbody, 1056);
    rbody.extend_from_slice(&[0x29, 3, 8]);
    push_i32_const(&mut rbody, 1088);
    rbody.extend_from_slice(&[0x29, 3, 8]);
    rbody.push(0x51); // i64.eq
    rbody.push(0x71); // and
    push_i32_const(&mut rbody, 3);
    rbody.push(0x74);
    push_local_get(&mut rbody, 0);
    rbody.push(0x72);
    rbody.push(0x0b);
    let f_check_rand = m.func(ty_void_i32, &[(1, CORE_I32)], rbody);
    m.export_func("check_random", f_check_rand);

    // check_terminals() -> u32: returns bitmask (bit0=stdin_some, bit1=stdout_some, bit2=stderr_some)
    let mut tbody = Vec::new();
    push_i32_const(&mut tbody, 1200);
    push_call(&mut tbody, imp_tin);
    push_i32_const(&mut tbody, 1216);
    push_call(&mut tbody, imp_tout);
    push_i32_const(&mut tbody, 1232);
    push_call(&mut tbody, imp_terr);

    push_i32_const(&mut tbody, 1200);
    push_i32_load8_u(&mut tbody, 0);
    push_i32_const(&mut tbody, 1216);
    push_i32_load8_u(&mut tbody, 0);
    push_i32_const(&mut tbody, 1);
    tbody.push(0x74);
    tbody.push(0x72);
    push_i32_const(&mut tbody, 1232);
    push_i32_load8_u(&mut tbody, 0);
    push_i32_const(&mut tbody, 2);
    tbody.push(0x74);
    tbody.push(0x72);
    tbody.push(0x0b);
    let f_check_term = m.func(ty_void_i32, &[], tbody);
    m.export_func("check_terminals", f_check_term);

    let mut cb = CompBuilder::new();
    let empty_inst = cb.empty_instance_type();
    let i_rand = cb.import_interface(WASI_RANDOM_INSECURE, empty_inst);
    let i_seed = cb.import_interface(WASI_RANDOM_INSECURE_SEED, empty_inst);
    let _i_ti = cb.import_interface(WASI_CLI_TERMINAL_INPUT, empty_inst);
    let _i_to = cb.import_interface(WASI_CLI_TERMINAL_OUTPUT, empty_inst);
    let i_tsin = cb.import_interface(WASI_CLI_TERMINAL_STDIN, empty_inst);
    let i_tsout = cb.import_interface(WASI_CLI_TERMINAL_STDOUT, empty_inst);
    let i_tserr = cb.import_interface(WASI_CLI_TERMINAL_STDERR, empty_inst);

    let mut mem_mod = CoreMod::new();
    mem_mod.memory(2);
    mem_mod.export_memory("memory");
    mem_mod.add_bump_realloc(8192);
    let cm_mem = cb.core_module(&mem_mod.finish());
    let ci_mem = cb.instantiate_core(cm_mem, &[]);
    let mem = cb.alias_core_memory(ci_mem, "memory");
    let realloc = cb.alias_core_func(ci_mem, "cabi_realloc");
    let mem_opts = [CanonOptEnc::Memory(mem), CanonOptEnc::Realloc(realloc)];

    let c_rbytes = cb.lower_iface(i_rand, "get-insecure-random-bytes", &mem_opts);
    let c_ru64 = cb.lower_iface(i_rand, "get-insecure-random-u64", &[]);
    let c_seed = cb.lower_iface(i_seed, "insecure-seed", &mem_opts);
    let c_tin = cb.lower_iface(i_tsin, "get-terminal-stdin", &mem_opts);
    let c_tout = cb.lower_iface(i_tsout, "get-terminal-stdout", &mem_opts);
    let c_terr = cb.lower_iface(i_tserr, "get-terminal-stderr", &mem_opts);

    let bag_env = cb.core_instance_from_exports(&[("memory", 0x02, mem)]);
    let bag_rand =
        cb.core_instance_from_exports(&[("get-bytes", 0x00, c_rbytes), ("get-u64", 0x00, c_ru64)]);
    let bag_seed = cb.core_instance_from_exports(&[("insecure-seed", 0x00, c_seed)]);
    let bag_term = cb.core_instance_from_exports(&[
        ("stdin", 0x00, c_tin),
        ("stdout", 0x00, c_tout),
        ("stderr", 0x00, c_terr),
    ]);

    let cm_main = cb.core_module(&m.finish());
    let ci_main = cb.instantiate_core(
        cm_main,
        &[
            ("env", bag_env),
            ("rand", bag_rand),
            ("seed", bag_seed),
            ("term", bag_term),
        ],
    );
    let t_u32 = cb.func_type(&[], Some(ValTypeEnc::Prim(COMP_U32)));
    let f1 = cb.lift_core(ci_main, "check_random", &[], t_u32);
    let f2 = cb.lift_core(ci_main, "check_terminals", &[], t_u32);
    cb.export_func("check-random", f1);
    cb.export_func("check-terminals", f2);

    let comp = NativeComponent::from_binary(&engine, &cb.finish()).unwrap();

    // Default config: all terminals report None (0b000), random passes all 4 checks (0b1111 = 15)
    {
        let mut linker: NativeComponentLinker<WasiHostCtx> = NativeComponentLinker::new(&engine);
        add_wasi_p2_to_linker(&mut linker, |s| s).unwrap();
        let mut store = Store::new(&engine, WasiHostCtxBuilder::new().build());
        let inst = linker.instantiate(&mut store, &comp).unwrap();
        let cr: TypedComponentFunc<(), u32> = inst.get_typed_func(&store, "check-random").unwrap();
        let ct: TypedComponentFunc<(), u32> =
            inst.get_typed_func(&store, "check-terminals").unwrap();
        assert_eq!(cr.call(&mut store, ()).unwrap(), 0b1111);
        assert_eq!(ct.call(&mut store, ()).unwrap(), 0b000);
    }

    // Explicit terminal overrides: stdin=Some, stdout=Some, stderr=None -> 0b011
    {
        let mut linker: NativeComponentLinker<WasiHostCtx> = NativeComponentLinker::new(&engine);
        let cfg = WasiP2Config::new().with_terminal_overrides(Some(true), Some(true), Some(false));
        add_wasi_p2_with_config_to_linker(&mut linker, cfg, |s| s).unwrap();
        let mut store = Store::new(&engine, WasiHostCtxBuilder::new().build());
        let inst = linker.instantiate(&mut store, &comp).unwrap();
        let ct: TypedComponentFunc<(), u32> =
            inst.get_typed_func(&store, "check-terminals").unwrap();
        assert_eq!(ct.call(&mut store, ()).unwrap(), 0b011);
    }
}

// =============================================================================
// 3. WASI Preview 2 HTTP/1.1 (`incoming-handler`, `outgoing-handler`, `serve_wasi_http`)
// =============================================================================

/// Builds a real AOT WASI P2 `wasi:http/incoming-handler@0.2.0` component:
/// - Reads `incoming-request.path-with-query` and `incoming-request.consume().stream().blocking-read(1024)`.
/// - Sets status `201`, adds header `x-handled: aot`, echoes `<path>|<body_bytes>` into `outgoing-body`,
///   and calls `[static]response-outparam.set`!
fn build_incoming_http_handler_component() -> Vec<u8> {
    let mut m = CoreMod::new();
    m.import_memory("env", "memory", 4);
    m.data(100, b"x-handled");
    m.data(120, b"aot");
    m.data(130, b"|");

    let ty_void_i32 = m.ty(&[], &[CORE_I32]);
    let ty_i32_i32 = m.ty(&[CORE_I32], &[CORE_I32]);
    let ty_i32_i32_void = m.ty(&[CORE_I32, CORE_I32], &[]);
    let ty_i32_i32_i32 = m.ty(&[CORE_I32, CORE_I32], &[CORE_I32]);
    let ty_append = m.ty(
        &[CORE_I32, CORE_I32, CORE_I32, CORE_I32, CORE_I32, CORE_I32],
        &[],
    );
    let ty_read = m.ty(&[CORE_I32, CORE_I64, CORE_I32], &[]);
    let ty_write = m.ty(&[CORE_I32, CORE_I32, CORE_I32, CORE_I32], &[]);
    let ty_finish = m.ty(&[CORE_I32, CORE_I32, CORE_I32, CORE_I32], &[]);
    // response-outparam.set(param, res_disc, resp_h, p1, p2_i64, p3, p4, p5, p6)
    let ty_outset = m.ty(
        &[
            CORE_I32, CORE_I32, CORE_I32, CORE_I32, CORE_I64, CORE_I32, CORE_I32, CORE_I32,
            CORE_I32,
        ],
        &[],
    );

    let imp_req_path = m.import_func("http", "req-path", ty_i32_i32_void);
    let imp_req_consume = m.import_func("http", "req-consume", ty_i32_i32_void);
    let imp_in_stream = m.import_func("http", "in-stream", ty_i32_i32_void);
    let imp_fields_new = m.import_func("http", "fields-new", ty_void_i32);
    let imp_fields_append = m.import_func("http", "fields-append", ty_append);
    let imp_resp_new = m.import_func("http", "resp-new", ty_i32_i32);
    let imp_resp_status = m.import_func("http", "resp-set-status", ty_i32_i32_i32);
    let imp_resp_body = m.import_func("http", "resp-body", ty_i32_i32_void);
    let imp_out_write = m.import_func("http", "out-body-write", ty_i32_i32_void);
    let imp_out_finish = m.import_func("http", "out-body-finish", ty_finish);
    let imp_out_set = m.import_func("http", "outparam-set", ty_outset);
    let imp_bread = m.import_func("streams", "blocking-read", ty_read);
    let imp_bwrite = m.import_func("streams", "blocking-write", ty_write);

    // handle(req: i32, outparam: i32)
    // locals: 2=path_ptr, 3=path_len, 4=in_body, 5=in_stream, 6=body_ptr, 7=body_len,
    //         8=fields, 9=resp, 10=out_body, 11=out_stream
    let mut body = Vec::new();

    // path-with-query(req, 2048) -> { disc@0, ptr@4, len@8 }
    push_local_get(&mut body, 0);
    push_i32_const(&mut body, 2048);
    push_call(&mut body, imp_req_path);
    push_i32_const(&mut body, 2048);
    push_i32_load(&mut body, 4);
    push_local_set(&mut body, 2);
    push_i32_const(&mut body, 2048);
    push_i32_load(&mut body, 8);
    push_local_set(&mut body, 3);

    // consume request body
    push_local_get(&mut body, 0);
    push_i32_const(&mut body, 2048);
    push_call(&mut body, imp_req_consume);
    push_i32_const(&mut body, 2048);
    push_i32_load(&mut body, 4);
    push_local_set(&mut body, 4);

    push_local_get(&mut body, 4);
    push_i32_const(&mut body, 2048);
    push_call(&mut body, imp_in_stream);
    push_i32_const(&mut body, 2048);
    push_i32_load(&mut body, 4);
    push_local_set(&mut body, 5);

    push_local_get(&mut body, 5);
    push_i64_const(&mut body, 1024);
    push_i32_const(&mut body, 2048);
    push_call(&mut body, imp_bread);
    // If Ok (disc==0), save ptr@4, len@8; else 0, 0
    push_i32_const(&mut body, 2048);
    push_i32_load8_u(&mut body, 0);
    body.extend_from_slice(&[0x45, 0x04, 0x40]); // if disc == 0
    push_i32_const(&mut body, 2048);
    push_i32_load(&mut body, 4);
    push_local_set(&mut body, 6);
    push_i32_const(&mut body, 2048);
    push_i32_load(&mut body, 8);
    push_local_set(&mut body, 7);
    body.push(0x0b);

    // Create response headers: x-handled: aot
    push_call(&mut body, imp_fields_new);
    push_local_set(&mut body, 8);
    push_local_get(&mut body, 8);
    push_i32_const(&mut body, 100);
    push_i32_const(&mut body, 9);
    push_i32_const(&mut body, 120);
    push_i32_const(&mut body, 3);
    push_i32_const(&mut body, 2048);
    push_call(&mut body, imp_fields_append);

    // Create outgoing-response(fields), set status 201
    push_local_get(&mut body, 8);
    push_call(&mut body, imp_resp_new);
    push_local_set(&mut body, 9);
    push_local_get(&mut body, 9);
    push_i32_const(&mut body, 201);
    push_call(&mut body, imp_resp_status);
    body.push(0x1a); // drop result

    // Get outgoing-body + output-stream
    push_local_get(&mut body, 9);
    push_i32_const(&mut body, 2048);
    push_call(&mut body, imp_resp_body);
    push_i32_const(&mut body, 2048);
    push_i32_load(&mut body, 4);
    push_local_set(&mut body, 10);

    push_local_get(&mut body, 10);
    push_i32_const(&mut body, 2048);
    push_call(&mut body, imp_out_write);
    push_i32_const(&mut body, 2048);
    push_i32_load(&mut body, 4);
    push_local_set(&mut body, 11);

    // Write path, "|", body
    push_local_get(&mut body, 11);
    push_local_get(&mut body, 2);
    push_local_get(&mut body, 3);
    push_i32_const(&mut body, 2048);
    push_call(&mut body, imp_bwrite);

    push_local_get(&mut body, 11);
    push_i32_const(&mut body, 130);
    push_i32_const(&mut body, 1);
    push_i32_const(&mut body, 2048);
    push_call(&mut body, imp_bwrite);

    push_local_get(&mut body, 11);
    push_local_get(&mut body, 6);
    push_local_get(&mut body, 7);
    push_i32_const(&mut body, 2048);
    push_call(&mut body, imp_bwrite);

    // Finish outgoing-body(out_body, None)
    push_local_get(&mut body, 10);
    push_i32_const(&mut body, 0);
    push_i32_const(&mut body, 0);
    push_i32_const(&mut body, 2048);
    push_call(&mut body, imp_out_finish);

    // response-outparam.set(outparam, Ok(resp))
    push_local_get(&mut body, 1);
    push_i32_const(&mut body, 0); // Result::Ok
    push_local_get(&mut body, 9);
    push_i32_const(&mut body, 0);
    push_i64_const(&mut body, 0);
    push_i32_const(&mut body, 0);
    push_i32_const(&mut body, 0);
    push_i32_const(&mut body, 0);
    push_i32_const(&mut body, 0);
    push_call(&mut body, imp_out_set);
    body.push(0x0b);

    let f_handle = m.func(ty_i32_i32_void, &[(10, CORE_I32)], body);
    m.export_func("handle", f_handle);

    let mut cb = CompBuilder::new();
    let empty_inst = cb.empty_instance_type();
    let http_inst_ty = cb.instance_type_with_resources(&["incoming-request", "response-outparam"]);
    let i_http = cb.import_interface(WASI_HTTP_TYPES, http_inst_ty);
    let i_streams = cb.import_interface(WASI_IO_STREAMS, empty_inst);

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

/// Builds a real AOT WASI P2 `wasi:http/outgoing-handler@0.2.0` test component exporting:
/// - `fetch(authority: string, path: string) -> string`: executes HTTP GET, returns
///   `"<status>|<body_bytes>|<trailer_present>"` on success, or `"ERR:<code_disc>"` on HTTP error!
/// - `test-crlf-rejection() -> u32`: checks CRLF injection rejected by `fields.append` (bit 0)
///   and `outgoing-request.set-path-with-query` (bit 1) -> expects `0b11 = 3`!
fn build_outgoing_http_client_component() -> Vec<u8> {
    let mut m = CoreMod::new();
    m.import_memory("env", "memory", 4);
    m.data(100, b"x-bad");
    m.data(120, b"ok\r\nEvil: injected");
    m.data(150, b"/bad\r\nHost: evil");
    m.data(180, b"x-req-test");
    m.data(200, b"wtime");
    m.data(220, b"x-trailer");

    let ty_void_i32 = m.ty(&[], &[CORE_I32]);
    let ty_i32_i32 = m.ty(&[CORE_I32], &[CORE_I32]);
    let ty_i32_void = m.ty(&[CORE_I32], &[]);
    let ty_i32_i32_void = m.ty(&[CORE_I32, CORE_I32], &[]);
    let ty_append = m.ty(
        &[CORE_I32, CORE_I32, CORE_I32, CORE_I32, CORE_I32, CORE_I32],
        &[],
    );
    let ty_set_scheme = m.ty(
        &[CORE_I32, CORE_I32, CORE_I32, CORE_I32, CORE_I32],
        &[CORE_I32],
    );
    let ty_set_opt_str = m.ty(&[CORE_I32, CORE_I32, CORE_I32, CORE_I32], &[CORE_I32]);
    let ty_handle = m.ty(&[CORE_I32, CORE_I32, CORE_I32, CORE_I32], &[]);
    let ty_poll = m.ty(&[CORE_I32, CORE_I32, CORE_I32], &[]);
    let ty_read = m.ty(&[CORE_I32, CORE_I64, CORE_I32], &[]);
    let ty_fget = m.ty(&[CORE_I32, CORE_I32, CORE_I32, CORE_I32], &[]);
    let ty_fetch = m.ty(&[CORE_I32, CORE_I32, CORE_I32, CORE_I32], &[CORE_I32]);

    let imp_fnew = m.import_func("http", "fields-new", ty_void_i32);
    let imp_fapp = m.import_func("http", "fields-append", ty_append);
    let imp_fget = m.import_func("http", "fields-get", ty_fget);
    let imp_rnew = m.import_func("http", "req-new", ty_i32_i32);
    let imp_rscheme = m.import_func("http", "req-set-scheme", ty_set_scheme);
    let imp_rauth = m.import_func("http", "req-set-authority", ty_set_opt_str);
    let imp_rpath = m.import_func("http", "req-set-path", ty_set_opt_str);
    let imp_handle = m.import_func("out", "handle", ty_handle);
    let imp_fsub = m.import_func("http", "fut-sub", ty_i32_i32);
    let imp_futget = m.import_func("http", "fut-get", ty_i32_i32_void);
    let imp_rstat = m.import_func("http", "resp-status", ty_i32_i32);
    let imp_rcons = m.import_func("http", "resp-consume", ty_i32_i32_void);
    let imp_bstr = m.import_func("http", "body-stream", ty_i32_i32_void);
    let imp_bfin = m.import_func("http", "body-finish", ty_i32_i32);
    let imp_trget = m.import_func("http", "trailers-get", ty_i32_i32_void);
    let imp_poll = m.import_func("poll", "poll", ty_poll);
    let imp_pdrop = m.import_func("poll", "drop-poll", ty_i32_void);
    let imp_bread = m.import_func("streams", "blocking-read", ty_read);

    // fetch(auth_ptr, auth_len, path_ptr, path_len) -> retptr=4096 (tuple<u32, u32, list<u8>>)
    // Layout of tuple<u32, u32, list<u8>> at 4096:
    //   0: status_or_err (status 100..599 on Ok, OR 1000 + error_code_disc on Err)
    //   4: trailer_count (number of `x-trailer` values found via future-trailers.get)
    //   8: body_ptr
    //  12: body_len
    // locals: 4=fields, 5=req, 6=fut, 7=poll, 8=resp, 9=status, 10=in_body, 11=in_stream,
    //         12=bptr, 13=blen, 14=ftrail, 15=tr_count
    let mut fbody = Vec::new();
    push_call(&mut fbody, imp_fnew);
    push_local_set(&mut fbody, 4);
    // Append valid header x-req-test: wtime
    push_local_get(&mut fbody, 4);
    push_i32_const(&mut fbody, 180);
    push_i32_const(&mut fbody, 10);
    push_i32_const(&mut fbody, 200);
    push_i32_const(&mut fbody, 5);
    push_i32_const(&mut fbody, 2048);
    push_call(&mut fbody, imp_fapp);

    push_local_get(&mut fbody, 4);
    push_call(&mut fbody, imp_rnew);
    push_local_set(&mut fbody, 5);

    // set-scheme(Some(HTTP))
    push_local_get(&mut fbody, 5);
    push_i32_const(&mut fbody, 1); // Some
    push_i32_const(&mut fbody, 0); // HTTP
    push_i32_const(&mut fbody, 0);
    push_i32_const(&mut fbody, 0);
    push_call(&mut fbody, imp_rscheme);
    fbody.push(0x1a);

    // set-authority(Some(auth))
    push_local_get(&mut fbody, 5);
    push_i32_const(&mut fbody, 1);
    push_local_get(&mut fbody, 0);
    push_local_get(&mut fbody, 1);
    push_call(&mut fbody, imp_rauth);
    fbody.push(0x1a);

    // set-path-with-query(Some(path))
    push_local_get(&mut fbody, 5);
    push_i32_const(&mut fbody, 1);
    push_local_get(&mut fbody, 2);
    push_local_get(&mut fbody, 3);
    push_call(&mut fbody, imp_rpath);
    fbody.push(0x1a);

    // outgoing-handler.handle(req, None, retptr=2048) -> { disc@0, fut_or_err@8 }
    push_local_get(&mut fbody, 5);
    push_i32_const(&mut fbody, 0);
    push_i32_const(&mut fbody, 0);
    push_i32_const(&mut fbody, 2048);
    push_call(&mut fbody, imp_handle);

    // If handle() returned immediate Err (e.g. policy DenyAll -> HTTP-request-denied=15):
    push_i32_const(&mut fbody, 2048);
    push_i32_load8_u(&mut fbody, 0);
    fbody.extend_from_slice(&[0x04, 0x40]);
    push_i32_const(&mut fbody, 4096);
    push_i32_const(&mut fbody, 1000);
    push_i32_const(&mut fbody, 2048);
    push_i32_load8_u(&mut fbody, 8);
    fbody.push(0x6a);
    push_i32_store(&mut fbody, 0);
    push_i32_const(&mut fbody, 4096);
    push_i32_const(&mut fbody, 0);
    push_i32_store(&mut fbody, 4);
    push_i32_const(&mut fbody, 4096);
    push_i32_const(&mut fbody, 0);
    push_i32_store(&mut fbody, 8);
    push_i32_const(&mut fbody, 4096);
    push_i32_const(&mut fbody, 0);
    push_i32_store(&mut fbody, 12);
    push_i32_const(&mut fbody, 4096);
    fbody.push(0x0f);
    fbody.push(0x0b);

    push_i32_const(&mut fbody, 2048);
    push_i32_load(&mut fbody, 8);
    push_local_set(&mut fbody, 6);

    // Poll future-incoming-response
    push_local_get(&mut fbody, 6);
    push_call(&mut fbody, imp_fsub);
    push_local_set(&mut fbody, 7);
    push_i32_const(&mut fbody, 2200);
    push_local_get(&mut fbody, 7);
    push_i32_store(&mut fbody, 0);
    push_i32_const(&mut fbody, 2200);
    push_i32_const(&mut fbody, 1);
    push_i32_const(&mut fbody, 2224);
    push_call(&mut fbody, imp_poll);
    push_local_get(&mut fbody, 7);
    push_call(&mut fbody, imp_pdrop);

    // future-incoming-response.get(fut, 2048):
    //   +0: option disc (1=Some)
    //   +8: outer result disc (0=Ok)
    //  +16: inner result disc (0=Ok(resp), 1=Err(error-code))
    //  +24: resp_handle (u32) OR error-code disc (u8)
    push_local_get(&mut fbody, 6);
    push_i32_const(&mut fbody, 2048);
    push_call(&mut fbody, imp_futget);

    // If inner result is Err (byte @ 16 != 0), return 1000 + err_disc(@24)
    push_i32_const(&mut fbody, 2048);
    push_i32_load8_u(&mut fbody, 16);
    fbody.extend_from_slice(&[0x04, 0x40]);
    push_i32_const(&mut fbody, 4096);
    push_i32_const(&mut fbody, 1000);
    push_i32_const(&mut fbody, 2048);
    push_i32_load8_u(&mut fbody, 24);
    fbody.push(0x6a);
    push_i32_store(&mut fbody, 0);
    push_i32_const(&mut fbody, 4096);
    push_i32_const(&mut fbody, 0);
    push_i32_store(&mut fbody, 4);
    push_i32_const(&mut fbody, 4096);
    push_i32_const(&mut fbody, 0);
    push_i32_store(&mut fbody, 8);
    push_i32_const(&mut fbody, 4096);
    push_i32_const(&mut fbody, 0);
    push_i32_store(&mut fbody, 12);
    push_i32_const(&mut fbody, 4096);
    fbody.push(0x0f);
    fbody.push(0x0b);

    push_i32_const(&mut fbody, 2048);
    push_i32_load(&mut fbody, 24);
    push_local_set(&mut fbody, 8);

    // status = incoming-response.status(resp)
    push_local_get(&mut fbody, 8);
    push_call(&mut fbody, imp_rstat);
    push_local_set(&mut fbody, 9);

    // consume -> body -> stream -> blocking-read(4096)
    push_local_get(&mut fbody, 8);
    push_i32_const(&mut fbody, 2048);
    push_call(&mut fbody, imp_rcons);
    push_i32_const(&mut fbody, 2048);
    push_i32_load(&mut fbody, 4);
    push_local_set(&mut fbody, 10);

    push_local_get(&mut fbody, 10);
    push_i32_const(&mut fbody, 2048);
    push_call(&mut fbody, imp_bstr);
    push_i32_const(&mut fbody, 2048);
    push_i32_load(&mut fbody, 4);
    push_local_set(&mut fbody, 11);

    push_local_get(&mut fbody, 11);
    push_i64_const(&mut fbody, 4096);
    push_i32_const(&mut fbody, 2048);
    push_call(&mut fbody, imp_bread);
    push_i32_const(&mut fbody, 2048);
    push_i32_load8_u(&mut fbody, 0);
    fbody.extend_from_slice(&[0x45, 0x04, 0x40]);
    push_i32_const(&mut fbody, 2048);
    push_i32_load(&mut fbody, 4);
    push_local_set(&mut fbody, 12);
    push_i32_const(&mut fbody, 2048);
    push_i32_load(&mut fbody, 8);
    push_local_set(&mut fbody, 13);
    fbody.push(0x0b);

    // Check trailers via incoming-body.finish -> future-trailers.get -> fields.get("x-trailer")
    push_local_get(&mut fbody, 10);
    push_call(&mut fbody, imp_bfin);
    push_local_set(&mut fbody, 14);
    push_local_get(&mut fbody, 14);
    push_i32_const(&mut fbody, 2048);
    push_call(&mut fbody, imp_trget);
    // If option<own<fields>> @ +24 == 1 (Some), call fields.get(handle@28, "x-trailer")
    push_i32_const(&mut fbody, 2048);
    push_i32_load8_u(&mut fbody, 24);
    fbody.extend_from_slice(&[0x04, 0x40]);
    push_i32_const(&mut fbody, 2048);
    push_i32_load(&mut fbody, 28);
    push_i32_const(&mut fbody, 220);
    push_i32_const(&mut fbody, 9);
    push_i32_const(&mut fbody, 2300);
    push_call(&mut fbody, imp_fget);
    push_i32_const(&mut fbody, 2300);
    push_i32_load(&mut fbody, 4); // list_len
    push_local_set(&mut fbody, 15);
    fbody.push(0x0b);

    // Store tuple<u32, u32, list<u8>> at 4096
    push_i32_const(&mut fbody, 4096);
    push_local_get(&mut fbody, 9);
    push_i32_store(&mut fbody, 0);
    push_i32_const(&mut fbody, 4096);
    push_local_get(&mut fbody, 15);
    push_i32_store(&mut fbody, 4);
    push_i32_const(&mut fbody, 4096);
    push_local_get(&mut fbody, 12);
    push_i32_store(&mut fbody, 8);
    push_i32_const(&mut fbody, 4096);
    push_local_get(&mut fbody, 13);
    push_i32_store(&mut fbody, 12);
    push_i32_const(&mut fbody, 4096);
    fbody.push(0x0b);

    let f_fetch = m.func(ty_fetch, &[(12, CORE_I32)], fbody);
    m.export_func("fetch", f_fetch);

    // test_crlf() -> u32: bit0 = fields.append("x-bad", "ok\r\nEvil: injected") returned Err(invalid-syntax=0)
    //                     bit1 = set-path-with-query("/bad\r\nHost: evil") returned Err (1)
    let mut cbody = Vec::new();
    // local 0 = fields, local 1 = req, local 2 = mask
    push_call(&mut cbody, imp_fnew);
    push_local_set(&mut cbody, 0);
    push_local_get(&mut cbody, 0);
    push_i32_const(&mut cbody, 100);
    push_i32_const(&mut cbody, 5);
    push_i32_const(&mut cbody, 120);
    push_i32_const(&mut cbody, 18);
    push_i32_const(&mut cbody, 2048);
    push_call(&mut cbody, imp_fapp);
    // Err == (byte@0 == 1) && (byte@1 == 0 invalid-syntax)
    push_i32_const(&mut cbody, 2048);
    push_i32_load8_u(&mut cbody, 0);
    push_i32_const(&mut cbody, 1);
    cbody.push(0x46);
    push_i32_const(&mut cbody, 2048);
    push_i32_load8_u(&mut cbody, 1);
    cbody.push(0x45); // == 0
    cbody.push(0x71);
    push_local_set(&mut cbody, 2);

    push_local_get(&mut cbody, 0);
    push_call(&mut cbody, imp_rnew);
    push_local_set(&mut cbody, 1);
    push_local_get(&mut cbody, 1);
    push_i32_const(&mut cbody, 1);
    push_i32_const(&mut cbody, 150);
    push_i32_const(&mut cbody, 16);
    push_call(&mut cbody, imp_rpath);
    push_i32_const(&mut cbody, 1);
    cbody.push(0x46); // == 1 (Err)
    push_i32_const(&mut cbody, 1);
    cbody.push(0x74);
    push_local_get(&mut cbody, 2);
    cbody.push(0x72);
    cbody.push(0x0b);
    let f_crlf = m.func(ty_void_i32, &[(3, CORE_I32)], cbody);
    m.export_func("test_crlf", f_crlf);

    let mut cb = CompBuilder::new();
    let empty_inst = cb.empty_instance_type();
    let poll_inst_ty = cb.instance_type_with_resources(&["pollable"]);
    let i_http = cb.import_interface(WASI_HTTP_TYPES, empty_inst);
    let i_out = cb.import_interface(WASI_HTTP_OUTGOING_HANDLER, empty_inst);
    let i_poll = cb.import_interface(WASI_IO_POLL, poll_inst_ty);
    let i_streams = cb.import_interface(WASI_IO_STREAMS, empty_inst);
    let poll_ty = cb.alias_instance_type(i_poll, "pollable");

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
    let c_fget = cb.lower_iface(i_http, "[method]fields.get", &opts);
    let c_rnew = cb.lower_iface(i_http, "[constructor]outgoing-request", &[]);
    let c_rscheme = cb.lower_iface(i_http, "[method]outgoing-request.set-scheme", &opts);
    let c_rauth = cb.lower_iface(i_http, "[method]outgoing-request.set-authority", &opts);
    let c_rpath = cb.lower_iface(
        i_http,
        "[method]outgoing-request.set-path-with-query",
        &opts,
    );
    let c_handle = cb.lower_iface(i_out, "handle", &opts);
    let c_fsub = cb.lower_iface(i_http, "[method]future-incoming-response.subscribe", &[]);
    let c_futget = cb.lower_iface(i_http, "[method]future-incoming-response.get", &opts);
    let c_rstat = cb.lower_iface(i_http, "[method]incoming-response.status", &[]);
    let c_rcons = cb.lower_iface(i_http, "[method]incoming-response.consume", &opts);
    let c_bstr = cb.lower_iface(i_http, "[method]incoming-body.stream", &opts);
    let c_bfin = cb.lower_iface(i_http, "[static]incoming-body.finish", &[]);
    let c_trget = cb.lower_iface(i_http, "[method]future-trailers.get", &opts);
    let c_poll = cb.lower_iface(i_poll, "poll", &opts);
    let c_pdrop = cb.canon_resource_drop(poll_ty);
    let c_bread = cb.lower_iface(i_streams, "[method]input-stream.blocking-read", &opts);

    let bag_env = cb.core_instance_from_exports(&[("memory", 0x02, mem)]);
    let bag_http = cb.core_instance_from_exports(&[
        ("fields-new", 0x00, c_fnew),
        ("fields-append", 0x00, c_fapp),
        ("fields-get", 0x00, c_fget),
        ("req-new", 0x00, c_rnew),
        ("req-set-scheme", 0x00, c_rscheme),
        ("req-set-authority", 0x00, c_rauth),
        ("req-set-path", 0x00, c_rpath),
        ("fut-sub", 0x00, c_fsub),
        ("fut-get", 0x00, c_futget),
        ("resp-status", 0x00, c_rstat),
        ("resp-consume", 0x00, c_rcons),
        ("body-stream", 0x00, c_bstr),
        ("body-finish", 0x00, c_bfin),
        ("trailers-get", 0x00, c_trget),
    ]);
    let bag_out = cb.core_instance_from_exports(&[("handle", 0x00, c_handle)]);
    let bag_poll =
        cb.core_instance_from_exports(&[("poll", 0x00, c_poll), ("drop-poll", 0x00, c_pdrop)]);
    let bag_streams = cb.core_instance_from_exports(&[("blocking-read", 0x00, c_bread)]);

    let cm_main = cb.core_module(&m.finish());
    let ci_main = cb.instantiate_core(
        cm_main,
        &[
            ("env", bag_env),
            ("http", bag_http),
            ("out", bag_out),
            ("poll", bag_poll),
            ("streams", bag_streams),
        ],
    );

    let list_u8 = cb.list_type(ValTypeEnc::Prim(COMP_U8));
    let tup_ret = cb.tuple_type(&[
        ValTypeEnc::Prim(COMP_U32),
        ValTypeEnc::Prim(COMP_U32),
        ValTypeEnc::Idx(list_u8),
    ]);
    let t_fetch = cb.func_type(
        &[
            ("authority", ValTypeEnc::Prim(COMP_STRING)),
            ("path", ValTypeEnc::Prim(COMP_STRING)),
        ],
        Some(ValTypeEnc::Idx(tup_ret)),
    );
    let t_u32 = cb.func_type(&[], Some(ValTypeEnc::Prim(COMP_U32)));

    let lf_fetch = cb.lift_core(ci_main, "fetch", &opts, t_fetch);
    let lf_crlf = cb.lift_core(ci_main, "test_crlf", &[], t_u32);
    cb.export_func("fetch", lf_fetch);
    cb.export_func("test-crlf", lf_crlf);
    cb.finish()
}

#[test]
fn wasi_http_incoming_outgoing_chunked_security_and_live_server() {
    let engine = Engine::new(&Config::new()).unwrap();

    // (A) Direct `run_wasi_http_incoming_handler` with real AOT handler component
    let handler_comp =
        NativeComponent::from_binary(&engine, &build_incoming_http_handler_component()).unwrap();
    {
        let mut linker: NativeComponentLinker<WasiHostCtx> = NativeComponentLinker::new(&engine);
        add_wasi_p2_to_linker(&mut linker, |s| s).unwrap();
        let mut store = Store::new(&engine, WasiHostCtxBuilder::new().build());
        let inst = linker.instantiate(&mut store, &handler_comp).unwrap();

        let resp = run_wasi_http_incoming_handler(
            &mut store,
            &inst,
            HttpRequest {
                method: "POST".to_owned(),
                scheme: "http".to_owned(),
                authority: "localhost:8080".to_owned(),
                path_with_query: "/echo?v=4".to_owned(),
                headers: vec![("x-client".to_owned(), b"test".to_vec())],
                body: b"payload-123".to_vec(),
            },
        )
        .unwrap();
        assert_eq!(resp.status, 201);
        assert!(
            resp.headers
                .iter()
                .any(|(k, v)| k.eq_ignore_ascii_case("x-handled") && v == b"aot")
        );
        assert_eq!(resp.body, b"/echo?v=4|payload-123");
    }

    // (B) Outgoing HTTP/1.1 handler against a live local loopback TcpListener server
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let srv_addr = listener.local_addr().unwrap();
    let authority = format!("127.0.0.1:{}", srv_addr.port());

    let srv_thread = thread::spawn(move || {
        // Serve 4 connections: /plain, /chunked, /smuggle, /allowlist
        for _ in 0..4 {
            let Ok((mut conn, _)) = listener.accept() else {
                break;
            };
            let mut req_buf = [0u8; 4096];
            let n = conn.read(&mut req_buf).unwrap_or(0);
            let req_text = String::from_utf8_lossy(&req_buf[..n]);
            let first_line = req_text.lines().next().unwrap_or("");
            assert!(
                req_text.to_ascii_lowercase().contains("x-req-test: wtime"),
                "missing outbound custom header in: {req_text}"
            );
            if first_line.contains(" /plain ") {
                let raw = b"HTTP/1.1 200 OK\r\nContent-Length: 11\r\nConnection: close\r\n\r\nhello-plain";
                conn.write_all(raw).unwrap();
            } else if first_line.contains(" /chunked ") {
                let mut raw = b"HTTP/1.1 202 Accepted\r\nTransfer-Encoding: chunked\r\nConnection: close\r\n\r\n".to_vec();
                let mut chunked = encode_http_chunked(b"chunked-body-ok");
                // Replace final `\r\n` after `0\r\n` with a trailer header + `\r\n`!
                chunked.truncate(chunked.len() - 2);
                chunked.extend_from_slice(b"x-trailer: verified\r\n\r\n");
                raw.extend_from_slice(&chunked);
                conn.write_all(&raw).unwrap();
            } else if first_line.contains(" /smuggle ") {
                // Conflicting Content-Length AND Transfer-Encoding MUST be rejected!
                let raw = b"HTTP/1.1 200 OK\r\nContent-Length: 5\r\nTransfer-Encoding: chunked\r\n\r\n0\r\n\r\n";
                conn.write_all(raw).unwrap();
            } else {
                let raw =
                    b"HTTP/1.1 200 OK\r\nContent-Length: 7\r\nConnection: close\r\n\r\nallowed";
                conn.write_all(raw).unwrap();
            }
        }
    });

    let client_comp =
        NativeComponent::from_binary(&engine, &build_outgoing_http_client_component()).unwrap();

    // (B1) Default-deny policy rejects outbound HTTP with HTTP-request-denied (15 -> 1015) + CRLF check!
    {
        let mut linker: NativeComponentLinker<WasiHostCtx> = NativeComponentLinker::new(&engine);
        add_wasi_p2_to_linker(&mut linker, |s| s).unwrap();
        let mut store = Store::new(&engine, WasiHostCtxBuilder::new().build());
        let inst = linker.instantiate(&mut store, &client_comp).unwrap();

        let crlf: TypedComponentFunc<(), u32> = inst.get_typed_func(&store, "test-crlf").unwrap();
        assert_eq!(crlf.call(&mut store, ()).unwrap(), 0b11);

        let fetch: TypedComponentFunc<(&str, &str), (u32, u32, Vec<u8>)> =
            inst.get_typed_func(&store, "fetch").unwrap();
        let (code, _, _) = fetch
            .call(&mut store, (authority.as_str(), "/plain"))
            .unwrap();
        assert_eq!(code, 1015); // 1000 + HTTP-request-denied(15)
    }

    // (B2) AllowLoopbackOnly succeeds for /plain, /chunked (with trailer!), rejects /smuggle (HTTP-protocol-error=32 -> 1032)
    {
        let mut linker: NativeComponentLinker<WasiHostCtx> = NativeComponentLinker::new(&engine);
        let cfg = WasiP2Config::new().with_net_policy(WasiNetPolicy::AllowLoopbackOnly);
        add_wasi_p2_with_config_to_linker(&mut linker, cfg, |s| s).unwrap();
        let mut store = Store::new(&engine, WasiHostCtxBuilder::new().build());
        let inst = linker.instantiate(&mut store, &client_comp).unwrap();

        let fetch: TypedComponentFunc<(&str, &str), (u32, u32, Vec<u8>)> =
            inst.get_typed_func(&store, "fetch").unwrap();

        let (st, tr, body) = fetch
            .call(&mut store, (authority.as_str(), "/plain"))
            .unwrap();
        assert_eq!(st, 200);
        assert_eq!(tr, 0);
        assert_eq!(body, b"hello-plain");

        let (st, tr, body) = fetch
            .call(&mut store, (authority.as_str(), "/chunked"))
            .unwrap();
        assert_eq!(st, 202);
        assert_eq!(tr, 1); // trailer `x-trailer: verified` parsed & exposed via future-trailers!
        assert_eq!(body, b"chunked-body-ok");

        let (st, _, _) = fetch
            .call(&mut store, (authority.as_str(), "/smuggle"))
            .unwrap();
        assert_eq!(st, 1035); // 1000 + HTTP-protocol-error(35) in published wasi:http@0.2.0
    }

    // (B3) AllowList enforces exact host+port matching
    {
        let mut linker: NativeComponentLinker<WasiHostCtx> = NativeComponentLinker::new(&engine);
        let cfg = WasiP2Config::new().with_net_policy(WasiNetPolicy::AllowList(vec![(
            "127.0.0.1".to_owned(),
            Some(srv_addr.port()),
        )]));
        add_wasi_p2_with_config_to_linker(&mut linker, cfg, |s| s).unwrap();
        let mut store = Store::new(&engine, WasiHostCtxBuilder::new().build());
        let inst = linker.instantiate(&mut store, &client_comp).unwrap();

        let fetch: TypedComponentFunc<(&str, &str), (u32, u32, Vec<u8>)> =
            inst.get_typed_func(&store, "fetch").unwrap();
        let wrong_port = format!("127.0.0.1:{}", srv_addr.port().wrapping_add(1));
        let (denied, _, _) = fetch.call(&mut store, (wrong_port.as_str(), "/x")).unwrap();
        assert_eq!(denied, 1015);
        let (ok, _, body) = fetch
            .call(&mut store, (authority.as_str(), "/allowlist"))
            .unwrap();
        assert_eq!(ok, 200);
        assert_eq!(body, b"allowed");
    }

    srv_thread.join().unwrap();

    // (C) Live `serve_wasi_http` handling real TCP HTTP/1.1 GET, POST, and malformed 400!
    let live_listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let live_addr = live_listener.local_addr().unwrap();
    let server_engine = engine.clone();
    let server_comp = handler_comp;
    let server_handle = thread::spawn(move || {
        let cfg = HttpServerConfig {
            max_requests: Some(3),
            ..HttpServerConfig::default()
        };
        serve_wasi_http(&server_engine, &server_comp, live_listener, cfg, || {
            WasiHostCtxBuilder::new().build()
        })
        .unwrap();
    });

    let send_raw = |req: &[u8]| -> String {
        let mut stream = TcpStream::connect(live_addr).unwrap();
        stream.write_all(req).unwrap();
        let mut resp = String::new();
        stream.read_to_string(&mut resp).unwrap();
        resp
    };

    let r1 = send_raw(b"GET /live-get HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n");
    assert!(r1.starts_with("HTTP/1.1 201 Created\r\n"), "got: {r1}");
    assert!(r1.contains("x-handled: aot\r\n"), "got: {r1}");
    assert!(r1.ends_with("\r\n\r\n/live-get|"), "got: {r1}");

    let r2 = send_raw(
        b"POST /live-post HTTP/1.1\r\nHost: localhost\r\nContent-Length: 9\r\nConnection: close\r\n\r\nbody-live",
    );
    assert!(r2.starts_with("HTTP/1.1 201 Created\r\n"), "got: {r2}");
    assert!(r2.ends_with("\r\n\r\n/live-post|body-live"), "got: {r2}");

    // Malformed HTTP/1.1 smuggling request -> 400 Bad Request
    let r3 = send_raw(
        b"POST /bad HTTP/1.1\r\nHost: localhost\r\nContent-Length: 4\r\nTransfer-Encoding: chunked\r\n\r\n0\r\n\r\n",
    );
    assert!(r3.starts_with("HTTP/1.1 400 Bad Request\r\n"), "got: {r3}");

    server_handle.join().unwrap();
}

// =============================================================================
// 4. Cooperative Single-Thread Async Execution & Async WASI P2 Reactor
// =============================================================================

/// Builds a real AOT WASI P2 command component (`wasi:cli/run@0.2.0`) that:
/// 1. Subscribes to a `delay_ns` monotonic clock timer and waits via `wasi:io/poll::poll`.
/// 2. Sends an outbound HTTP GET to `authority` (`/slow`) via `wasi:http/outgoing-handler::handle`,
///    waits for the `future-incoming-response.subscribe()` pollable via `wasi:io/poll::poll`,
///    reads the response body, writes it to `wasi:cli/stdout`, and drops ALL handles cleanly!
fn build_async_wasi_command_component(authority: &str, delay_ns: i64) -> Vec<u8> {
    let mut m = CoreMod::new();
    m.import_memory("env", "memory", 4);
    m.data(100, authority.as_bytes());
    let auth_len = authority.len() as i32;
    m.data(200, b"/slow");

    let ty_void_i32 = m.ty(&[], &[CORE_I32]);
    let ty_i64_i32 = m.ty(&[CORE_I64], &[CORE_I32]);
    let ty_i32_i32 = m.ty(&[CORE_I32], &[CORE_I32]);
    let ty_i32_void = m.ty(&[CORE_I32], &[]);
    let ty_i32_i32_void = m.ty(&[CORE_I32, CORE_I32], &[]);
    let ty_set_scheme = m.ty(
        &[CORE_I32, CORE_I32, CORE_I32, CORE_I32, CORE_I32],
        &[CORE_I32],
    );
    let ty_set_opt_str = m.ty(&[CORE_I32, CORE_I32, CORE_I32, CORE_I32], &[CORE_I32]);
    let ty_handle = m.ty(&[CORE_I32, CORE_I32, CORE_I32, CORE_I32], &[]);
    let ty_poll = m.ty(&[CORE_I32, CORE_I32, CORE_I32], &[]);
    let ty_read = m.ty(&[CORE_I32, CORE_I64, CORE_I32], &[]);
    let ty_write = m.ty(&[CORE_I32, CORE_I32, CORE_I32, CORE_I32], &[]);

    let imp_sub_dur = m.import_func("clock", "subscribe-duration", ty_i64_i32);
    let imp_poll = m.import_func("poll", "poll", ty_poll);
    let imp_pdrop = m.import_func("poll", "drop-poll", ty_i32_void);
    let imp_fnew = m.import_func("http", "fields-new", ty_void_i32);
    let imp_rnew = m.import_func("http", "req-new", ty_i32_i32);
    let imp_rscheme = m.import_func("http", "req-set-scheme", ty_set_scheme);
    let imp_rauth = m.import_func("http", "req-set-authority", ty_set_opt_str);
    let imp_rpath = m.import_func("http", "req-set-path", ty_set_opt_str);
    let imp_handle = m.import_func("out", "handle", ty_handle);
    let imp_fsub = m.import_func("http", "fut-sub", ty_i32_i32);
    let imp_futget = m.import_func("http", "fut-get", ty_i32_i32_void);
    let imp_rcons = m.import_func("http", "resp-consume", ty_i32_i32_void);
    let imp_bstr = m.import_func("http", "body-stream", ty_i32_i32_void);
    let imp_fut_drop = m.import_func("http", "drop-fut", ty_i32_void);
    let imp_resp_drop = m.import_func("http", "drop-resp", ty_i32_void);
    let imp_body_drop = m.import_func("http", "drop-body", ty_i32_void);
    let imp_in_drop = m.import_func("streams", "drop-in", ty_i32_void);
    let imp_out_drop = m.import_func("streams", "drop-out", ty_i32_void);
    let imp_bread = m.import_func("streams", "blocking-read", ty_read);
    let imp_bwrite = m.import_func("streams", "blocking-write", ty_write);
    let imp_stdout = m.import_func("stdout", "get-stdout", ty_void_i32);

    // run() -> result<_, _> (0 = Ok)
    // locals: 0=poll, 1=fields, 2=req, 3=fut, 4=resp, 5=body, 6=in_str, 7=bptr, 8=blen, 9=stdout
    let mut body = Vec::new();

    // Step 1: Cooperative monotonic timer sleep via wasi:io/poll::poll!
    push_i64_const(&mut body, delay_ns);
    push_call(&mut body, imp_sub_dur);
    push_local_set(&mut body, 0);
    push_i32_const(&mut body, 2200);
    push_local_get(&mut body, 0);
    push_i32_store(&mut body, 0);
    push_i32_const(&mut body, 2200);
    push_i32_const(&mut body, 1);
    push_i32_const(&mut body, 2224);
    push_call(&mut body, imp_poll);
    push_local_get(&mut body, 0);
    push_call(&mut body, imp_pdrop);

    // Step 2: Cooperative outbound HTTP GET via wasi:http/outgoing-handler + wasi:io/poll!
    push_call(&mut body, imp_fnew);
    push_local_set(&mut body, 1);
    push_local_get(&mut body, 1);
    push_call(&mut body, imp_rnew);
    push_local_set(&mut body, 2);

    push_local_get(&mut body, 2);
    push_i32_const(&mut body, 1);
    push_i32_const(&mut body, 0);
    push_i32_const(&mut body, 0);
    push_i32_const(&mut body, 0);
    push_call(&mut body, imp_rscheme);
    body.push(0x1a);

    push_local_get(&mut body, 2);
    push_i32_const(&mut body, 1);
    push_i32_const(&mut body, 100);
    push_i32_const(&mut body, auth_len);
    push_call(&mut body, imp_rauth);
    body.push(0x1a);

    push_local_get(&mut body, 2);
    push_i32_const(&mut body, 1);
    push_i32_const(&mut body, 200);
    push_i32_const(&mut body, 5);
    push_call(&mut body, imp_rpath);
    body.push(0x1a);

    push_local_get(&mut body, 2);
    push_i32_const(&mut body, 0);
    push_i32_const(&mut body, 0);
    push_i32_const(&mut body, 2048);
    push_call(&mut body, imp_handle);
    push_i32_const(&mut body, 2048);
    push_i32_load(&mut body, 8);
    push_local_set(&mut body, 3);

    push_local_get(&mut body, 3);
    push_call(&mut body, imp_fsub);
    push_local_set(&mut body, 0);
    push_i32_const(&mut body, 2200);
    push_local_get(&mut body, 0);
    push_i32_store(&mut body, 0);
    push_i32_const(&mut body, 2200);
    push_i32_const(&mut body, 1);
    push_i32_const(&mut body, 2224);
    push_call(&mut body, imp_poll);
    push_local_get(&mut body, 0);
    push_call(&mut body, imp_pdrop);

    push_local_get(&mut body, 3);
    push_i32_const(&mut body, 2048);
    push_call(&mut body, imp_futget);
    push_i32_const(&mut body, 2048);
    push_i32_load(&mut body, 24);
    push_local_set(&mut body, 4);

    push_local_get(&mut body, 4);
    push_i32_const(&mut body, 2048);
    push_call(&mut body, imp_rcons);
    push_i32_const(&mut body, 2048);
    push_i32_load(&mut body, 4);
    push_local_set(&mut body, 5);

    push_local_get(&mut body, 5);
    push_i32_const(&mut body, 2048);
    push_call(&mut body, imp_bstr);
    push_i32_const(&mut body, 2048);
    push_i32_load(&mut body, 4);
    push_local_set(&mut body, 6);

    push_local_get(&mut body, 6);
    push_i64_const(&mut body, 256);
    push_i32_const(&mut body, 2048);
    push_call(&mut body, imp_bread);
    push_i32_const(&mut body, 2048);
    push_i32_load(&mut body, 4);
    push_local_set(&mut body, 7);
    push_i32_const(&mut body, 2048);
    push_i32_load(&mut body, 8);
    push_local_set(&mut body, 8);

    // Write body to stdout
    push_call(&mut body, imp_stdout);
    push_local_set(&mut body, 9);
    push_local_get(&mut body, 9);
    push_local_get(&mut body, 7);
    push_local_get(&mut body, 8);
    push_i32_const(&mut body, 2048);
    push_call(&mut body, imp_bwrite);

    // Drop every remaining resource handle cleanly so we can assert zero leaked handles!
    push_local_get(&mut body, 9);
    push_call(&mut body, imp_out_drop);
    push_local_get(&mut body, 6);
    push_call(&mut body, imp_in_drop);
    push_local_get(&mut body, 5);
    push_call(&mut body, imp_body_drop);
    push_local_get(&mut body, 4);
    push_call(&mut body, imp_resp_drop);
    push_local_get(&mut body, 3);
    push_call(&mut body, imp_fut_drop);

    push_i32_const(&mut body, 0); // Ok(())
    body.push(0x0b);

    let f_run = m.func(ty_void_i32, &[(10, CORE_I32)], body);
    m.export_func("run", f_run);

    let mut cb = CompBuilder::new();
    let empty_inst = cb.empty_instance_type();
    let poll_inst_ty = cb.instance_type_with_resources(&["pollable"]);
    let streams_inst_ty = cb.instance_type_with_resources(&["input-stream", "output-stream"]);
    let http_inst_ty = cb.instance_type_with_resources(&[
        "future-incoming-response",
        "incoming-response",
        "incoming-body",
    ]);
    let i_clock = cb.import_interface(WASI_CLOCKS_MONOTONIC, empty_inst);
    let i_poll = cb.import_interface(WASI_IO_POLL, poll_inst_ty);
    let i_streams = cb.import_interface(WASI_IO_STREAMS, streams_inst_ty);
    let i_stdout = cb.import_interface(WASI_CLI_STDOUT, empty_inst);
    let i_http = cb.import_interface(WASI_HTTP_TYPES, http_inst_ty);
    let i_out = cb.import_interface(WASI_HTTP_OUTGOING_HANDLER, empty_inst);

    let poll_ty = cb.alias_instance_type(i_poll, "pollable");
    let in_str_ty = cb.alias_instance_type(i_streams, "input-stream");
    let out_str_ty = cb.alias_instance_type(i_streams, "output-stream");
    let fut_ty = cb.alias_instance_type(i_http, "future-incoming-response");
    let resp_ty = cb.alias_instance_type(i_http, "incoming-response");
    let body_ty = cb.alias_instance_type(i_http, "incoming-body");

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

    let c_sub_dur = cb.lower_iface(i_clock, "subscribe-duration", &[]);
    let c_poll = cb.lower_iface(i_poll, "poll", &opts);
    let c_pdrop = cb.canon_resource_drop(poll_ty);
    let c_fnew = cb.lower_iface(i_http, "[constructor]fields", &[]);
    let c_rnew = cb.lower_iface(i_http, "[constructor]outgoing-request", &[]);
    let c_rscheme = cb.lower_iface(i_http, "[method]outgoing-request.set-scheme", &opts);
    let c_rauth = cb.lower_iface(i_http, "[method]outgoing-request.set-authority", &opts);
    let c_rpath = cb.lower_iface(
        i_http,
        "[method]outgoing-request.set-path-with-query",
        &opts,
    );
    let c_handle = cb.lower_iface(i_out, "handle", &opts);
    let c_fsub = cb.lower_iface(i_http, "[method]future-incoming-response.subscribe", &[]);
    let c_futget = cb.lower_iface(i_http, "[method]future-incoming-response.get", &opts);
    let c_rcons = cb.lower_iface(i_http, "[method]incoming-response.consume", &opts);
    let c_bstr = cb.lower_iface(i_http, "[method]incoming-body.stream", &opts);
    let c_fut_drop = cb.canon_resource_drop(fut_ty);
    let c_resp_drop = cb.canon_resource_drop(resp_ty);
    let c_body_drop = cb.canon_resource_drop(body_ty);
    let c_in_drop = cb.canon_resource_drop(in_str_ty);
    let c_out_drop = cb.canon_resource_drop(out_str_ty);
    let c_bread = cb.lower_iface(i_streams, "[method]input-stream.blocking-read", &opts);
    let c_bwrite = cb.lower_iface(
        i_streams,
        "[method]output-stream.blocking-write-and-flush",
        &opts,
    );
    let c_stdout = cb.lower_iface(i_stdout, "get-stdout", &[]);

    let bag_env = cb.core_instance_from_exports(&[("memory", 0x02, mem)]);
    let bag_clock = cb.core_instance_from_exports(&[("subscribe-duration", 0x00, c_sub_dur)]);
    let bag_poll =
        cb.core_instance_from_exports(&[("poll", 0x00, c_poll), ("drop-poll", 0x00, c_pdrop)]);
    let bag_http = cb.core_instance_from_exports(&[
        ("fields-new", 0x00, c_fnew),
        ("req-new", 0x00, c_rnew),
        ("req-set-scheme", 0x00, c_rscheme),
        ("req-set-authority", 0x00, c_rauth),
        ("req-set-path", 0x00, c_rpath),
        ("fut-sub", 0x00, c_fsub),
        ("fut-get", 0x00, c_futget),
        ("resp-consume", 0x00, c_rcons),
        ("body-stream", 0x00, c_bstr),
        ("drop-fut", 0x00, c_fut_drop),
        ("drop-resp", 0x00, c_resp_drop),
        ("drop-body", 0x00, c_body_drop),
    ]);
    let bag_out = cb.core_instance_from_exports(&[("handle", 0x00, c_handle)]);
    let bag_streams = cb.core_instance_from_exports(&[
        ("blocking-read", 0x00, c_bread),
        ("blocking-write", 0x00, c_bwrite),
        ("drop-in", 0x00, c_in_drop),
        ("drop-out", 0x00, c_out_drop),
    ]);
    let bag_stdout = cb.core_instance_from_exports(&[("get-stdout", 0x00, c_stdout)]);

    let cm_main = cb.core_module(&m.finish());
    let ci_main = cb.instantiate_core(
        cm_main,
        &[
            ("env", bag_env),
            ("clock", bag_clock),
            ("poll", bag_poll),
            ("http", bag_http),
            ("out", bag_out),
            ("streams", bag_streams),
            ("stdout", bag_stdout),
        ],
    );
    let unit_res = cb.result_type(None, None);
    let t_run = cb.func_type(&[], Some(ValTypeEnc::Idx(unit_res)));
    let lf_run = cb.lift_core(ci_main, "run", &[], t_run);
    let run_inst = cb.instance_from_exports(&[("run", 0x01, lf_run)]);
    cb.export_interface(WASI_CLI_RUN, run_inst);
    cb.finish()
}

#[test]
fn async_component_runtime_interleaves_four_concurrent_wasi_p2_components_single_thread() {
    let engine = Engine::new(&Config::new()).unwrap();

    // Spawn a local loopback HTTP server that serves 4 concurrent connections simultaneously,
    // sleeping 80ms per connection before replying so sequential execution of 4 components
    // (each doing 80ms timer + 80ms HTTP = 160ms) would take >= 640ms, while single-thread
    // cooperative interleaving completes in ~160-240ms!
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let srv_addr = listener.local_addr().unwrap();
    let authority = format!("127.0.0.1:{}", srv_addr.port());
    let inflight_now = Arc::new(AtomicUsize::new(0));
    let peak_concurrent = Arc::new(AtomicUsize::new(0));
    let inflight_srv = Arc::clone(&inflight_now);
    let peak_srv = Arc::clone(&peak_concurrent);

    let srv_thread = thread::spawn(move || {
        let mut workers = Vec::new();
        for idx in 0..4usize {
            let (mut conn, _) = listener.accept().unwrap();
            let inflight = Arc::clone(&inflight_srv);
            let peak = Arc::clone(&peak_srv);
            workers.push(thread::spawn(move || {
                let cur = inflight.fetch_add(1, Ordering::AcqRel) + 1;
                peak.fetch_max(cur, Ordering::AcqRel);
                let mut buf = [0u8; 2048];
                let _ = conn.read(&mut buf);
                thread::sleep(Duration::from_millis(80));
                let payload = format!("async-ok-{idx}");
                let resp = format!(
                    "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{payload}",
                    payload.len()
                );
                conn.write_all(resp.as_bytes()).unwrap();
                inflight.fetch_sub(1, Ordering::AcqRel);
            }));
        }
        for w in workers {
            w.join().unwrap();
        }
    });

    let comp = NativeComponent::from_binary(
        &engine,
        &build_async_wasi_command_component(&authority, 80_000_000),
    )
    .unwrap();

    let mut linker: NativeComponentLinker<WasiHostCtx> = NativeComponentLinker::new(&engine);
    let cfg = WasiP2Config::new().with_net_policy(WasiNetPolicy::AllowLoopbackOnly);
    add_wasi_p2_with_config_async_to_linker(&mut linker, cfg, |s| s).unwrap();

    // Instantiate 4 independent component stores & instances on the current single OS thread.
    let mut stores: Vec<Store<WasiHostCtx>> = (0..4)
        .map(|_| Store::new(&engine, WasiHostCtxBuilder::new().build()))
        .collect();
    let instances: Vec<_> = stores
        .iter_mut()
        .map(|s| linker.instantiate(s, &comp).unwrap())
        .collect();

    // Split mutable store borrows so all 4 futures live concurrently on ONE OS thread!
    let [s0, s1, s2, s3] = stores.as_mut_slice() else {
        unreachable!()
    };
    let caller_thread = thread::current().id();
    let start = Instant::now();
    let rt = AsyncComponentRuntime::new();
    let outcomes = rt.run_concurrent(vec![
        Box::pin(run_wasi_p2_command_async(s0, &instances[0], |ctx| ctx)),
        Box::pin(run_wasi_p2_command_async(s1, &instances[1], |ctx| ctx)),
        Box::pin(run_wasi_p2_command_async(s2, &instances[2], |ctx| ctx)),
        Box::pin(run_wasi_p2_command_async(s3, &instances[3], |ctx| ctx)),
    ]);
    let elapsed = start.elapsed();
    assert_eq!(thread::current().id(), caller_thread);

    srv_thread.join().unwrap();

    // Verify all 4 succeeded cleanly and captured valid HTTP response bodies on stdout.
    let mut seen = Vec::new();
    for (i, res) in outcomes.into_iter().enumerate() {
        assert_eq!(res.unwrap(), 0, "component {i} failed");
        let stdout = stores[i].data().stdout_string();
        assert!(
            stdout.starts_with("async-ok-"),
            "unexpected stdout: {stdout}"
        );
        seen.push(stdout);
        // Zero leaked resource handles in every instance's resource table!
        assert_eq!(
            instances[i].resources().lock().unwrap().live_count(),
            0,
            "component {i} leaked resource handles"
        );
    }
    seen.sort();
    assert_eq!(
        seen,
        vec!["async-ok-0", "async-ok-1", "async-ok-2", "async-ok-3"]
    );

    // Proof of true single-thread cooperative interleaving:
    // 1. Server observed >= 2 concurrent in-flight HTTP requests from our SINGLE OS thread!
    assert!(
        peak_concurrent.load(Ordering::Acquire) >= 2,
        "expected concurrent in-flight HTTP requests from single thread, saw peak {}",
        peak_concurrent.load(Ordering::Acquire)
    );
    // 2. Total wall time well below sequential 4 * 160ms = 640ms (allow generous CI headroom < 520ms).
    assert!(
        elapsed < Duration::from_millis(520),
        "expected cooperative ~1x latency (< 520ms vs 640ms sequential), elapsed = {elapsed:?}"
    );
}

#[test]
fn typed_component_func_call_async_with_async_host_import() {
    use std::future::Future;
    use std::pin::Pin;
    use std::task::{Context, Poll};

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

    let engine = Engine::new(&Config::new()).unwrap();

    // Core module importing `host::async_inc(u32) -> u32`, calling it twice, and adding the results!
    let mut m = CoreMod::new();
    let ty_i32_i32 = m.ty(&[CORE_I32], &[CORE_I32]);
    let imp_inc = m.import_func("host", "async_inc", ty_i32_i32);
    let mut body = Vec::new();
    push_local_get(&mut body, 0);
    push_call(&mut body, imp_inc);
    push_call(&mut body, imp_inc);
    body.push(0x0b);
    let f_run = m.func(ty_i32_i32, &[], body);
    m.export_func("double_inc", f_run);

    let mut cb = CompBuilder::new();
    let t_u32_u32 = cb.func_type(
        &[("x", ValTypeEnc::Prim(COMP_U32))],
        Some(ValTypeEnc::Prim(COMP_U32)),
    );
    let fn_imp = cb.import_func("async-inc", t_u32_u32);
    let low_imp = cb.canon_lower(fn_imp, &[]);
    let bag_host = cb.core_instance_from_exports(&[("async_inc", 0x00, low_imp)]);
    let cm = cb.core_module(&m.finish());
    let ci = cb.instantiate_core(cm, &[("host", bag_host)]);
    let lf = cb.lift_core(ci, "double_inc", &[], t_u32_u32);
    cb.export_func("double-inc", lf);

    let comp = NativeComponent::from_binary(&engine, &cb.finish()).unwrap();
    let mut linker: NativeComponentLinker<()> = NativeComponentLinker::new(&engine);
    linker
        .func_async(
            "async-inc",
            ComponentFuncType::new(vec![("x".into(), ValType::U32)], Some(ValType::U32)),
            |ctx, args| {
                let x = match args.first() {
                    Some(ComponentVal::U32(v)) => *v,
                    _ => 0,
                };
                Box::pin(async move {
                    let y = YieldOnce {
                        yielded: false,
                        value: x + 10,
                    }
                    .await;
                    Ok((ctx, Some(ComponentVal::U32(y))))
                })
            },
        )
        .unwrap();

    let mut store = Store::new(&engine, ());
    let inst = linker.instantiate(&mut store, &comp).unwrap();
    let f: TypedComponentFunc<u32, u32> = inst.get_typed_func(&store, "double-inc").unwrap();
    let rt = AsyncComponentRuntime::new();
    let result = rt.block_on(f.call_async(&mut store, 22)).unwrap();
    assert_eq!(result, 42);
}
