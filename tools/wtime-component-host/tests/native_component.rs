//! End-to-end integration and security tests for `wtime-component-host` and `wtime-run`.
//!
//! Exercises:
//! - Native AOT Canonical ABI lifting/lowering across primitives, UTF-8/UTF-16/Latin-1+UTF-16
//!   strings, lists, records, tuples, flags, enums, variants, options, results, spilled >16
//!   params, multi-field spilled results, `cabi_realloc`, `post-return`, and nested composition.
//! - `own<R>`/`borrow<R>` resource lifecycle, `num_lends`, native AOT guest destructors, and
//!   lock-free deferred reentrant host destructors (zero deadlock).
//! - Security invariants: `memory64` canonical rejection, overflowing/unaligned pointer traps,
//!   RAII `OwnedFdGuard` fd cleanup on `ResourceTable` capacity exhaustion, preopen rollback, and
//!   OS handle-relative `openat2`/`RESOLVE_BENEATH` escape rejection.
//! - Full WASI Preview 2 (`0.2.0`) component execution backed by `wtime-wasi-host`.
//! - Unified `wtime-run` CLI auto-detecting and natively executing both Core WASI Preview 1 and
//!   Component Model WASI Preview 2 `.wasm` binaries.

use std::collections::BTreeSet;
use std::fs;
use std::path::PathBuf;
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use wtime_aot_host::{Config, Engine, Memory, MemoryType, Store, Trap};
use wtime_component_host::canon::{self, NativeCanonOptions, load_from_memory, store_to_memory};
use wtime_component_host::{
    BinaryKind, COMPONENT_HEADER, CORE_WASM_HEADER, CallBorrowScope, ComponentErrorKind,
    ComponentFuncType, ComponentLimits, ComponentType, ComponentVal, DirPerms, FilePerms,
    NativeComponent, NativeComponentLinker, NativeResourceDestructor, ResourceTable,
    StringEncoding, ValType, VariantCase, WASI_CLI_ENVIRONMENT, WASI_CLI_EXIT, WASI_CLI_RUN,
    WASI_CLI_STDERR, WASI_CLI_STDIN, WASI_CLI_STDOUT, WASI_CLOCKS_MONOTONIC, WASI_CLOCKS_WALL,
    WASI_FILESYSTEM_PREOPENS, WASI_FILESYSTEM_TYPES, WASI_IO_POLL, WASI_IO_STREAMS, WASI_RANDOM,
    WasiExit, WasiHostCtx, WasiHostCtxBuilder, add_wasi_p2_to_linker, component_error_kind,
    detect_binary_kind, run_wasi_p2_command,
};

// =============================================================================
// Programmatic Core WebAssembly & Component Binary Builders (Zero External Deps)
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
const COMP_S32: u8 = 0x7a;
const COMP_U32: u8 = 0x79;
const COMP_S64: u8 = 0x78;
const COMP_U64: u8 = 0x77;
const COMP_F32: u8 = 0x76;
const COMP_F64: u8 = 0x75;
const COMP_CHAR: u8 = 0x74;
const COMP_STRING: u8 = 0x73;

type LocalRun = (u32, u8);
type CoreFuncDef = (u32, Vec<LocalRun>, Vec<u8>);

#[derive(Default)]
struct CoreMod {
    types: Vec<(Vec<u8>, Vec<u8>)>,
    imports: Vec<(String, String, u8, u32)>,
    funcs: Vec<CoreFuncDef>,
    has_memory: Option<u32>,
    has_memory64: Option<u32>,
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
            .filter(|(_, _, k, _)| *k == 0x00)
            .count() as u32;
        self.imports
            .push((module.to_owned(), name.to_owned(), 0x00, type_idx));
        idx
    }

    fn func(&mut self, type_idx: u32, locals: &[(u32, u8)], body: Vec<u8>) -> u32 {
        let imported = self
            .imports
            .iter()
            .filter(|(_, _, k, _)| *k == 0x00)
            .count() as u32;
        let idx = imported + self.funcs.len() as u32;
        self.funcs.push((type_idx, locals.to_vec(), body));
        idx
    }

    fn memory(&mut self, pages: u32) {
        self.has_memory = Some(pages);
    }

    fn memory64(&mut self, pages: u32) {
        self.has_memory64 = Some(pages);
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
            for (m, n, k, idx) in &self.imports {
                push_str(&mut s, m);
                push_str(&mut s, n);
                s.push(*k);
                push_leb_u32(&mut s, *idx);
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
        if let Some(pages) = self.has_memory64 {
            let mut s = Vec::new();
            push_leb_u32(&mut s, 1);
            s.push(0x04); // memory64, no max
            push_leb_u32(&mut s, pages);
            push_section(&mut out, 5, &s);
        } else if let Some(pages) = self.has_memory {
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

/// Minimal Component Model binary builder for integration tests.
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
            s.push(0x00); // plain kebab name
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

    fn record_type(&mut self, fields: &[(&str, ValTypeEnc)]) -> u32 {
        let mut b = vec![0x72];
        push_leb_u32(&mut b, fields.len() as u32);
        for (n, t) in fields {
            push_str(&mut b, n);
            t.encode(&mut b);
        }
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

    fn flags_type(&mut self, labels: &[&str]) -> u32 {
        let mut b = vec![0x6e];
        push_leb_u32(&mut b, labels.len() as u32);
        for l in labels {
            push_str(&mut b, l);
        }
        self.raw_type(&b)
    }

    fn enum_type(&mut self, cases: &[&str]) -> u32 {
        let mut b = vec![0x6d];
        push_leb_u32(&mut b, cases.len() as u32);
        for c in cases {
            push_str(&mut b, c);
        }
        self.raw_type(&b)
    }

    fn variant_type(&mut self, cases: &[(&str, Option<ValTypeEnc>)]) -> u32 {
        let mut b = vec![0x71];
        push_leb_u32(&mut b, cases.len() as u32);
        for (n, ty) in cases {
            push_str(&mut b, n);
            match ty {
                Some(t) => {
                    b.push(0x01);
                    t.encode(&mut b);
                }
                None => b.push(0x00),
            }
            b.push(0x00);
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

    fn resource_type(&mut self, dtor: Option<u32>) -> u32 {
        let mut b = vec![0x3f, 0x7f];
        match dtor {
            None => b.push(0x00),
            Some(f) => {
                b.push(0x01);
                push_leb_u32(&mut b, f);
            }
        }
        self.raw_type(&b)
    }

    fn own_type(&mut self, res_type_idx: u32) -> u32 {
        let mut b = vec![0x69];
        push_leb_u32(&mut b, res_type_idx);
        self.raw_type(&b)
    }

    fn borrow_type(&mut self, res_type_idx: u32) -> u32 {
        let mut b = vec![0x68];
        push_leb_u32(&mut b, res_type_idx);
        self.raw_type(&b)
    }

    fn instance_type(&mut self, decls: &[Vec<u8>]) -> u32 {
        let mut b = vec![0x42];
        push_leb_u32(&mut b, decls.len() as u32);
        for d in decls {
            b.extend_from_slice(d);
        }
        self.raw_type(&b)
    }

    fn empty_instance_type(&mut self) -> u32 {
        self.instance_type(&[])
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

    fn canon_resource_new(&mut self, res_ty: u32) -> u32 {
        let mut s = Vec::new();
        push_leb_u32(&mut s, 1);
        s.push(0x02);
        push_leb_u32(&mut s, res_ty);
        push_section(&mut self.bytes, 8, &s);
        let idx = self.core_funcs;
        self.core_funcs += 1;
        idx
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

    fn canon_resource_rep(&mut self, res_ty: u32) -> u32 {
        let mut s = Vec::new();
        push_leb_u32(&mut s, 1);
        s.push(0x04);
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

    fn import_resource(&mut self, name: &str) -> u32 {
        let mut s = Vec::new();
        push_leb_u32(&mut s, 1);
        s.push(0x00);
        push_str(&mut s, name);
        s.extend_from_slice(&[0x03, 0x01]);
        push_section(&mut self.bytes, 10, &s);
        let idx = self.types;
        self.types += 1;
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

    fn export_type(&mut self, name: &str, ty_idx: u32) -> u32 {
        let mut s = Vec::new();
        push_leb_u32(&mut s, 1);
        s.push(0x00);
        push_str(&mut s, name);
        s.push(0x03);
        push_leb_u32(&mut s, ty_idx);
        s.push(0x00);
        push_section(&mut self.bytes, 11, &s);
        let idx = self.types;
        self.types += 1;
        idx
    }

    fn finish(self) -> Vec<u8> {
        self.bytes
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
    Utf16,
    Latin1Utf16,
    Memory(u32),
    Realloc(u32),
    PostReturn(u32),
}

impl CanonOptEnc {
    fn encode(self, out: &mut Vec<u8>) {
        match self {
            Self::Utf8 => out.push(0x00),
            Self::Utf16 => out.push(0x01),
            Self::Latin1Utf16 => out.push(0x02),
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

fn temp_dir(prefix: &str) -> PathBuf {
    static COUNTER: AtomicU32 = AtomicU32::new(1);
    let id = COUNTER.fetch_add(1, Ordering::Relaxed);
    let dir = std::env::temp_dir().join(format!(
        "wtime_comp_host_{prefix}_{}_{}",
        std::process::id(),
        id
    ));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).unwrap();
    dir
}

// =============================================================================
// 1. Canonical ABI Native AOT Lifting & Lowering Tests
// =============================================================================

#[test]
fn native_canon_primitives_nan_and_char_validation() {
    let mut cm = CoreMod::new();
    // echo_f32(f32) -> f32 returning signaling NaN bits (0x7f80_0001) -> canonicalized!
    let t_f32 = cm.ty(&[CORE_F32], &[CORE_F32]);
    let f_nan = cm.func(
        t_f32,
        &[],
        vec![0x41, 0x81, 0x80, 0x80, 0xfc, 0x07, 0xbe, 0x0b], // i32.const 0x7f800001; f32.reinterpret_i32
    );
    cm.export_func("nan32", f_nan);

    // sum_prims(bool, s8, u8, s16, u16, s32, u32, s64, u64, f64, char) -> s64
    let t_mix = cm.ty(
        &[
            CORE_I32, CORE_I32, CORE_I32, CORE_I32, CORE_I32, CORE_I32, CORE_I32, CORE_I64,
            CORE_I64, CORE_F64, CORE_I32,
        ],
        &[CORE_I64],
    );
    // return (s64)(bool + s8 + u8 + s16 + u16 + s32 + u32 + char) + s64 + u64 + trunc_s(f64)
    let f_mix = cm.func(
        t_mix,
        &[],
        vec![
            0x20, 0, 0x20, 1, 0x6a, 0x20, 2, 0x6a, 0x20, 3, 0x6a, 0x20, 4, 0x6a, 0x20, 5, 0x6a,
            0x20, 6, 0x6a, 0x20, 10, 0x6a, 0xac, // i64.extend_i32_s
            0x20, 7, 0x7c, // + s64
            0x20, 8, 0x7c, // + u64
            0x20, 9, 0xb0, // i64.trunc_f64_s
            0x7c, 0x0b,
        ],
    );
    cm.export_func("mix", f_mix);

    // bad_char() -> i32 returning surrogate 0xD800
    let t_badc = cm.ty(&[], &[CORE_I32]);
    let mut badc_body = vec![0x41];
    push_leb_i32(&mut badc_body, 0xD800);
    badc_body.push(0x0b);
    let f_badc = cm.func(t_badc, &[], badc_body);
    cm.export_func("bad_char", f_badc);

    let mut cb = CompBuilder::new();
    let m0 = cb.core_module(&cm.finish());
    let ci0 = cb.instantiate_core(m0, &[]);
    let cf_nan = cb.alias_core_func(ci0, "nan32");
    let cf_mix = cb.alias_core_func(ci0, "mix");
    let cf_badc = cb.alias_core_func(ci0, "bad_char");

    let ty_nan = cb.func_type(
        &[("x", ValTypeEnc::Prim(COMP_F32))],
        Some(ValTypeEnc::Prim(COMP_F32)),
    );
    let ty_mix = cb.func_type(
        &[
            ("a", ValTypeEnc::Prim(COMP_BOOL)),
            ("b", ValTypeEnc::Prim(COMP_S8)),
            ("c", ValTypeEnc::Prim(COMP_U8)),
            ("d", ValTypeEnc::Prim(COMP_S16)),
            ("e", ValTypeEnc::Prim(COMP_U16)),
            ("f", ValTypeEnc::Prim(COMP_S32)),
            ("g", ValTypeEnc::Prim(COMP_U32)),
            ("h", ValTypeEnc::Prim(COMP_S64)),
            ("i", ValTypeEnc::Prim(COMP_U64)),
            ("j", ValTypeEnc::Prim(COMP_F64)),
            ("k", ValTypeEnc::Prim(COMP_CHAR)),
        ],
        Some(ValTypeEnc::Prim(COMP_S64)),
    );
    let ty_badc = cb.func_type(&[], Some(ValTypeEnc::Prim(COMP_CHAR)));

    let fn_nan = cb.canon_lift(cf_nan, &[], ty_nan);
    let fn_mix = cb.canon_lift(cf_mix, &[], ty_mix);
    let fn_badc = cb.canon_lift(cf_badc, &[], ty_badc);
    cb.export_func("nan32", fn_nan);
    cb.export_func("mix", fn_mix);
    cb.export_func("bad-char", fn_badc);

    let engine = Engine::new(&Config::new()).unwrap();
    let component = NativeComponent::from_bytes(&engine, &cb.finish()).unwrap();
    let linker = NativeComponentLinker::<()>::new(&engine);
    let mut store = Store::new(&engine, ());
    let inst = linker.instantiate(&mut store, &component).unwrap();

    let Some(ComponentVal::F32(f)) = inst
        .call(&mut store, "nan32", &[ComponentVal::F32(1.0)])
        .unwrap()
    else {
        panic!("expected f32");
    };
    assert!(f.is_nan());
    assert_eq!(f.to_bits(), 0x7fc0_0000);

    let res = inst
        .call(
            &mut store,
            "mix",
            &[
                ComponentVal::Bool(true),
                ComponentVal::S8(-5),
                ComponentVal::U8(10),
                ComponentVal::S16(-20),
                ComponentVal::U16(30),
                ComponentVal::S32(-40),
                ComponentVal::U32(50),
                ComponentVal::S64(1_000_000),
                ComponentVal::U64(2_000_000),
                ComponentVal::F64(42.9),
                ComponentVal::Char('A'),
            ],
        )
        .unwrap();
    // 1 - 5 + 10 - 20 + 30 - 40 + 50 + 65 = 91; + 1_000_000 + 2_000_000 + 42 = 3_000_133
    assert_eq!(res, Some(ComponentVal::S64(3_000_133)));

    let err = inst.call(&mut store, "bad-char", &[]).unwrap_err();
    assert_eq!(
        component_error_kind(&err),
        Some(ComponentErrorKind::CanonicalAbi)
    );
}

#[test]
fn native_canon_strings_utf8_utf16_latin1_post_return_and_realloc() {
    let mut cm = CoreMod::new();
    cm.memory(2);
    cm.export_memory("memory");
    let _realloc = cm.add_bump_realloc(1024);
    let pr_count = cm.global_i32_mut(0);

    // echo_str(ptr, len) -> retptr (writes ptr, len at fixed offset 512)
    let t_echo = cm.ty(&[CORE_I32, CORE_I32], &[CORE_I32]);
    let f_echo = cm.func(
        t_echo,
        &[],
        vec![
            0x41, 0x80, 0x04, // i32.const 512
            0x20, 0, // local.get 0 (ptr)
            0x36, 0x02, 0x00, // i32.store offset=0
            0x41, 0x80, 0x04, // i32.const 512
            0x20, 1, // local.get 1 (len)
            0x36, 0x02, 0x04, // i32.store offset=4
            0x41, 0x80, 0x04, // return 512
            0x0b,
        ],
    );
    cm.export_func("echo", f_echo);

    // post_return(retptr): increments global pr_count and records retptr == 512
    let t_pr = cm.ty(&[CORE_I32], &[]);
    let mut pr_body = vec![0x23];
    push_leb_u32(&mut pr_body, pr_count);
    pr_body.extend_from_slice(&[0x41, 1, 0x6a, 0x24]);
    push_leb_u32(&mut pr_body, pr_count);
    pr_body.push(0x0b);
    let f_pr = cm.func(t_pr, &[], pr_body);
    cm.export_func("post_return", f_pr);

    // get_pr_count() -> i32
    let t_get = cm.ty(&[], &[CORE_I32]);
    let mut get_body = vec![0x23];
    push_leb_u32(&mut get_body, pr_count);
    get_body.push(0x0b);
    let f_get = cm.func(t_get, &[], get_body);
    cm.export_func("get_pr_count", f_get);

    let mut cb = CompBuilder::new();
    let m0 = cb.core_module(&cm.finish());
    let ci0 = cb.instantiate_core(m0, &[]);
    let mem0 = cb.alias_core_memory(ci0, "memory");
    let cf_realloc = cb.alias_core_func(ci0, "cabi_realloc");
    let cf_echo = cb.alias_core_func(ci0, "echo");
    let cf_pr = cb.alias_core_func(ci0, "post_return");
    let cf_get = cb.alias_core_func(ci0, "get_pr_count");

    let ty_str = cb.func_type(
        &[("s", ValTypeEnc::Prim(COMP_STRING))],
        Some(ValTypeEnc::Prim(COMP_STRING)),
    );
    let ty_u32 = cb.func_type(&[], Some(ValTypeEnc::Prim(COMP_U32)));

    let fn_utf8 = cb.canon_lift(
        cf_echo,
        &[
            CanonOptEnc::Utf8,
            CanonOptEnc::Memory(mem0),
            CanonOptEnc::Realloc(cf_realloc),
            CanonOptEnc::PostReturn(cf_pr),
        ],
        ty_str,
    );
    let fn_utf16 = cb.canon_lift(
        cf_echo,
        &[
            CanonOptEnc::Utf16,
            CanonOptEnc::Memory(mem0),
            CanonOptEnc::Realloc(cf_realloc),
            CanonOptEnc::PostReturn(cf_pr),
        ],
        ty_str,
    );
    let fn_latin1 = cb.canon_lift(
        cf_echo,
        &[
            CanonOptEnc::Latin1Utf16,
            CanonOptEnc::Memory(mem0),
            CanonOptEnc::Realloc(cf_realloc),
        ],
        ty_str,
    );
    let fn_get = cb.canon_lift(cf_get, &[], ty_u32);

    cb.export_func("echo-utf8", fn_utf8);
    cb.export_func("echo-utf16", fn_utf16);
    cb.export_func("echo-latin1", fn_latin1);
    cb.export_func("pr-count", fn_get);

    let engine = Engine::new(&Config::new()).unwrap();
    let component = NativeComponent::from_binary(&engine, &cb.finish()).unwrap();
    let linker = NativeComponentLinker::<()>::new(&engine);

    // Instantiate into TWO separate Stores from the same precompiled NativeComponent!
    let mut store1 = Store::new(&engine, ());
    let mut store2 = Store::new(&engine, ());
    let inst1 = linker.instantiate(&mut store1, &component).unwrap();
    let inst2 = linker.instantiate(&mut store2, &component).unwrap();

    for msg in ["", "hello native AOT!", "🦀 日本語 café 🚀"] {
        assert_eq!(
            inst1
                .call(
                    &mut store1,
                    "echo-utf8",
                    &[ComponentVal::String(msg.into())]
                )
                .unwrap(),
            Some(ComponentVal::String(msg.into()))
        );
        assert_eq!(
            inst1
                .call(
                    &mut store1,
                    "echo-utf16",
                    &[ComponentVal::String(msg.into())]
                )
                .unwrap(),
            Some(ComponentVal::String(msg.into()))
        );
        assert_eq!(
            inst1
                .call(
                    &mut store1,
                    "echo-latin1",
                    &[ComponentVal::String(msg.into())]
                )
                .unwrap(),
            Some(ComponentVal::String(msg.into()))
        );
    }

    // post-return ran 3 times for utf8 + 3 times for utf16 = 6 in store1, 0 in store2!
    assert_eq!(
        inst1.call(&mut store1, "pr-count", &[]).unwrap(),
        Some(ComponentVal::U32(6))
    );
    assert_eq!(
        inst2.call(&mut store2, "pr-count", &[]).unwrap(),
        Some(ComponentVal::U32(0))
    );
}

#[test]
fn native_canon_spilled_params_multi_field_result_lists_records_variants() {
    // Tests:
    // - >16 flat params (20 u32s -> spilled tuple via cabi_realloc)
    // - multi-field spilled result: record { sum: u64, tags: list<u32>, status: result<string, variant> }
    // - host-implemented function lowered via `canon lower` and called from guest core Wasm!
    let mut cm = CoreMod::new();
    cm.memory(2);
    cm.export_memory("memory");
    let _realloc = cm.add_bump_realloc(4096);

    // Import lowered host function: host_transform(ptr_in_spilled: i32, retptr: i32) -> ()
    let t_imp = cm.ty(&[CORE_I32, CORE_I32], &[]);
    let f_host = cm.import_func("env", "transform", t_imp);

    // Exported guest function: entry(argptr: i32) -> retptr (allocates 64-byte ret area at 512, calls host_transform(argptr, 512), returns 512)
    let t_entry = cm.ty(&[CORE_I32], &[CORE_I32]);
    let mut body = Vec::new();
    body.extend_from_slice(&[0x20, 0]); // argptr
    body.extend_from_slice(&[0x41, 0x80, 0x04]); // retptr = 512
    body.push(0x10); // call
    push_leb_u32(&mut body, f_host);
    body.extend_from_slice(&[0x41, 0x80, 0x04, 0x0b]); // return 512
    let f_entry = cm.func(t_entry, &[], body);
    cm.export_func("entry", f_entry);

    // Core module 0 has NO imports for memory/realloc? Wait: `canon lower` needs memory & realloc from an instantiated core module!
    // Use standard 2-module pattern (core module 0 provides memory + cabi_realloc; core module 1 imports memory + lowered host fn).
    let mut mem_mod = CoreMod::new();
    mem_mod.memory(2);
    mem_mod.export_memory("memory");
    let _ = mem_mod.add_bump_realloc(4096);

    let mut caller_mod = CoreMod::new();
    let t_imp2 = caller_mod.ty(&[CORE_I32, CORE_I32], &[]);
    let f_host2 = caller_mod.import_func("env", "transform", t_imp2);
    let t_entry2 = caller_mod.ty(&[CORE_I32], &[CORE_I32]);
    let mut body2 = Vec::new();
    body2.extend_from_slice(&[0x20, 0, 0x41, 0x80, 0x04, 0x10]);
    push_leb_u32(&mut body2, f_host2);
    body2.extend_from_slice(&[0x41, 0x80, 0x04, 0x0b]);
    let f_entry2 = caller_mod.func(t_entry2, &[], body2);
    caller_mod.export_func("entry", f_entry2);

    let mut cb = CompBuilder::new();
    let ty_list_u32 = cb.list_type(ValTypeEnc::Prim(COMP_U32));
    let ty_var = cb.variant_type(&[
        ("none-err", None),
        ("code", Some(ValTypeEnc::Prim(COMP_U32))),
        ("ratio", Some(ValTypeEnc::Prim(COMP_F64))),
    ]);
    let ty_res = cb.result_type(
        Some(ValTypeEnc::Prim(COMP_STRING)),
        Some(ValTypeEnc::Idx(ty_var)),
    );
    let ty_flags = cb.flags_type(&["a", "b", "c"]);
    let ty_enum = cb.enum_type(&["alpha", "beta", "gamma"]);
    let ty_opt = cb.option_type(ValTypeEnc::Prim(COMP_U64));
    let ty_tup = cb.tuple_type(&[ValTypeEnc::Prim(COMP_U16), ValTypeEnc::Idx(ty_enum)]);
    let ty_rec = cb.record_type(&[
        ("sum", ValTypeEnc::Prim(COMP_U64)),
        ("tags", ValTypeEnc::Idx(ty_list_u32)),
        ("status", ValTypeEnc::Idx(ty_res)),
        ("flags", ValTypeEnc::Idx(ty_flags)),
        ("opt", ValTypeEnc::Idx(ty_opt)),
        ("pair", ValTypeEnc::Idx(ty_tup)),
    ]);

    let param_names: Vec<String> = (0..20).map(|i| format!("p{i}")).collect();
    let param_refs: Vec<(&str, ValTypeEnc)> = param_names
        .iter()
        .map(|s| (s.as_str(), ValTypeEnc::Prim(COMP_U32)))
        .collect();
    let ty_fn = cb.func_type(&param_refs, Some(ValTypeEnc::Idx(ty_rec)));

    let imp_fn = cb.import_func("host-transform", ty_fn);
    let m_mem = cb.core_module(&mem_mod.finish());
    let ci_mem = cb.instantiate_core(m_mem, &[]);
    let mem0 = cb.alias_core_memory(ci_mem, "memory");
    let realloc0 = cb.alias_core_func(ci_mem, "cabi_realloc");

    let lowered_host = cb.canon_lower(
        imp_fn,
        &[
            CanonOptEnc::Utf8,
            CanonOptEnc::Memory(mem0),
            CanonOptEnc::Realloc(realloc0),
        ],
    );
    let env_inst = cb.core_instance_from_exports(&[("transform", 0x00, lowered_host)]);
    let m_caller = cb.core_module(&caller_mod.finish());
    let ci_caller = cb.instantiate_core(m_caller, &[("env", env_inst)]);
    let cf_entry = cb.alias_core_func(ci_caller, "entry");

    let lifted_entry = cb.canon_lift(
        cf_entry,
        &[
            CanonOptEnc::Utf8,
            CanonOptEnc::Memory(mem0),
            CanonOptEnc::Realloc(realloc0),
        ],
        ty_fn,
    );
    cb.export_func("run-spilled", lifted_entry);

    let engine = Engine::new(&Config::new()).unwrap();
    let component = NativeComponent::from_binary(&engine, &cb.finish()).unwrap();

    let host_rec_ty = ValType::Record(vec![
        ("sum".into(), ValType::U64),
        ("tags".into(), ValType::list(ValType::U32)),
        (
            "status".into(),
            ValType::result(
                Some(ValType::String),
                Some(ValType::Variant(vec![
                    VariantCase {
                        name: "none-err".into(),
                        ty: None,
                    },
                    VariantCase {
                        name: "code".into(),
                        ty: Some(ValType::U32),
                    },
                    VariantCase {
                        name: "ratio".into(),
                        ty: Some(ValType::F64),
                    },
                ])),
            ),
        ),
        (
            "flags".into(),
            ValType::Flags(vec!["a".into(), "b".into(), "c".into()]),
        ),
        ("opt".into(), ValType::option(ValType::U64)),
        (
            "pair".into(),
            ValType::Tuple(vec![
                ValType::U16,
                ValType::Enum(vec!["alpha".into(), "beta".into(), "gamma".into()]),
            ]),
        ),
    ]);
    let host_fn_ty = ComponentFuncType::new(
        (0..20).map(|i| (format!("p{i}"), ValType::U32)).collect(),
        Some(host_rec_ty),
    );

    let mut linker = NativeComponentLinker::<u32>::new(&engine);
    linker
        .func("host-transform", host_fn_ty, |ctx, args| {
            *ctx.data_mut() += 1;
            let mut sum = 0u64;
            let mut tags = Vec::new();
            for a in args {
                let ComponentVal::U32(n) = a else {
                    panic!("expected u32");
                };
                sum += u64::from(*n);
                if n.is_multiple_of(5) {
                    tags.push(ComponentVal::U32(*n));
                }
            }
            let status = if sum.is_multiple_of(2) {
                ComponentVal::ok(Some(ComponentVal::String(format!("even:{sum}"))))
            } else {
                ComponentVal::err(Some(ComponentVal::variant(
                    2,
                    "ratio",
                    Some(ComponentVal::F64(sum as f64 / 2.0)),
                )))
            };
            Ok(Some(ComponentVal::Record(vec![
                ("sum".into(), ComponentVal::U64(sum)),
                ("tags".into(), ComponentVal::List(tags)),
                ("status".into(), status),
                ("flags".into(), ComponentVal::flags_u32(0b101)),
                ("opt".into(), ComponentVal::some(ComponentVal::U64(999))),
                (
                    "pair".into(),
                    ComponentVal::Tuple(vec![
                        ComponentVal::U16(7),
                        ComponentVal::enum_val(2, "gamma"),
                    ]),
                ),
            ])))
        })
        .unwrap();

    let mut store = Store::new(&engine, 0u32);
    let inst = linker.instantiate(&mut store, &component).unwrap();

    // 1..=20 -> sum = 210 (even)
    let args_even: Vec<ComponentVal> = (1..=20).map(ComponentVal::U32).collect();
    let out1 = inst.call(&mut store, "run-spilled", &args_even).unwrap();
    assert_eq!(*store.data(), 1);
    assert_eq!(
        out1,
        Some(ComponentVal::Record(vec![
            ("sum".into(), ComponentVal::U64(210)),
            (
                "tags".into(),
                ComponentVal::List(vec![
                    ComponentVal::U32(5),
                    ComponentVal::U32(10),
                    ComponentVal::U32(15),
                    ComponentVal::U32(20),
                ])
            ),
            (
                "status".into(),
                ComponentVal::ok(Some(ComponentVal::String("even:210".into())))
            ),
            ("flags".into(), ComponentVal::flags_u32(0b101)),
            ("opt".into(), ComponentVal::some(ComponentVal::U64(999))),
            (
                "pair".into(),
                ComponentVal::Tuple(vec![
                    ComponentVal::U16(7),
                    ComponentVal::enum_val(2, "gamma"),
                ])
            ),
        ]))
    );

    // 2..=21 -> sum = 230; bump p0 by 1 -> sum = 231 (odd -> variant ratio 115.5)
    let mut args_odd: Vec<ComponentVal> = (1..=20).map(ComponentVal::U32).collect();
    args_odd[0] = ComponentVal::U32(22); // sum = 231
    let Some(ComponentVal::Record(fields)) =
        inst.call(&mut store, "run-spilled", &args_odd).unwrap()
    else {
        panic!("expected record");
    };
    assert_eq!(*store.data(), 2);
    assert_eq!(
        fields[2].1,
        ComponentVal::err(Some(ComponentVal::variant(
            2,
            "ratio",
            Some(ComponentVal::F64(115.5)),
        )))
    );
}

// =============================================================================
// 2. Resource Lifecycle (`own<R>` / `borrow<R>`) + Reentrant Host Destructor
// =============================================================================

#[test]
fn native_guest_resource_lifecycle_num_lends_and_guest_dtor() {
    // Module 0: holds destructor global state (dtor_called_rep) and exports dtor(rep) + last_dtor()
    let mut dtor_mod = CoreMod::new();
    let last_rep_g = dtor_mod.global_i32_mut(-1);
    let t_dtor = dtor_mod.ty(&[CORE_I32], &[]);
    let mut dtor_body = vec![0x20, 0, 0x24];
    push_leb_u32(&mut dtor_body, last_rep_g);
    dtor_body.push(0x0b);
    let f_dtor = dtor_mod.func(t_dtor, &[], dtor_body);
    dtor_mod.export_func("dtor", f_dtor);

    let t_get = dtor_mod.ty(&[], &[CORE_I32]);
    let mut get_body = vec![0x23];
    push_leb_u32(&mut get_body, last_rep_g);
    get_body.push(0x0b);
    let f_get = dtor_mod.func(t_get, &[], get_body);
    dtor_mod.export_func("last_dtor", f_get);

    let engine = Engine::new(&Config::new()).unwrap();
    let mut cb2 = CompBuilder::new();
    let m_dtor2 = cb2.core_module(&dtor_mod.finish());
    let ci_dtor2 = cb2.instantiate_core(m_dtor2, &[]);
    let cf_dtor2 = cb2.alias_core_func(ci_dtor2, "dtor");
    let cf_last2 = cb2.alias_core_func(ci_dtor2, "last_dtor");

    let res_ty2 = cb2.resource_type(Some(cf_dtor2));
    let own_ty2 = cb2.own_type(res_ty2);
    let borrow_ty2 = cb2.borrow_type(res_ty2);

    let cf_new2 = cb2.canon_resource_new(res_ty2);
    let cf_rep2 = cb2.canon_resource_rep(res_ty2);
    let cf_drop2 = cb2.canon_resource_drop(res_ty2);

    let mut ops2 = CoreMod::new();
    let t_ii = ops2.ty(&[CORE_I32], &[CORE_I32]);
    let t_iv = ops2.ty(&[CORE_I32], &[]);
    let i_new = ops2.import_func("res", "new", t_ii);
    let i_rep = ops2.import_func("res", "rep", t_ii);
    let i_drop = ops2.import_func("res", "drop", t_iv);
    let mut mb = vec![0x20, 0, 0x10];
    push_leb_u32(&mut mb, i_new);
    mb.push(0x0b);
    let fm = ops2.func(t_ii, &[], mb);
    ops2.export_func("make", fm);
    let mut rep_b = vec![0x20, 0, 0x10];
    push_leb_u32(&mut rep_b, i_rep);
    rep_b.push(0x0b);
    let frep = ops2.func(t_ii, &[], rep_b);
    ops2.export_func("get_rep", frep);
    let fr = ops2.func(t_ii, &[], vec![0x20, 0, 0x41, 0xe4, 0x00, 0x6a, 0x0b]);
    ops2.export_func("read_borrow", fr);
    let mut db = vec![0x20, 0, 0x10];
    push_leb_u32(&mut db, i_drop);
    db.push(0x0b);
    let fd = ops2.func(t_iv, &[], db);
    ops2.export_func("drop_raw", fd);

    let ci_res2 = cb2.core_instance_from_exports(&[
        ("new", 0x00, cf_new2),
        ("rep", 0x00, cf_rep2),
        ("drop", 0x00, cf_drop2),
    ]);
    let m_ops2 = cb2.core_module(&ops2.finish());
    let ci_ops2 = cb2.instantiate_core(m_ops2, &[("res", ci_res2)]);
    let cf_make2 = cb2.alias_core_func(ci_ops2, "make");
    let cf_get_rep2 = cb2.alias_core_func(ci_ops2, "get_rep");
    let cf_read2 = cb2.alias_core_func(ci_ops2, "read_borrow");
    let cf_dr2 = cb2.alias_core_func(ci_ops2, "drop_raw");

    let ty_make2 = cb2.func_type(
        &[("rep", ValTypeEnc::Prim(COMP_U32))],
        Some(ValTypeEnc::Idx(own_ty2)),
    );
    let ty_get_rep2 = cb2.func_type(
        &[("h", ValTypeEnc::Prim(COMP_U32))],
        Some(ValTypeEnc::Prim(COMP_U32)),
    );
    let ty_read2 = cb2.func_type(
        &[("r", ValTypeEnc::Idx(borrow_ty2))],
        Some(ValTypeEnc::Prim(COMP_U32)),
    );
    let ty_dr2 = cb2.func_type(&[("h", ValTypeEnc::Prim(COMP_U32))], None);
    let ty_last2 = cb2.func_type(&[], Some(ValTypeEnc::Prim(COMP_S32)));

    let fn_make2 = cb2.canon_lift(cf_make2, &[], ty_make2);
    let fn_get_rep2 = cb2.canon_lift(cf_get_rep2, &[], ty_get_rep2);
    let fn_read2 = cb2.canon_lift(cf_read2, &[], ty_read2);
    let fn_dr2 = cb2.canon_lift(cf_dr2, &[], ty_dr2);
    let fn_last2 = cb2.canon_lift(cf_last2, &[], ty_last2);

    cb2.export_type("box", res_ty2);
    cb2.export_func("make", fn_make2);
    cb2.export_func("get-rep", fn_get_rep2);
    cb2.export_func("read-borrow", fn_read2);
    cb2.export_func("drop-raw", fn_dr2);
    cb2.export_func("last-dtor", fn_last2);

    let component = NativeComponent::from_binary(&engine, &cb2.finish()).unwrap();
    let linker = NativeComponentLinker::<()>::new(&engine);
    let mut store = Store::new(&engine, ());
    let inst = linker.instantiate(&mut store, &component).unwrap();

    let Some(ComponentVal::Own(h)) = inst
        .call(&mut store, "make", &[ComponentVal::U32(777)])
        .unwrap()
    else {
        panic!("expected own handle");
    };
    assert_eq!(h.rep, 777);
    assert_eq!(
        inst.call(&mut store, "get-rep", &[ComponentVal::U32(h.table_id)])
            .unwrap(),
        Some(ComponentVal::U32(777))
    );

    // Borrow to locally-defined function passes `rep` directly (777 + 100 = 877) and restores num_lends == 0!
    assert_eq!(
        inst.call(&mut store, "read-borrow", &[ComponentVal::Own(h)])
            .unwrap(),
        Some(ComponentVal::U32(877))
    );
    assert_eq!(
        inst.resources()
            .lock()
            .unwrap()
            .num_lends(h.table_id)
            .unwrap(),
        0
    );

    // While lent, dropping must trap with ComponentErrorKind::Resource and keep the handle live!
    let (owner_id, _) = inst
        .resources()
        .lock()
        .unwrap()
        .lend(h.type_id, h.table_id)
        .unwrap();
    let drop_err = inst
        .call(&mut store, "drop-raw", &[ComponentVal::U32(h.table_id)])
        .unwrap_err();
    assert_eq!(
        component_error_kind(&drop_err),
        Some(ComponentErrorKind::Resource)
    );
    assert_eq!(
        inst.call(&mut store, "last-dtor", &[]).unwrap(),
        Some(ComponentVal::S32(-1))
    );
    inst.resources().lock().unwrap().end_lend(owner_id);

    // Now drop via guest `canon resource.drop` -> invokes native AOT guest destructor with rep 777!
    inst.call(&mut store, "drop-raw", &[ComponentVal::U32(h.table_id)])
        .unwrap();
    assert_eq!(
        inst.call(&mut store, "last-dtor", &[]).unwrap(),
        Some(ComponentVal::S32(777))
    );
}

#[test]
fn reentrant_host_destructor_does_not_deadlock() {
    let mut m = CoreMod::new();
    let t_iv = m.ty(&[CORE_I32], &[]);
    let i_drop = m.import_func("r", "drop", t_iv);
    let mut body = vec![0x20, 0, 0x10];
    push_leb_u32(&mut body, i_drop);
    body.push(0x0b);
    let f = m.func(t_iv, &[], body);
    m.export_func("drop_it", f);

    let mut cb = CompBuilder::new();
    let imp_res = cb.import_resource("my-res");
    let cf_drop = cb.canon_resource_drop(imp_res);
    let ci_r = cb.core_instance_from_exports(&[("drop", 0x00, cf_drop)]);
    let m0 = cb.core_module(&m.finish());
    let ci0 = cb.instantiate_core(m0, &[("r", ci_r)]);
    let cf_drop_it = cb.alias_core_func(ci0, "drop_it");
    let ty_drop_it = cb.func_type(&[("h", ValTypeEnc::Prim(COMP_U32))], None);
    let fn_drop_it = cb.canon_lift(cf_drop_it, &[], ty_drop_it);
    cb.export_func("drop-it", fn_drop_it);

    let engine = Engine::new(&Config::new()).unwrap();
    let component = NativeComponent::from_binary(&engine, &cb.finish()).unwrap();

    let table_slot: Arc<Mutex<Option<Arc<Mutex<ResourceTable>>>>> = Arc::new(Mutex::new(None));
    let reentered_count = Arc::new(AtomicU32::new(0));

    let mut linker = NativeComponentLinker::<()>::new(&engine);
    let slot_clone = Arc::clone(&table_slot);
    let count_clone = Arc::clone(&reentered_count);
    let res_id = linker
        .define_resource(
            "my-res",
            NativeResourceDestructor::host(move |rep, payload| {
                // Re-entrantly lock the SAME ResourceTable to verify lock-free deferred dtor!
                let table = slot_clone.lock().unwrap().as_ref().unwrap().clone();
                let mut guard = table.lock().unwrap();
                let _live = guard.live_count();
                // Allocate a transient handle and remove it while inside the host destructor!
                let temp = guard.new_own(
                    payload
                        .as_ref()
                        .and_then(|p| p.downcast_ref::<wtime_component_host::ResourceTypeId>())
                        .copied()
                        .unwrap(),
                    rep + 1,
                );
                assert!(temp.is_ok());
                count_clone.fetch_add(1, Ordering::SeqCst);
            }),
        )
        .unwrap();

    let mut store = Store::new(&engine, ());
    let inst = linker.instantiate(&mut store, &component).unwrap();
    *table_slot.lock().unwrap() = Some(Arc::clone(inst.resources()));

    let handle = inst
        .resources()
        .lock()
        .unwrap()
        .new_host_own(res_id, res_id)
        .unwrap();

    // Drop via guest `canon resource.drop` (would deadlock immediately if mutex were held!)
    inst.call(&mut store, "drop-it", &[ComponentVal::U32(handle.table_id)])
        .unwrap();
    assert_eq!(reentered_count.load(Ordering::SeqCst), 1);

    // Also verify host-side `drop_resource` runs the reentrant destructor without deadlock.
    let handle2 = inst
        .resources()
        .lock()
        .unwrap()
        .new_host_own(res_id, res_id)
        .unwrap();
    inst.drop_resource(&mut store, handle2).unwrap();
    assert_eq!(reentered_count.load(Ordering::SeqCst), 2);
}

// =============================================================================
// 3. Security Invariants: memory64 Rejection & Overflowing Pointer Traps
// =============================================================================

#[test]
fn memory64_canonical_rejected_at_validation_and_runtime() {
    // 3a. Component binary referencing memory64 in `canon lift` is rejected statically!
    let mut m64 = CoreMod::new();
    m64.memory64(1);
    m64.export_memory("memory");
    let t = m64.ty(&[CORE_I32, CORE_I32], &[]);
    let f = m64.func(t, &[], vec![0x0b]);
    m64.export_func("take_str", f);

    let mut cb = CompBuilder::new();
    let m0 = cb.core_module(&m64.finish());
    let ci0 = cb.instantiate_core(m0, &[]);
    let mem0 = cb.alias_core_memory(ci0, "memory");
    let cf0 = cb.alias_core_func(ci0, "take_str");
    let ty_s = cb.func_type(&[("s", ValTypeEnc::Prim(COMP_STRING))], None);
    let _ = cb.canon_lift(cf0, &[CanonOptEnc::Memory(mem0)], ty_s);

    let engine = Engine::new(&Config::new()).unwrap();
    let err = NativeComponent::from_binary(&engine, &cb.finish()).unwrap_err();
    assert_eq!(
        component_error_kind(&err),
        Some(ComponentErrorKind::Validation)
    );

    // 3b. Direct Canonical ABI memory helpers reject a runtime `MemoryType::new64`!
    let mut store = Store::new(&engine, ());
    let mem64 = Memory::new(&mut store, MemoryType::new64(1, Some(2))).unwrap();
    let opts = NativeCanonOptions {
        memory: Some(mem64),
        ..NativeCanonOptions::default()
    };
    let resources = Arc::new(Mutex::new(ResourceTable::default()));
    let mut scope = CallBorrowScope::new();

    let err_load =
        load_from_memory(&store, &opts, &resources, &mut scope, 0, &ValType::U32).unwrap_err();
    assert_eq!(
        component_error_kind(&err_load),
        Some(ComponentErrorKind::CanonicalAbi)
    );
    let err_store = store_to_memory(
        &mut store,
        &opts,
        &resources,
        &mut scope,
        0,
        &ValType::U32,
        &ComponentVal::U32(42),
    )
    .unwrap_err();
    assert_eq!(
        component_error_kind(&err_store),
        Some(ComponentErrorKind::CanonicalAbi)
    );
    assert_eq!(
        component_error_kind(&canon::ensure_memory32(&store, mem64).unwrap_err()),
        Some(ComponentErrorKind::CanonicalAbi)
    );
}

#[test]
fn overflowing_and_unaligned_guest_pointers_trap_cleanly() {
    let mut cm = CoreMod::new();
    cm.memory(1);
    cm.export_memory("memory");

    // Returns a pointer to a string record at offset 0 whose (ptr = 0xFFFF_FFF8, len = 16) overflows u32!
    let mut data_overflow = Vec::new();
    data_overflow.extend_from_slice(&0xFFFF_FFF8u32.to_le_bytes());
    data_overflow.extend_from_slice(&16u32.to_le_bytes());
    cm.data(0, &data_overflow);

    // Returns a pointer to a list<u32> at offset 16 whose (ptr = 0xFFFF_FFF0, len = 8) overflows u32!
    let mut list_overflow = Vec::new();
    list_overflow.extend_from_slice(&0xFFFF_FFF0u32.to_le_bytes());
    list_overflow.extend_from_slice(&8u32.to_le_bytes());
    cm.data(16, &list_overflow);

    // Returns an unaligned UTF-16 string pointer (ptr = 3, len = 2) at offset 32!
    let mut utf16_unaligned = Vec::new();
    utf16_unaligned.extend_from_slice(&3u32.to_le_bytes());
    utf16_unaligned.extend_from_slice(&2u32.to_le_bytes());
    cm.data(32, &utf16_unaligned);

    let t0 = cm.ty(&[], &[CORE_I32]);
    let f_str = cm.func(t0, &[], vec![0x41, 0, 0x0b]);
    let f_list = cm.func(t0, &[], vec![0x41, 16, 0x0b]);
    let f_u16 = cm.func(t0, &[], vec![0x41, 32, 0x0b]);
    let f_badret = cm.func(t0, &[], vec![0x41, 0x7c, 0x0b]); // ptr = -4 = 0xFFFF_FFFC!
    cm.export_func("bad_str", f_str);
    cm.export_func("bad_list", f_list);
    cm.export_func("bad_utf16", f_u16);
    cm.export_func("bad_retptr", f_badret);

    let mut cb = CompBuilder::new();
    let m0 = cb.core_module(&cm.finish());
    let ci0 = cb.instantiate_core(m0, &[]);
    let mem0 = cb.alias_core_memory(ci0, "memory");
    let cf_str = cb.alias_core_func(ci0, "bad_str");
    let cf_list = cb.alias_core_func(ci0, "bad_list");
    let cf_u16 = cb.alias_core_func(ci0, "bad_utf16");
    let cf_ret = cb.alias_core_func(ci0, "bad_retptr");

    let ty_str = cb.func_type(&[], Some(ValTypeEnc::Prim(COMP_STRING)));
    let ty_lu32 = cb.list_type(ValTypeEnc::Prim(COMP_U32));
    let ty_list = cb.func_type(&[], Some(ValTypeEnc::Idx(ty_lu32)));
    let ty_pair = cb.tuple_type(&[ValTypeEnc::Prim(COMP_U32), ValTypeEnc::Prim(COMP_U32)]);
    let ty_ret = cb.func_type(&[], Some(ValTypeEnc::Idx(ty_pair)));

    let fn_str = cb.canon_lift(
        cf_str,
        &[CanonOptEnc::Utf8, CanonOptEnc::Memory(mem0)],
        ty_str,
    );
    let fn_list = cb.canon_lift(cf_list, &[CanonOptEnc::Memory(mem0)], ty_list);
    let fn_u16 = cb.canon_lift(
        cf_u16,
        &[CanonOptEnc::Utf16, CanonOptEnc::Memory(mem0)],
        ty_str,
    );
    let fn_ret = cb.canon_lift(cf_ret, &[CanonOptEnc::Memory(mem0)], ty_ret);

    cb.export_func("bad-str", fn_str);
    cb.export_func("bad-list", fn_list);
    cb.export_func("bad-utf16", fn_u16);
    cb.export_func("bad-retptr", fn_ret);

    let engine = Engine::new(&Config::new()).unwrap();
    let component = NativeComponent::from_binary(&engine, &cb.finish()).unwrap();
    let linker = NativeComponentLinker::<()>::new(&engine);
    let mut store = Store::new(&engine, ());
    let inst = linker.instantiate(&mut store, &component).unwrap();

    for name in ["bad-str", "bad-list", "bad-utf16", "bad-retptr"] {
        let err = inst.call(&mut store, name, &[]).unwrap_err();
        assert_eq!(
            component_error_kind(&err),
            Some(ComponentErrorKind::CanonicalAbi),
            "expected CanonicalAbi trap for `{name}`, got {err:?}"
        );
    }
}

#[test]
fn native_component_inherits_aot_fuel_and_spectre_mitigations() {
    let mut cm = CoreMod::new();
    let t = cm.ty(&[CORE_I32], &[CORE_I32]);
    // Simple loop counting down from n to 0
    let f = cm.func(
        t,
        &[],
        vec![
            0x03, 0x40, // loop
            0x20, 0, 0x41, 1, 0x6b, 0x22, 0, // local.tee 0 = local 0 - 1
            0x0d, 0x00, // br_if 0
            0x0b, // end loop
            0x20, 0, 0x0b,
        ],
    );
    cm.export_func("spin", f);

    let mut cb = CompBuilder::new();
    let m0 = cb.core_module(&cm.finish());
    let ci0 = cb.instantiate_core(m0, &[]);
    let cf0 = cb.alias_core_func(ci0, "spin");
    let ty = cb.func_type(
        &[("n", ValTypeEnc::Prim(COMP_U32))],
        Some(ValTypeEnc::Prim(COMP_U32)),
    );
    let fn0 = cb.canon_lift(cf0, &[], ty);
    cb.export_func("spin", fn0);
    let bytes = cb.finish();

    let mut cfg = Config::new();
    cfg.consume_fuel(true);
    cfg.spectre_mitigations(true);
    let engine = Engine::new(&cfg).unwrap();
    let component = NativeComponent::from_binary(&engine, &bytes).unwrap();
    let linker = NativeComponentLinker::<()>::new(&engine);
    let mut store = Store::new(&engine, ());
    store.set_fuel(50).unwrap();

    let inst = linker.instantiate(&mut store, &component).unwrap();
    let err = inst
        .call(&mut store, "spin", &[ComponentVal::U32(100_000)])
        .unwrap_err();
    assert_eq!(err.downcast_ref::<Trap>(), Some(&Trap::OutOfFuel));
}

// =============================================================================
// 4. Native WASI Preview 2 (0.2.0) End-to-End Component & Security Tests
// =============================================================================

/// Builds a WASI Preview 2 component that imports `wasi:cli/stdout@0.2.0`,
/// `wasi:io/streams@0.2.0`, `wasi:cli/environment@0.2.0`, `wasi:clocks/wall-clock@0.2.0`,
/// `wasi:clocks/monotonic-clock@0.2.0`, `wasi:random/random@0.2.0`, `wasi:cli/exit@0.2.0`,
/// `wasi:filesystem/preopens@0.2.0`, `wasi:filesystem/types@0.2.0`, and exports `wasi:cli/run@0.2.0`!
///
/// The guest `run` function writes `message` to stdout, reads the first environment variable or
/// exits with `exit_mode` (`0` = return `Ok(())`, `1` = return `Err(())`, `2` = call `exit(Ok)`,
/// `3` = call `exit(Err)`).
fn build_wasi_p2_command_component(message: &str, exit_mode: u8) -> Vec<u8> {
    // Core module 0: provides memory + cabi_realloc
    let mut m_mem = CoreMod::new();
    m_mem.memory(2);
    m_mem.export_memory("memory");
    m_mem.data(64, message.as_bytes());
    let _ = m_mem.add_bump_realloc(4096);

    // Core module 1: imports get-stdout, blocking-write-and-flush, drop_out, exit; exports run() -> i32
    let mut m_app = CoreMod::new();
    let t_get_out = m_app.ty(&[], &[CORE_I32]);
    let t_write = m_app.ty(&[CORE_I32, CORE_I32, CORE_I32, CORE_I32], &[]);
    let t_drop = m_app.ty(&[CORE_I32], &[]);
    let t_exit = m_app.ty(&[CORE_I32], &[]);
    let t_run = m_app.ty(&[], &[CORE_I32]);

    let imp_get_out = m_app.import_func("wasi", "get_stdout", t_get_out);
    let imp_write = m_app.import_func("wasi", "write", t_write);
    let imp_drop_out = m_app.import_func("wasi", "drop_out", t_drop);
    let imp_exit = m_app.import_func("wasi", "exit", t_exit);

    let mut body = Vec::new();
    // local 0 = out_handle = get_stdout()
    body.push(0x10);
    push_leb_u32(&mut body, imp_get_out);
    body.extend_from_slice(&[0x22, 0]); // local.tee 0
    // blocking_write_and_flush(out_handle, ptr=64, len=message.len(), retptr=2048)
    body.push(0x41);
    push_leb_i32(&mut body, 64);
    body.push(0x41);
    push_leb_i32(&mut body, message.len() as i32);
    body.push(0x41);
    push_leb_i32(&mut body, 2048);
    body.push(0x10);
    push_leb_u32(&mut body, imp_write);
    // drop_out(out_handle)
    body.extend_from_slice(&[0x20, 0, 0x10]);
    push_leb_u32(&mut body, imp_drop_out);

    match exit_mode {
        0 => body.extend_from_slice(&[0x41, 0, 0x0b]), // Ok(())
        1 => body.extend_from_slice(&[0x41, 1, 0x0b]), // Err(())
        2 => {
            body.extend_from_slice(&[0x41, 0, 0x10]);
            push_leb_u32(&mut body, imp_exit);
            body.extend_from_slice(&[0x41, 0, 0x0b]);
        }
        _ => {
            body.extend_from_slice(&[0x41, 1, 0x10]);
            push_leb_u32(&mut body, imp_exit);
            body.extend_from_slice(&[0x41, 1, 0x0b]);
        }
    }
    let f_run = m_app.func(t_run, &[(1, CORE_I32)], body);
    m_app.export_func("run", f_run);

    let mut cb = CompBuilder::new();
    let empty_inst_ty = cb.empty_instance_type();
    // Declare `wasi:cli/stdout@0.2.0` instance type with `export "output-stream" (type (sub resource))`
    // so static validation confirms `output-stream` is a resource type for `canon resource.drop`.
    let mut export_out_stream_decl = vec![0x04, 0x00]; // InstanceTypeDecl::Export, plain kebab name
    push_str(&mut export_out_stream_decl, "output-stream");
    export_out_stream_decl.extend_from_slice(&[0x03, 0x01]); // ExternDesc::Type(SubResource)
    let stdout_inst_ty = cb.instance_type(&[export_out_stream_decl]);

    let inst_stdout = cb.import_interface(WASI_CLI_STDOUT, stdout_inst_ty);
    let inst_streams = cb.import_interface(WASI_IO_STREAMS, empty_inst_ty);
    let inst_exit = cb.import_interface(WASI_CLI_EXIT, empty_inst_ty);

    let out_res_ty = cb.alias_instance_type(inst_stdout, "output-stream");
    let fn_get_stdout = cb.alias_instance_func(inst_stdout, "get-stdout");
    let fn_write = cb.alias_instance_func(
        inst_streams,
        "[method]output-stream.blocking-write-and-flush",
    );
    let fn_exit = cb.alias_instance_func(inst_exit, "exit");

    let m0 = cb.core_module(&m_mem.finish());
    let ci0 = cb.instantiate_core(m0, &[]);
    let mem0 = cb.alias_core_memory(ci0, "memory");
    let realloc0 = cb.alias_core_func(ci0, "cabi_realloc");

    let cf_get_out = cb.canon_lower(fn_get_stdout, &[]);
    let cf_write = cb.canon_lower(
        fn_write,
        &[
            CanonOptEnc::Utf8,
            CanonOptEnc::Memory(mem0),
            CanonOptEnc::Realloc(realloc0),
        ],
    );
    let cf_drop_out = cb.canon_resource_drop(out_res_ty);
    let cf_exit = cb.canon_lower(fn_exit, &[]);

    let ci_wasi = cb.core_instance_from_exports(&[
        ("get_stdout", 0x00, cf_get_out),
        ("write", 0x00, cf_write),
        ("drop_out", 0x00, cf_drop_out),
        ("exit", 0x00, cf_exit),
    ]);
    let m1 = cb.core_module(&m_app.finish());
    let ci1 = cb.instantiate_core(m1, &[("wasi", ci_wasi)]);
    let cf_run = cb.alias_core_func(ci1, "run");

    let ty_res_unit = cb.result_type(None, None);
    let ty_run = cb.func_type(&[], Some(ValTypeEnc::Idx(ty_res_unit)));
    let fn_run = cb.canon_lift(cf_run, &[], ty_run);
    let run_iface = cb.instance_from_exports(&[("run", 0x01, fn_run)]);
    cb.export_interface(WASI_CLI_RUN, run_iface);

    cb.finish()
}

#[test]
fn native_wasi_p2_command_stdout_and_exit_modes() {
    let engine = Engine::new(&Config::new()).unwrap();
    let mut linker = NativeComponentLinker::<WasiHostCtx>::new(&engine);
    add_wasi_p2_to_linker(&mut linker, |ctx| ctx).unwrap();

    for (mode, expected_code) in [(0u8, 0i32), (1, 1), (2, 0), (3, 1)] {
        let comp_bytes = build_wasi_p2_command_component("hello-native-wasi-p2\n", mode);
        let comp = NativeComponent::from_binary(&engine, &comp_bytes).unwrap();
        let mut store = Store::new(&engine, WasiHostCtxBuilder::new().build());
        let inst = linker.instantiate(&mut store, &comp).unwrap();

        let code = run_wasi_p2_command(&mut store, &inst, |ctx| ctx).unwrap();
        assert_eq!(code, expected_code, "exit mode {mode}");
        assert_eq!(store.data().stdout_string(), "hello-native-wasi-p2\n");
        if mode >= 2 {
            assert_eq!(store.data().exit_code(), Some(expected_code));
        }
    }
}

/// Builds a component that re-exports all 13 WASI Preview 2 interfaces so tests can exercise every
/// host interface directly through an instantiated `NativeComponentInstance` backed by `WasiHostCtx`!
fn build_wasi_p2_reexport_component() -> Vec<u8> {
    let mut cb = CompBuilder::new();
    let empty_ty = cb.empty_instance_type();
    for iface in [
        WASI_IO_POLL,
        WASI_IO_STREAMS,
        WASI_CLOCKS_WALL,
        WASI_CLOCKS_MONOTONIC,
        WASI_RANDOM,
        WASI_CLI_ENVIRONMENT,
        WASI_CLI_EXIT,
        WASI_CLI_STDIN,
        WASI_CLI_STDOUT,
        WASI_CLI_STDERR,
        WASI_FILESYSTEM_TYPES,
        WASI_FILESYSTEM_PREOPENS,
    ] {
        let idx = cb.import_interface(iface, empty_ty);
        cb.export_interface(iface, idx);
    }
    cb.finish()
}

#[test]
fn native_wasi_p2_env_clocks_poll_random_stdio_and_confined_filesystem() {
    let sandbox = temp_dir("p2_fs");
    let outside = temp_dir("p2_outside");
    let secret_file = outside.join("secret.txt");
    fs::write(&secret_file, b"TOP_SECRET").unwrap();

    // Populate 140 files in a subdir to test multi-page 4 KiB cookie-paginated `read-directory`.
    let big_dir = sandbox.join("many");
    fs::create_dir_all(&big_dir).unwrap();
    let mut expected_names = BTreeSet::new();
    for i in 0..140 {
        let name = format!("file_{i:04}_paginated_directory_entry_name.txt");
        fs::write(big_dir.join(&name), b"ok").unwrap();
        expected_names.insert(name);
    }

    // Create a symlink inside sandbox pointing outside the sandbox!
    #[cfg(unix)]
    {
        std::os::unix::fs::symlink(&secret_file, sandbox.join("escape_link")).unwrap();
    }

    let ro_dir = temp_dir("p2_ro");
    fs::write(ro_dir.join("readonly.txt"), b"immutable").unwrap();

    let engine = Engine::new(&Config::new()).unwrap();
    let comp = NativeComponent::from_binary(&engine, &build_wasi_p2_reexport_component()).unwrap();
    let mut linker = NativeComponentLinker::<WasiHostCtx>::new(&engine);
    add_wasi_p2_to_linker(&mut linker, |ctx| ctx).unwrap();

    let mut builder = WasiHostCtxBuilder::new();
    builder
        .args(["prog", "--alpha", "beta"])
        .env("MODE", "native-aot")
        .env("KEY", "VAL")
        .stdin_bytes(b"input-payload".to_vec())
        .deterministic_clock(1_700_000_000_123_456_789, 5_000_000)
        .deterministic_random(0x1234_5678_9abc_def0);
    builder
        .preopened_dir(&sandbox, "/work", DirPerms::all(), FilePerms::all())
        .unwrap();
    builder
        .preopened_dir(&ro_dir, "/ro", DirPerms::READ, FilePerms::READ)
        .unwrap();

    let mut store = Store::new(&engine, builder.build());
    let inst = linker.instantiate(&mut store, &comp).unwrap();

    // 1. CLI environment & arguments
    let args = inst
        .call_interface(&mut store, WASI_CLI_ENVIRONMENT, "get-arguments", &[])
        .unwrap();
    assert_eq!(
        args,
        Some(ComponentVal::List(vec![
            ComponentVal::String("prog".into()),
            ComponentVal::String("--alpha".into()),
            ComponentVal::String("beta".into()),
        ]))
    );
    let envs = inst
        .call_interface(&mut store, WASI_CLI_ENVIRONMENT, "get-environment", &[])
        .unwrap();
    assert_eq!(
        envs,
        Some(ComponentVal::List(vec![
            ComponentVal::Tuple(vec![
                ComponentVal::String("MODE".into()),
                ComponentVal::String("native-aot".into()),
            ]),
            ComponentVal::Tuple(vec![
                ComponentVal::String("KEY".into()),
                ComponentVal::String("VAL".into()),
            ]),
        ]))
    );

    // 2. Clocks & poll (deterministic monotonic deadline advances virtual clock cleanly!)
    let wall_now = inst
        .call_interface(&mut store, WASI_CLOCKS_WALL, "now", &[])
        .unwrap();
    assert_eq!(
        wall_now,
        Some(ComponentVal::Record(vec![
            ("seconds".into(), ComponentVal::U64(1_700_000_000)),
            ("nanoseconds".into(), ComponentVal::U32(123_456_789)),
        ]))
    );
    let mono_before = inst
        .call_interface(&mut store, WASI_CLOCKS_MONOTONIC, "now", &[])
        .unwrap();
    assert_eq!(mono_before, Some(ComponentVal::U64(5_000_000)));
    let Some(ComponentVal::Own(poll_h)) = inst
        .call_interface(
            &mut store,
            WASI_CLOCKS_MONOTONIC,
            "subscribe-duration",
            &[ComponentVal::U64(250_000)],
        )
        .unwrap()
    else {
        panic!("expected pollable");
    };
    assert_eq!(
        inst.call_interface(
            &mut store,
            WASI_IO_POLL,
            "[method]pollable.ready",
            &[ComponentVal::Own(poll_h)]
        )
        .unwrap(),
        Some(ComponentVal::Bool(false))
    );
    let ready_idxs = inst
        .call_interface(
            &mut store,
            WASI_IO_POLL,
            "poll",
            &[ComponentVal::List(vec![ComponentVal::Own(poll_h)])],
        )
        .unwrap();
    assert_eq!(
        ready_idxs,
        Some(ComponentVal::List(vec![ComponentVal::U32(0)]))
    );
    let mono_after = inst
        .call_interface(&mut store, WASI_CLOCKS_MONOTONIC, "now", &[])
        .unwrap();
    assert_eq!(mono_after, Some(ComponentVal::U64(5_250_000)));
    inst.drop_resource(&mut store, poll_h).unwrap();

    // 3. Random
    let Some(ComponentVal::List(rbytes)) = inst
        .call_interface(
            &mut store,
            WASI_RANDOM,
            "get-random-bytes",
            &[ComponentVal::U64(16)],
        )
        .unwrap()
    else {
        panic!("expected list<u8>");
    };
    assert_eq!(rbytes.len(), 16);
    let Some(ComponentVal::U64(ru64)) = inst
        .call_interface(&mut store, WASI_RANDOM, "get-random-u64", &[])
        .unwrap()
    else {
        panic!("expected u64");
    };
    assert_ne!(ru64, 0);

    // 4. Stdin / Stdout / Stderr
    let Some(ComponentVal::Own(stdin_h)) = inst
        .call_interface(&mut store, WASI_CLI_STDIN, "get-stdin", &[])
        .unwrap()
    else {
        panic!("expected stdin");
    };
    let read_in = inst
        .call_interface(
            &mut store,
            WASI_IO_STREAMS,
            "[method]input-stream.read",
            &[ComponentVal::Own(stdin_h), ComponentVal::U64(64)],
        )
        .unwrap();
    assert_eq!(
        read_in,
        Some(ComponentVal::ok(Some(ComponentVal::bytes(
            b"input-payload"
        ))))
    );
    let eof_in = inst
        .call_interface(
            &mut store,
            WASI_IO_STREAMS,
            "[method]input-stream.read",
            &[ComponentVal::Own(stdin_h), ComponentVal::U64(64)],
        )
        .unwrap();
    assert_eq!(
        eof_in,
        Some(ComponentVal::err(Some(ComponentVal::variant(
            1, "closed", None
        ))))
    );
    inst.drop_resource(&mut store, stdin_h).unwrap();

    let Some(ComponentVal::Own(stderr_h)) = inst
        .call_interface(&mut store, WASI_CLI_STDERR, "get-stderr", &[])
        .unwrap()
    else {
        panic!("expected stderr");
    };
    inst.call_interface(
        &mut store,
        WASI_IO_STREAMS,
        "[method]output-stream.blocking-write-and-flush",
        &[
            ComponentVal::Own(stderr_h),
            ComponentVal::bytes(b"err-line\n"),
        ],
    )
    .unwrap();
    inst.drop_resource(&mut store, stderr_h).unwrap();
    assert_eq!(store.data().stderr_string(), "err-line\n");

    // 5. Filesystem: preopens, open-at, write-via-stream, atomic append-via-stream, read-via-stream
    let Some(ComponentVal::List(preopens)) = inst
        .call_interface(&mut store, WASI_FILESYSTEM_PREOPENS, "get-directories", &[])
        .unwrap()
    else {
        panic!("expected preopens list");
    };
    assert_eq!(preopens.len(), 2);
    let ComponentVal::Tuple(work_pair) = &preopens[0] else {
        panic!("expected tuple");
    };
    let ComponentVal::Own(work_dir) = work_pair[0] else {
        panic!("expected descriptor");
    };
    assert_eq!(work_pair[1], ComponentVal::String("/work".into()));

    let ComponentVal::Tuple(ro_pair) = &preopens[1] else {
        panic!("expected tuple");
    };
    let ComponentVal::Own(ro_handle) = ro_pair[0] else {
        panic!("expected descriptor");
    };
    assert_eq!(ro_pair[1], ComponentVal::String("/ro".into()));

    // Create + write + atomic append on `/work/log.txt`
    let Some(ComponentVal::Result(Ok(Some(file_box)))) = inst
        .call_interface(
            &mut store,
            WASI_FILESYSTEM_TYPES,
            "[method]descriptor.open-at",
            &[
                ComponentVal::Own(work_dir),
                ComponentVal::flags_u32(0),
                ComponentVal::String("log.txt".into()),
                ComponentVal::flags_u32(0b0001 | 0b1000), // create | truncate
                ComponentVal::flags_u32(0b0011),          // read | write
            ],
        )
        .unwrap()
    else {
        panic!("expected opened file");
    };
    let ComponentVal::Own(file_h) = *file_box else {
        panic!("expected own descriptor");
    };

    let Some(ComponentVal::Result(Ok(Some(ws_box)))) = inst
        .call_interface(
            &mut store,
            WASI_FILESYSTEM_TYPES,
            "[method]descriptor.write-via-stream",
            &[ComponentVal::Own(file_h), ComponentVal::U64(0)],
        )
        .unwrap()
    else {
        panic!("expected write stream");
    };
    let ComponentVal::Own(ws_h) = *ws_box else {
        panic!("expected output-stream");
    };
    inst.call_interface(
        &mut store,
        WASI_IO_STREAMS,
        "[method]output-stream.blocking-write-and-flush",
        &[ComponentVal::Own(ws_h), ComponentVal::bytes(b"first:")],
    )
    .unwrap();
    inst.drop_resource(&mut store, ws_h).unwrap();

    // Now append via atomic `O_APPEND` `append-via-stream`!
    let Some(ComponentVal::Result(Ok(Some(ap_box)))) = inst
        .call_interface(
            &mut store,
            WASI_FILESYSTEM_TYPES,
            "[method]descriptor.append-via-stream",
            &[ComponentVal::Own(file_h)],
        )
        .unwrap()
    else {
        panic!("expected append stream");
    };
    let ComponentVal::Own(ap_h) = *ap_box else {
        panic!("expected output-stream");
    };
    inst.call_interface(
        &mut store,
        WASI_IO_STREAMS,
        "[method]output-stream.blocking-write-and-flush",
        &[ComponentVal::Own(ap_h), ComponentVal::bytes(b"appended")],
    )
    .unwrap();
    inst.drop_resource(&mut store, ap_h).unwrap();

    // Read back via `read-via-stream`
    let Some(ComponentVal::Result(Ok(Some(rs_box)))) = inst
        .call_interface(
            &mut store,
            WASI_FILESYSTEM_TYPES,
            "[method]descriptor.read-via-stream",
            &[ComponentVal::Own(file_h), ComponentVal::U64(0)],
        )
        .unwrap()
    else {
        panic!("expected read stream");
    };
    let ComponentVal::Own(rs_h) = *rs_box else {
        panic!("expected input-stream");
    };
    let read_file = inst
        .call_interface(
            &mut store,
            WASI_IO_STREAMS,
            "[method]input-stream.read",
            &[ComponentVal::Own(rs_h), ComponentVal::U64(64)],
        )
        .unwrap();
    assert_eq!(
        read_file,
        Some(ComponentVal::ok(Some(ComponentVal::bytes(
            b"first:appended"
        ))))
    );
    inst.drop_resource(&mut store, rs_h).unwrap();
    inst.drop_resource(&mut store, file_h).unwrap();

    // 6. Paginated `read-directory` across 140 files in `/work/many`
    let Some(ComponentVal::Result(Ok(Some(many_box)))) = inst
        .call_interface(
            &mut store,
            WASI_FILESYSTEM_TYPES,
            "[method]descriptor.open-at",
            &[
                ComponentVal::Own(work_dir),
                ComponentVal::flags_u32(0),
                ComponentVal::String("many".into()),
                ComponentVal::flags_u32(0b0010), // directory
                ComponentVal::flags_u32(0b0001), // read
            ],
        )
        .unwrap()
    else {
        panic!("expected many subdir");
    };
    let ComponentVal::Own(many_h) = *many_box else {
        panic!("expected own descriptor");
    };
    let Some(ComponentVal::Result(Ok(Some(ds_box)))) = inst
        .call_interface(
            &mut store,
            WASI_FILESYSTEM_TYPES,
            "[method]descriptor.read-directory",
            &[ComponentVal::Own(many_h)],
        )
        .unwrap()
    else {
        panic!("expected directory-entry-stream");
    };
    let ComponentVal::Own(ds_h) = *ds_box else {
        panic!("expected dir stream");
    };
    let mut seen_names = BTreeSet::new();
    loop {
        let Some(ComponentVal::Result(Ok(Some(opt_box)))) = inst
            .call_interface(
                &mut store,
                WASI_FILESYSTEM_TYPES,
                "[method]directory-entry-stream.read-directory-entry",
                &[ComponentVal::Own(ds_h)],
            )
            .unwrap()
        else {
            panic!("expected ok(option<directory-entry>)");
        };
        match *opt_box {
            ComponentVal::Option(None) => break,
            ComponentVal::Option(Some(rec_box)) => {
                let ComponentVal::Record(fields) = *rec_box else {
                    panic!("expected record");
                };
                let ComponentVal::String(name) = &fields[1].1 else {
                    panic!("expected name string");
                };
                seen_names.insert(name.clone());
            }
            other => panic!("unexpected {other:?}"),
        }
    }
    assert_eq!(seen_names, expected_names);
    inst.drop_resource(&mut store, ds_h).unwrap();
    inst.drop_resource(&mut store, many_h).unwrap();

    // 7. OS handle-relative `openat2`/`RESOLVE_BENEATH` escape attempts MUST fail!
    for escape_path in ["../secret.txt", "/etc/passwd", "escape_link"] {
        let res = inst
            .call_interface(
                &mut store,
                WASI_FILESYSTEM_TYPES,
                "[method]descriptor.open-at",
                &[
                    ComponentVal::Own(work_dir),
                    ComponentVal::flags_u32(1), // symlink-follow
                    ComponentVal::String(escape_path.into()),
                    ComponentVal::flags_u32(0),
                    ComponentVal::flags_u32(1), // read
                ],
            )
            .unwrap();
        let Some(ComponentVal::Result(Err(Some(code_box)))) = res else {
            panic!("escape path `{escape_path}` MUST be rejected, got {res:?}");
        };
        assert!(
            matches!(*code_box, ComponentVal::Enum { ref name, .. } if name == "not-permitted" || name == "no-entry" || name == "access"),
            "unexpected error code for `{escape_path}`: {code_box:?}"
        );
    }

    // 8. Read-only preopen rejects file creation!
    let ro_create = inst
        .call_interface(
            &mut store,
            WASI_FILESYSTEM_TYPES,
            "[method]descriptor.open-at",
            &[
                ComponentVal::Own(ro_handle),
                ComponentVal::flags_u32(0),
                ComponentVal::String("evil.txt".into()),
                ComponentVal::flags_u32(0b0001), // create
                ComponentVal::flags_u32(0b0010), // write
            ],
        )
        .unwrap();
    assert!(matches!(ro_create, Some(ComponentVal::Result(Err(_)))));

    // 9. `wasi:cli/exit@0.2.0::exit` surfaces WasiExit cleanly!
    let exit_err = inst
        .call_interface(&mut store, WASI_CLI_EXIT, "exit", &[ComponentVal::ok(None)])
        .unwrap_err();
    assert_eq!(WasiExit::from_error(&exit_err), Some(WasiExit { code: 0 }));
    assert_eq!(store.data().exit_code(), Some(0));

    let _ = fs::remove_dir_all(&sandbox);
    let _ = fs::remove_dir_all(&outside);
    let _ = fs::remove_dir_all(&ro_dir);
}

#[test]
fn wasi_p2_owned_fd_guard_and_preopen_rollback_on_resource_table_exhaustion() {
    let dir1 = temp_dir("p2_cap1");
    let dir2 = temp_dir("p2_cap2");
    let dir3 = temp_dir("p2_cap3");
    fs::write(dir1.join("a.txt"), b"hello").unwrap();

    let engine = Engine::new(&Config::new()).unwrap();
    let comp = NativeComponent::from_binary(&engine, &build_wasi_p2_reexport_component()).unwrap();

    // Part A: `preopens.get-directories` atomic rollback when 3 preopens exceed cap of 2!
    let limits = ComponentLimits {
        max_resource_handles: 2,
        ..ComponentLimits::default()
    };
    let mut linker = NativeComponentLinker::<WasiHostCtx>::new(&engine).with_limits(limits);
    add_wasi_p2_to_linker(&mut linker, |ctx| ctx).unwrap();

    let mut b3 = WasiHostCtxBuilder::new();
    b3.preopened_dir(&dir1, "/d1", DirPerms::READ, FilePerms::READ)
        .unwrap();
    b3.preopened_dir(&dir2, "/d2", DirPerms::READ, FilePerms::READ)
        .unwrap();
    b3.preopened_dir(&dir3, "/d3", DirPerms::READ, FilePerms::READ)
        .unwrap();
    let mut store3 = Store::new(&engine, b3.build());
    let inst3 = linker.instantiate(&mut store3, &comp).unwrap();

    let err = inst3
        .call_interface(
            &mut store3,
            WASI_FILESYSTEM_PREOPENS,
            "get-directories",
            &[],
        )
        .unwrap_err();
    assert_eq!(
        component_error_kind(&err),
        Some(ComponentErrorKind::LimitExceeded)
    );
    assert_eq!(
        inst3.resources().lock().unwrap().live_count(),
        0,
        "partially inserted preopen handles must be rolled back"
    );

    // Part B: `open-at` RAII `OwnedFdGuard` closes OS fd when ResourceTable is at capacity!
    let mut b1 = WasiHostCtxBuilder::new();
    b1.preopened_dir(&dir1, "/d1", DirPerms::READ, FilePerms::READ)
        .unwrap();
    let mut store1 = Store::new(&engine, b1.build());
    let inst1 = linker.instantiate(&mut store1, &comp).unwrap();

    let Some(ComponentVal::List(preopens)) = inst1
        .call_interface(
            &mut store1,
            WASI_FILESYSTEM_PREOPENS,
            "get-directories",
            &[],
        )
        .unwrap()
    else {
        panic!("expected 1 preopen");
    };
    let ComponentVal::Tuple(pair) = &preopens[0] else {
        panic!("expected tuple");
    };
    let ComponentVal::Own(preopen_h) = pair[0] else {
        panic!("expected descriptor");
    };

    // Open 1 file -> fills slot 2/2.
    let Some(ComponentVal::Result(Ok(Some(f1_box)))) = inst1
        .call_interface(
            &mut store1,
            WASI_FILESYSTEM_TYPES,
            "[method]descriptor.open-at",
            &[
                ComponentVal::Own(preopen_h),
                ComponentVal::flags_u32(0),
                ComponentVal::String("a.txt".into()),
                ComponentVal::flags_u32(0),
                ComponentVal::flags_u32(1),
            ],
        )
        .unwrap()
    else {
        panic!("expected first file open to succeed");
    };
    let ComponentVal::Own(f1_h) = *f1_box else {
        panic!("expected own handle");
    };
    assert_eq!(inst1.resources().lock().unwrap().live_count(), 2);

    // Repeated `open-at` calls must fail with LimitExceeded AND immediately close the opened fd!
    for _ in 0..10 {
        let cap_err = inst1
            .call_interface(
                &mut store1,
                WASI_FILESYSTEM_TYPES,
                "[method]descriptor.open-at",
                &[
                    ComponentVal::Own(preopen_h),
                    ComponentVal::flags_u32(0),
                    ComponentVal::String("a.txt".into()),
                    ComponentVal::flags_u32(0),
                    ComponentVal::flags_u32(1),
                ],
            )
            .unwrap_err();
        assert_eq!(
            component_error_kind(&cap_err),
            Some(ComponentErrorKind::LimitExceeded)
        );
    }
    assert_eq!(inst1.resources().lock().unwrap().live_count(), 2);

    // Dropping f1 frees a table slot AND closes its fd, allowing another `open-at` to succeed.
    inst1.drop_resource(&mut store1, f1_h).unwrap();
    let ok_after = inst1
        .call_interface(
            &mut store1,
            WASI_FILESYSTEM_TYPES,
            "[method]descriptor.open-at",
            &[
                ComponentVal::Own(preopen_h),
                ComponentVal::flags_u32(0),
                ComponentVal::String("a.txt".into()),
                ComponentVal::flags_u32(0),
                ComponentVal::flags_u32(1),
            ],
        )
        .unwrap();
    assert!(matches!(ok_after, Some(ComponentVal::Result(Ok(_)))));

    let _ = fs::remove_dir_all(&dir1);
    let _ = fs::remove_dir_all(&dir2);
    let _ = fs::remove_dir_all(&dir3);
}

// =============================================================================
// 5. Unified `wtime-run` CLI End-to-End Tests (Core WASI P1 + Component WASI P2)
// =============================================================================

/// Builds a minimal Core WASI Preview 1 command module that writes `msg` to stdout (fd 1) via
/// `fd_write` and exits with `exit_code` via `proc_exit`.
fn build_wasi_p1_core_module(msg: &str, exit_code: i32) -> Vec<u8> {
    let mut cm = CoreMod::new();
    cm.memory(1);
    cm.export_memory("memory");
    // iovec at 0: ptr=16, len=msg.len()
    let mut iov = Vec::new();
    iov.extend_from_slice(&16u32.to_le_bytes());
    iov.extend_from_slice(&(msg.len() as u32).to_le_bytes());
    cm.data(0, &iov);
    cm.data(16, msg.as_bytes());

    let t_write = cm.ty(&[CORE_I32, CORE_I32, CORE_I32, CORE_I32], &[CORE_I32]);
    let t_exit = cm.ty(&[CORE_I32], &[]);
    let t_start = cm.ty(&[], &[]);

    let imp_write = cm.import_func("wasi_snapshot_preview1", "fd_write", t_write);
    let imp_exit = cm.import_func("wasi_snapshot_preview1", "proc_exit", t_exit);

    let mut body = Vec::new();
    // fd_write(1, 0, 1, 8)
    body.extend_from_slice(&[0x41, 1, 0x41, 0, 0x41, 1, 0x41, 8, 0x10]);
    push_leb_u32(&mut body, imp_write);
    body.push(0x1a); // drop errno
    // proc_exit(exit_code)
    body.push(0x41);
    push_leb_i32(&mut body, exit_code);
    body.push(0x10);
    push_leb_u32(&mut body, imp_exit);
    body.push(0x0b);

    let f_start = cm.func(t_start, &[], body);
    cm.export_func("_start", f_start);
    cm.finish()
}

#[test]
fn wtime_run_cli_executes_both_core_wasi_p1_and_component_wasi_p2() {
    let work = temp_dir("wtime_run_cli");
    let p1_path = work.join("core_p1.wasm");
    let p2_ok_path = work.join("comp_p2_ok.wasm");
    let p2_err_path = work.join("comp_p2_err.wasm");

    let p1_bytes = build_wasi_p1_core_module("CORE_WASI_P1_OK\n", 42);
    let p2_ok_bytes = build_wasi_p2_command_component("COMPONENT_WASI_P2_OK\n", 0);
    let p2_err_bytes = build_wasi_p2_command_component("COMPONENT_WASI_P2_ERR\n", 1);

    assert_eq!(detect_binary_kind(&p1_bytes), Some(BinaryKind::CoreModule));
    assert_eq!(
        detect_binary_kind(&p2_ok_bytes),
        Some(BinaryKind::Component)
    );
    assert_eq!(detect_binary_kind(b"not-wasm"), None);

    fs::write(&p1_path, &p1_bytes).unwrap();
    fs::write(&p2_ok_path, &p2_ok_bytes).unwrap();
    fs::write(&p2_err_path, &p2_err_bytes).unwrap();

    let bin = env!("CARGO_BIN_EXE_wtime-run");

    // 1. Run Core WASI Preview 1 binary via `wtime-run`
    let out_p1 = Command::new(bin)
        .args([
            "--env",
            "RUNNER=wtime-run",
            "--dir",
            &format!("{}::/work", work.display()),
            "--spectre",
            "--fuel",
            "100000",
        ])
        .arg(&p1_path)
        .args(["--", "arg1", "arg2"])
        .output()
        .unwrap();
    assert_eq!(
        out_p1.status.code(),
        Some(42),
        "stderr: {}",
        String::from_utf8_lossy(&out_p1.stderr)
    );
    assert_eq!(String::from_utf8_lossy(&out_p1.stdout), "CORE_WASI_P1_OK\n");

    // 2. Run Component Model WASI Preview 2 binary (Ok(())) via `wtime-run`
    let out_p2_ok = Command::new(bin)
        .args([
            "--env=RUNNER=wtime-run",
            &format!("--ro-dir={}::/ro", work.display()),
            "--fuel=100000",
            "--epoch-ms=5000",
        ])
        .arg(&p2_ok_path)
        .output()
        .unwrap();
    assert_eq!(
        out_p2_ok.status.code(),
        Some(0),
        "stderr: {}",
        String::from_utf8_lossy(&out_p2_ok.stderr)
    );
    assert_eq!(
        String::from_utf8_lossy(&out_p2_ok.stdout),
        "COMPONENT_WASI_P2_OK\n"
    );

    // 3. Run Component Model WASI Preview 2 binary (Err(())) via `wtime-run` -> exit code 1
    let out_p2_err = Command::new(bin).arg(&p2_err_path).output().unwrap();
    assert_eq!(
        out_p2_err.status.code(),
        Some(1),
        "stderr: {}",
        String::from_utf8_lossy(&out_p2_err.stderr)
    );
    assert_eq!(
        String::from_utf8_lossy(&out_p2_err.stdout),
        "COMPONENT_WASI_P2_ERR\n"
    );

    // 4. --help and --version succeed cleanly
    let help = Command::new(bin).arg("--help").output().unwrap();
    assert!(help.status.success());
    assert!(String::from_utf8_lossy(&help.stdout).contains("wtime-run"));

    let version = Command::new(bin).arg("--version").output().unwrap();
    assert!(version.status.success());
    assert!(String::from_utf8_lossy(&version.stdout).contains(env!("CARGO_PKG_VERSION")));

    let _ = fs::remove_dir_all(&work);
}

#[test]
fn nested_component_composition_executes_natively() {
    // Inner component A: exports `double(x: u32) -> u32`
    let mut m_a = CoreMod::new();
    let t = m_a.ty(&[CORE_I32], &[CORE_I32]);
    let f = m_a.func(t, &[], vec![0x20, 0, 0x41, 2, 0x6c, 0x0b]);
    m_a.export_func("double", f);
    let mut cb_a = CompBuilder::new();
    let ma0 = cb_a.core_module(&m_a.finish());
    let cia0 = cb_a.instantiate_core(ma0, &[]);
    let cfa0 = cb_a.alias_core_func(cia0, "double");
    let tya0 = cb_a.func_type(
        &[("x", ValTypeEnc::Prim(COMP_U32))],
        Some(ValTypeEnc::Prim(COMP_U32)),
    );
    let fna0 = cb_a.canon_lift(cfa0, &[], tya0);
    cb_a.export_func("double", fna0);
    let comp_a_bytes = cb_a.finish();

    // Inner component B: imports `f(x: u32) -> u32`, exports `apply-plus-one(x: u32) -> u32`
    let mut m_b = CoreMod::new();
    let tb = m_b.ty(&[CORE_I32], &[CORE_I32]);
    let imp_f = m_b.import_func("env", "f", tb);
    let mut body_b = vec![0x20, 0, 0x10];
    push_leb_u32(&mut body_b, imp_f);
    body_b.extend_from_slice(&[0x41, 1, 0x6a, 0x0b]);
    let fb = m_b.func(tb, &[], body_b);
    m_b.export_func("apply", fb);
    let mut cb_b = CompBuilder::new();
    let tyb0 = cb_b.func_type(
        &[("x", ValTypeEnc::Prim(COMP_U32))],
        Some(ValTypeEnc::Prim(COMP_U32)),
    );
    let imp_b = cb_b.import_func("f", tyb0);
    let cf_imp_b = cb_b.canon_lower(imp_b, &[]);
    let ci_env = cb_b.core_instance_from_exports(&[("f", 0x00, cf_imp_b)]);
    let mb0 = cb_b.core_module(&m_b.finish());
    let cib0 = cb_b.instantiate_core(mb0, &[("env", ci_env)]);
    let cfb0 = cb_b.alias_core_func(cib0, "apply");
    let fnb0 = cb_b.canon_lift(cfb0, &[], tyb0);
    cb_b.export_func("apply-plus-one", fnb0);
    let comp_b_bytes = cb_b.finish();

    // Outer component: nests A and B, instantiates A, wires A::double into B::f, exports B::apply-plus-one!
    let mut outer = CompBuilder::new();
    let ca = outer.nested_component(&comp_a_bytes);
    let cb = outer.nested_component(&comp_b_bytes);
    let ia = outer.instantiate_component(ca, &[]);
    let fn_double = outer.alias_instance_func(ia, "double");
    let ib = outer.instantiate_component(cb, &[("f", 0x01, fn_double)]);
    let fn_final = outer.alias_instance_func(ib, "apply-plus-one");
    outer.export_func("compute", fn_final);

    let engine = Engine::new(&Config::new()).unwrap();
    let component = NativeComponent::from_binary(&engine, &outer.finish()).unwrap();
    let linker = NativeComponentLinker::<()>::new(&engine);
    let mut store = Store::new(&engine, ());
    let inst = linker.instantiate(&mut store, &component).unwrap();

    assert_eq!(
        inst.call(&mut store, "compute", &[ComponentVal::U32(20)])
            .unwrap(),
        Some(ComponentVal::U32(41))
    );
}

// =============================================================================
// 6. Security & Spec-Compliance Regression Tests (Findings 1–15)
// =============================================================================

/// Finding 1: Nested component B borrowing a resource defined by component A must receive a valid
/// table-resident borrow handle (NOT A's raw `rep`), be able to forward it back to A (which
/// receives raw `rep`), and clean up the lend cleanly via `canon resource.drop`.
#[test]
fn nested_component_borrow_lowering_creates_borrow_handle_for_non_defining_instance() {
    // Component A: defines resource R with guest dtor, exports R, `make(rep) -> own<R>`,
    // `get-rep(b: borrow<R>) -> u32`, and `dtor-count() -> u32`.
    let mut m_a_dtor = CoreMod::new();
    let g_dtor_cnt = m_a_dtor.global_i32_mut(0);
    let t_dtor = m_a_dtor.ty(&[CORE_I32], &[]);
    let t_cnt = m_a_dtor.ty(&[], &[CORE_I32]);
    let mut dtor_body = vec![0x23];
    push_leb_u32(&mut dtor_body, g_dtor_cnt);
    dtor_body.extend_from_slice(&[0x41, 1, 0x6a, 0x24]);
    push_leb_u32(&mut dtor_body, g_dtor_cnt);
    dtor_body.push(0x0b);
    let f_dtor = m_a_dtor.func(t_dtor, &[], dtor_body);
    let mut cnt_body = vec![0x23];
    push_leb_u32(&mut cnt_body, g_dtor_cnt);
    cnt_body.push(0x0b);
    let f_cnt = m_a_dtor.func(t_cnt, &[], cnt_body);
    m_a_dtor.export_func("dtor", f_dtor);
    m_a_dtor.export_func("dtor_count", f_cnt);

    let mut m_a_impl = CoreMod::new();
    let t_i32_i32 = m_a_impl.ty(&[CORE_I32], &[CORE_I32]);
    let imp_new = m_a_impl.import_func("res", "new", t_i32_i32);
    let mut make_body = vec![0x20, 0, 0x10];
    push_leb_u32(&mut make_body, imp_new);
    make_body.push(0x0b);
    let f_make = m_a_impl.func(t_i32_i32, &[], make_body);
    // Because A IS the defining instance of R, `get_rep(b: borrow<R>)` receives raw `rep`.
    let f_get_rep = m_a_impl.func(t_i32_i32, &[], vec![0x20, 0, 0x0b]);
    m_a_impl.export_func("make", f_make);
    m_a_impl.export_func("get_rep", f_get_rep);

    let mut cb_a = CompBuilder::new();
    let ma0 = cb_a.core_module(&m_a_dtor.finish());
    let cia0 = cb_a.instantiate_core(ma0, &[]);
    let cf_dtor = cb_a.alias_core_func(cia0, "dtor");
    let cf_cnt = cb_a.alias_core_func(cia0, "dtor_count");

    let r_ty = cb_a.resource_type(Some(cf_dtor));
    let own_r = cb_a.own_type(r_ty);
    let borrow_r = cb_a.borrow_type(r_ty);
    let cf_new = cb_a.canon_resource_new(r_ty);

    let ci_res = cb_a.core_instance_from_exports(&[("new", 0x00, cf_new)]);
    let ma1 = cb_a.core_module(&m_a_impl.finish());
    let cia1 = cb_a.instantiate_core(ma1, &[("res", ci_res)]);
    let cf_make = cb_a.alias_core_func(cia1, "make");
    let cf_get_rep = cb_a.alias_core_func(cia1, "get_rep");

    let ty_make = cb_a.func_type(
        &[("rep", ValTypeEnc::Prim(COMP_U32))],
        Some(ValTypeEnc::Idx(own_r)),
    );
    let ty_get_rep = cb_a.func_type(
        &[("b", ValTypeEnc::Idx(borrow_r))],
        Some(ValTypeEnc::Prim(COMP_U32)),
    );
    let ty_cnt = cb_a.func_type(&[], Some(ValTypeEnc::Prim(COMP_U32)));

    let fn_make = cb_a.canon_lift(cf_make, &[], ty_make);
    let fn_get_rep = cb_a.canon_lift(cf_get_rep, &[], ty_get_rep);
    let fn_cnt = cb_a.canon_lift(cf_cnt, &[], ty_cnt);

    cb_a.export_type("r", r_ty);
    cb_a.export_func("make", fn_make);
    cb_a.export_func("get-rep", fn_get_rep);
    cb_a.export_func("dtor-count", fn_cnt);
    let comp_a_bytes = cb_a.finish();

    // Component B: imports resource `r` and `get-rep(borrow<r>) -> u32`, exports
    // `inspect-and-drop(b: borrow<r>) -> tuple<u32, u32>`:
    // returns `(raw_i32_received_by_b, rep_returned_by_a)` after explicitly calling `resource.drop(b)`.
    let mut m_b = CoreMod::new();
    m_b.memory(1);
    m_b.export_memory("memory");
    let t_i32_i32 = m_b.ty(&[CORE_I32], &[CORE_I32]);
    let t_drop = m_b.ty(&[CORE_I32], &[]);
    let imp_get_rep = m_b.import_func("env", "get_rep", t_i32_i32);
    let imp_drop = m_b.import_func("env", "drop_r", t_drop);

    // Core func for `inspect-and-drop(b: i32) -> retptr(i32)` storing `(b, get_rep(b))` at offset 64.
    let mut body_b = Vec::new();
    // store b at mem[64]
    body_b.extend_from_slice(&[0x41]);
    push_leb_i32(&mut body_b, 64);
    body_b.extend_from_slice(&[0x20, 0, 0x36, 0x02, 0x00]);
    // call get_rep(b) -> local 1
    body_b.extend_from_slice(&[0x20, 0, 0x10]);
    push_leb_u32(&mut body_b, imp_get_rep);
    body_b.extend_from_slice(&[0x21, 1]);
    // store rep at mem[68]
    body_b.extend_from_slice(&[0x41]);
    push_leb_i32(&mut body_b, 68);
    body_b.extend_from_slice(&[0x20, 1, 0x36, 0x02, 0x00]);
    // explicitly drop borrow handle `b` inside B!
    body_b.extend_from_slice(&[0x20, 0, 0x10]);
    push_leb_u32(&mut body_b, imp_drop);
    // return retptr = 64
    body_b.push(0x41);
    push_leb_i32(&mut body_b, 64);
    body_b.push(0x0b);
    let f_inspect = m_b.func(t_i32_i32, &[(1, CORE_I32)], body_b);
    m_b.export_func("inspect", f_inspect);

    let mut cb_b = CompBuilder::new();
    let imp_r = cb_b.import_resource("r");
    let borrow_imp_r = cb_b.borrow_type(imp_r);
    let ty_imp_get_rep = cb_b.func_type(
        &[("b", ValTypeEnc::Idx(borrow_imp_r))],
        Some(ValTypeEnc::Prim(COMP_U32)),
    );
    let imp_fn_get_rep = cb_b.import_func("get-rep", ty_imp_get_rep);
    let cf_get_rep_b = cb_b.canon_lower(imp_fn_get_rep, &[]);
    let cf_drop_r_b = cb_b.canon_resource_drop(imp_r);

    let ci_env_b = cb_b.core_instance_from_exports(&[
        ("get_rep", 0x00, cf_get_rep_b),
        ("drop_r", 0x00, cf_drop_r_b),
    ]);
    let mb0 = cb_b.core_module(&m_b.finish());
    let cib0 = cb_b.instantiate_core(mb0, &[("env", ci_env_b)]);
    let mem_b = cb_b.alias_core_memory(cib0, "memory");
    let cf_inspect = cb_b.alias_core_func(cib0, "inspect");

    let ty_pair = cb_b.tuple_type(&[ValTypeEnc::Prim(COMP_U32), ValTypeEnc::Prim(COMP_U32)]);
    let ty_inspect = cb_b.func_type(
        &[("b", ValTypeEnc::Idx(borrow_imp_r))],
        Some(ValTypeEnc::Idx(ty_pair)),
    );
    let fn_inspect = cb_b.canon_lift(cf_inspect, &[CanonOptEnc::Memory(mem_b)], ty_inspect);
    cb_b.export_func("inspect-and-drop", fn_inspect);
    let comp_b_bytes = cb_b.finish();

    // Outer composition: instantiate A and B, pass A's resource type & `get-rep` into B.
    let mut outer = CompBuilder::new();
    let ca = outer.nested_component(&comp_a_bytes);
    let cb = outer.nested_component(&comp_b_bytes);
    let ia = outer.instantiate_component(ca, &[]);
    let ty_a_r = outer.alias_instance_type(ia, "r");
    let fn_a_make = outer.alias_instance_func(ia, "make");
    let fn_a_get_rep = outer.alias_instance_func(ia, "get-rep");
    let fn_a_cnt = outer.alias_instance_func(ia, "dtor-count");
    let ib =
        outer.instantiate_component(cb, &[("r", 0x03, ty_a_r), ("get-rep", 0x01, fn_a_get_rep)]);
    let fn_b_inspect = outer.alias_instance_func(ib, "inspect-and-drop");

    outer.export_type("r", ty_a_r);
    outer.export_func("make", fn_a_make);
    outer.export_func("inspect-and-drop", fn_b_inspect);
    outer.export_func("dtor-count", fn_a_cnt);

    let engine = Engine::new(&Config::new()).unwrap();
    let component = NativeComponent::from_binary(&engine, &outer.finish()).unwrap();
    let linker = NativeComponentLinker::<()>::new(&engine);
    let mut store = Store::new(&engine, ());
    let inst = linker.instantiate(&mut store, &component).unwrap();

    // Create resource in A with rep = 0x1337 (distinct from handle ID 1).
    let Some(ComponentVal::Own(h)) = inst
        .call(&mut store, "make", &[ComponentVal::U32(0x1337)])
        .unwrap()
    else {
        panic!("expected own<r>");
    };
    assert_eq!(h.rep, 0x1337);
    assert_ne!(h.table_id, 0x1337);

    // Borrow `h` into B: B MUST receive a valid borrow handle ID (neither raw rep nor owner ID),
    // forwarding it to A must yield raw rep 0x1337, and B's `resource.drop` must release the lend.
    let Some(ComponentVal::Tuple(vals)) = inst
        .call(&mut store, "inspect-and-drop", &[ComponentVal::Borrow(h)])
        .unwrap()
    else {
        panic!("expected tuple<u32, u32>");
    };
    let ComponentVal::U32(b_seen_handle) = vals[0] else {
        panic!("expected u32");
    };
    let ComponentVal::U32(a_seen_rep) = vals[1] else {
        panic!("expected u32");
    };
    assert_ne!(
        b_seen_handle, 0x1337,
        "non-defining component B must receive a borrow handle, never A's raw rep"
    );
    assert_ne!(
        b_seen_handle, h.table_id,
        "non-defining component B must receive its own borrow handle slot"
    );
    assert_eq!(
        a_seen_rep, 0x1337,
        "defining component A must receive its raw rep when B forwards the borrow"
    );

    // Verify borrow lend was cleaned up and owner handle drops cleanly invoking A's dtor once.
    {
        let table = inst.resources().lock().unwrap();
        assert_eq!(table.num_lends(h.table_id).unwrap(), 0);
        assert_eq!(table.live_count(), 1);
    }
    inst.drop_resource(&mut store, h).unwrap();
    assert_eq!(inst.resources().lock().unwrap().live_count(), 0);
    assert_eq!(
        inst.call(&mut store, "dtor-count", &[]).unwrap(),
        Some(ComponentVal::U32(1))
    );
}

/// Finding 2: Failing while marshalling a later argument (e.g. `(own<R>, oversized_string)`)
/// must atomically roll back earlier `own<R>` handle transfers on BOTH lifted and lowered calls so
/// the caller's original `own<R>` remains valid, intact, and droppable with zero leaked handles.
#[test]
fn failed_call_rolls_back_own_handle_transfer_on_lift_and_lower() {
    // Part A: `invoke_lifted` (host -> guest) with `(own<R>, oversized_string)`.
    let mut m_lift = CoreMod::new();
    m_lift.memory(1);
    m_lift.export_memory("m");
    let t_new = m_lift.ty(&[CORE_I32], &[CORE_I32]);
    let t_consume = m_lift.ty(&[CORE_I32, CORE_I32, CORE_I32], &[CORE_I32]);
    let t_drop = m_lift.ty(&[CORE_I32], &[]);
    let imp_new = m_lift.import_func("e", "n", t_new);
    let imp_drop = m_lift.import_func("e", "d", t_drop);
    let realloc_idx = m_lift.add_bump_realloc(1024);
    m_lift.export_func("r", realloc_idx);
    let mut make_body = vec![0x20, 0, 0x10];
    push_leb_u32(&mut make_body, imp_new);
    make_body.push(0x0b);
    let f_make = m_lift.func(t_new, &[], make_body);
    // consume(own_h, str_ptr, str_len) -> drops own_h and returns str_len
    let mut cons_body = vec![0x20, 0, 0x10];
    push_leb_u32(&mut cons_body, imp_drop);
    cons_body.extend_from_slice(&[0x20, 2, 0x0b]);
    let f_consume = m_lift.func(t_consume, &[], cons_body);
    m_lift.export_func("mk", f_make);
    m_lift.export_func("go", f_consume);

    let mut cb = CompBuilder::new();
    let r_ty = cb.resource_type(None);
    let own_r = cb.own_type(r_ty);
    let cf_new = cb.canon_resource_new(r_ty);
    let cf_drop = cb.canon_resource_drop(r_ty);
    let ci_res = cb.core_instance_from_exports(&[("n", 0x00, cf_new), ("d", 0x00, cf_drop)]);
    let m0 = cb.core_module(&m_lift.finish());
    let ci0 = cb.instantiate_core(m0, &[("e", ci_res)]);
    let mem0 = cb.alias_core_memory(ci0, "m");
    let realloc0 = cb.alias_core_func(ci0, "r");
    let cf_make = cb.alias_core_func(ci0, "mk");
    let cf_consume = cb.alias_core_func(ci0, "go");

    let ty_make = cb.func_type(
        &[("v", ValTypeEnc::Prim(COMP_U32))],
        Some(ValTypeEnc::Idx(own_r)),
    );
    let ty_consume = cb.func_type(
        &[
            ("r", ValTypeEnc::Idx(own_r)),
            ("s", ValTypeEnc::Prim(COMP_STRING)),
        ],
        Some(ValTypeEnc::Prim(COMP_U32)),
    );
    let fn_make = cb.canon_lift(cf_make, &[], ty_make);
    let fn_consume = cb.canon_lift(
        cf_consume,
        &[
            CanonOptEnc::Utf8,
            CanonOptEnc::Memory(mem0),
            CanonOptEnc::Realloc(realloc0),
        ],
        ty_consume,
    );
    cb.export_func("mk", fn_make);
    cb.export_func("go", fn_consume);

    let engine = Engine::new(&Config::new()).unwrap();
    let limits = ComponentLimits {
        max_string_bytes: 4,
        ..ComponentLimits::default()
    };
    let comp = NativeComponent::from_binary_with_limits(&engine, &cb.finish(), limits).unwrap();
    let linker = NativeComponentLinker::<()>::new(&engine).with_limits(limits);
    let mut store = Store::new(&engine, ());
    let inst = linker.instantiate(&mut store, &comp).unwrap();

    let Some(ComponentVal::Own(h)) = inst
        .call(&mut store, "mk", &[ComponentVal::U32(77)])
        .unwrap()
    else {
        panic!("expected own<R>");
    };

    // Pass `(own<R>, oversized_string)` -> fails on arg 1; arg 0's transfer MUST be rolled back!
    let err = inst
        .call(
            &mut store,
            "go",
            &[
                ComponentVal::Own(h),
                ComponentVal::String("exceeds-4-bytes".into()),
            ],
        )
        .unwrap_err();
    assert_eq!(
        component_error_kind(&err),
        Some(ComponentErrorKind::LimitExceeded)
    );
    {
        let table = inst.resources().lock().unwrap();
        assert!(
            table.contains(h.table_id),
            "caller's original own<R> handle must still be live after failed arg lowering"
        );
        assert_eq!(table.live_count(), 1, "no orphan handle may be leaked");
    }
    // Original handle remains valid and droppable afterward!
    inst.drop_resource(&mut store, h).unwrap();
    assert_eq!(inst.resources().lock().unwrap().live_count(), 0);

    // Part B: `canon lower` (guest -> host) with `(own<R>, oversized_string)`.
    let mut m_low = CoreMod::new();
    m_low.memory(1);
    m_low.export_memory("m");
    m_low.data(64, b"0123456789");
    let g_handle = m_low.global_i32_mut(0);
    let t_new = m_low.ty(&[], &[CORE_I32]);
    let t_sink = m_low.ty(&[CORE_I32, CORE_I32, CORE_I32], &[]);
    let t_void = m_low.ty(&[], &[]);
    let t_get = m_low.ty(&[], &[CORE_I32]);
    let imp_new = m_low.import_func("e", "n", t_new);
    let imp_sink = m_low.import_func("e", "s", t_sink);
    let t_drop = m_low.ty(&[CORE_I32], &[]);
    let imp_drop = m_low.import_func("e", "d", t_drop);

    // `tr()` allocates `h = mk()`, saves `h` in global, then calls `sink(h, 64, 10)` which traps.
    let mut trig_body = vec![0x10];
    push_leb_u32(&mut trig_body, imp_new);
    trig_body.push(0x24);
    push_leb_u32(&mut trig_body, g_handle);
    trig_body.push(0x23);
    push_leb_u32(&mut trig_body, g_handle);
    trig_body.push(0x41);
    push_leb_i32(&mut trig_body, 64);
    trig_body.extend_from_slice(&[0x41, 10, 0x10]);
    push_leb_u32(&mut trig_body, imp_sink);
    trig_body.push(0x0b);
    let f_trig = m_low.func(t_void, &[], trig_body);

    // `dr()` drops the saved handle `g_handle` if it is still valid!
    let mut drop_saved_body = vec![0x23];
    push_leb_u32(&mut drop_saved_body, g_handle);
    drop_saved_body.push(0x10);
    push_leb_u32(&mut drop_saved_body, imp_drop);
    drop_saved_body.push(0x0b);
    let f_drop_saved = m_low.func(t_void, &[], drop_saved_body);

    let mut get_saved_body = vec![0x23];
    push_leb_u32(&mut get_saved_body, g_handle);
    get_saved_body.push(0x0b);
    let f_get_saved = m_low.func(t_get, &[], get_saved_body);

    m_low.export_func("tr", f_trig);
    m_low.export_func("dr", f_drop_saved);
    m_low.export_func("gt", f_get_saved);

    let mut cb2 = CompBuilder::new();
    let imp_r2 = cb2.import_resource("r");
    let own_r2 = cb2.own_type(imp_r2);
    let ty_mk = cb2.func_type(&[], Some(ValTypeEnc::Idx(own_r2)));
    let imp_fn_mk = cb2.import_func("mk", ty_mk);
    let ty_sink = cb2.func_type(
        &[
            ("r", ValTypeEnc::Idx(own_r2)),
            ("s", ValTypeEnc::Prim(COMP_STRING)),
        ],
        None,
    );
    let imp_fn_sink = cb2.import_func("sink", ty_sink);
    let mut m_mem2 = CoreMod::new();
    m_mem2.memory(1);
    m_mem2.export_memory("m");
    m_mem2.data(64, b"0123456789");
    let m_mem2_idx = cb2.core_module(&m_mem2.finish());
    let ci_mem2 = cb2.instantiate_core(m_mem2_idx, &[]);
    let mem2 = cb2.alias_core_memory(ci_mem2, "m");

    let cf_new2 = cb2.canon_lower(imp_fn_mk, &[]);
    let cf_drop2 = cb2.canon_resource_drop(imp_r2);
    let cf_sink2 = cb2.canon_lower(imp_fn_sink, &[CanonOptEnc::Utf8, CanonOptEnc::Memory(mem2)]);
    let ci_env2 = cb2.core_instance_from_exports(&[
        ("n", 0x00, cf_new2),
        ("s", 0x00, cf_sink2),
        ("d", 0x00, cf_drop2),
    ]);
    let m_low_idx = cb2.core_module(&m_low.finish());
    let ci_low = cb2.instantiate_core(m_low_idx, &[("e", ci_env2)]);
    let cf_trig = cb2.alias_core_func(ci_low, "tr");
    let cf_drop_saved = cb2.alias_core_func(ci_low, "dr");
    let cf_get_saved = cb2.alias_core_func(ci_low, "gt");
    let ty_void = cb2.func_type(&[], None);
    let ty_get = cb2.func_type(&[], Some(ValTypeEnc::Prim(COMP_U32)));
    let fn_trig = cb2.canon_lift(cf_trig, &[], ty_void);
    let fn_drop_saved = cb2.canon_lift(cf_drop_saved, &[], ty_void);
    let fn_get_saved = cb2.canon_lift(cf_get_saved, &[], ty_get);
    cb2.export_func("tr", fn_trig);
    cb2.export_func("dr", fn_drop_saved);
    cb2.export_func("gt", fn_get_saved);

    let comp2 = NativeComponent::from_binary_with_limits(&engine, &cb2.finish(), limits).unwrap();
    let host_called = Arc::new(AtomicBool::new(false));
    let host_called_cb = Arc::clone(&host_called);
    let mut linker2 = NativeComponentLinker::<()>::new(&engine).with_limits(limits);
    let r2_id = linker2
        .define_resource("r", NativeResourceDestructor::None)
        .unwrap();
    linker2
        .func(
            "mk",
            ComponentFuncType::new(vec![], Some(ValType::Own(r2_id))),
            move |ctx, _args| {
                let h = ctx.with_resources(|res| res.new_host_own(r2_id, 55u32))?;
                Ok(Some(ComponentVal::Own(h)))
            },
        )
        .unwrap();
    linker2
        .func(
            "sink",
            ComponentFuncType::new(
                vec![
                    ("r".into(), ValType::Own(r2_id)),
                    ("s".into(), ValType::String),
                ],
                None,
            ),
            move |_ctx, _args| {
                host_called_cb.store(true, Ordering::SeqCst);
                Ok(None)
            },
        )
        .unwrap();

    let mut store2 = Store::new(&engine, ());
    let inst2 = linker2.instantiate(&mut store2, &comp2).unwrap();
    let low_err = inst2.call(&mut store2, "tr", &[]).unwrap_err();
    assert_eq!(
        component_error_kind(&low_err),
        Some(ComponentErrorKind::LimitExceeded)
    );
    assert!(
        !host_called.load(Ordering::SeqCst),
        "host callee must not run when arg lifting fails"
    );
    let Some(ComponentVal::U32(saved_id)) = inst2.call(&mut store2, "gt", &[]).unwrap() else {
        panic!("expected saved handle id");
    };
    {
        let table = inst2.resources().lock().unwrap();
        assert!(
            table.contains(saved_id),
            "guest's own<R> handle must be restored when lowered call fails during arg lifting"
        );
        assert_eq!(table.live_count(), 1);
    }
    inst2.call(&mut store2, "dr", &[]).unwrap();
    assert_eq!(inst2.resources().lock().unwrap().live_count(), 0);
}

/// Finding 3: Invalid `post-return`, `cabi_realloc`, and lifted core function signatures must be
/// rejected at instantiation time BEFORE any component function is called.
#[test]
fn canonical_function_signatures_validated_at_instantiation() {
    let engine = Engine::new(&Config::new()).unwrap();
    let linker = NativeComponentLinker::<()>::new(&engine);

    // 3A: Invalid `post-return` signature (`(i32) -> (i32)` instead of `(i32) -> ()`).
    {
        let mut cm = CoreMod::new();
        cm.memory(1);
        cm.export_memory("memory");
        let t_f = cm.ty(&[], &[CORE_I32]);
        let f_main = cm.func(t_f, &[], vec![0x41, 0, 0x0b]);
        let t_bad_pr = cm.ty(&[CORE_I32], &[CORE_I32]); // MUST be -> ()
        let f_bad_pr = cm.func(t_bad_pr, &[], vec![0x20, 0, 0x0b]);
        cm.export_func("f", f_main);
        cm.export_func("bad_pr", f_bad_pr);

        let mut cb = CompBuilder::new();
        let m0 = cb.core_module(&cm.finish());
        let ci0 = cb.instantiate_core(m0, &[]);
        let mem0 = cb.alias_core_memory(ci0, "memory");
        let cf_f = cb.alias_core_func(ci0, "f");
        let cf_pr = cb.alias_core_func(ci0, "bad_pr");
        let ty_f = cb.func_type(&[], Some(ValTypeEnc::Prim(COMP_U32)));
        let fn_f = cb.canon_lift(
            cf_f,
            &[CanonOptEnc::Memory(mem0), CanonOptEnc::PostReturn(cf_pr)],
            ty_f,
        );
        cb.export_func("f", fn_f);

        let comp = NativeComponent::from_binary(&engine, &cb.finish()).unwrap();
        let mut store = Store::new(&engine, ());
        let err = linker.instantiate(&mut store, &comp).unwrap_err();
        assert_eq!(
            component_error_kind(&err),
            Some(ComponentErrorKind::Validation),
            "invalid post-return signature must fail at instantiation: {err:?}"
        );
    }

    // 3B: Invalid `cabi_realloc` signature (`(i32, i32) -> (i32)`) on `canon lift`.
    {
        let mut cm = CoreMod::new();
        cm.memory(1);
        cm.export_memory("memory");
        let t_bad_realloc = cm.ty(&[CORE_I32, CORE_I32], &[CORE_I32]);
        let f_bad_realloc = cm.func(t_bad_realloc, &[], vec![0x41, 0, 0x0b]);
        let t_f = cm.ty(&[CORE_I32, CORE_I32], &[]);
        let f_main = cm.func(t_f, &[], vec![0x0b]);
        cm.export_func("bad_realloc", f_bad_realloc);
        cm.export_func("f", f_main);

        let mut cb = CompBuilder::new();
        let m0 = cb.core_module(&cm.finish());
        let ci0 = cb.instantiate_core(m0, &[]);
        let mem0 = cb.alias_core_memory(ci0, "memory");
        let cf_realloc = cb.alias_core_func(ci0, "bad_realloc");
        let cf_f = cb.alias_core_func(ci0, "f");
        let ty_f = cb.func_type(&[("s", ValTypeEnc::Prim(COMP_STRING))], None);
        let fn_f = cb.canon_lift(
            cf_f,
            &[
                CanonOptEnc::Utf8,
                CanonOptEnc::Memory(mem0),
                CanonOptEnc::Realloc(cf_realloc),
            ],
            ty_f,
        );
        cb.export_func("f", fn_f);

        let comp = NativeComponent::from_binary(&engine, &cb.finish()).unwrap();
        let mut store = Store::new(&engine, ());
        let err = linker.instantiate(&mut store, &comp).unwrap_err();
        assert_eq!(
            component_error_kind(&err),
            Some(ComponentErrorKind::Validation),
            "invalid cabi_realloc signature on canon lift must fail at instantiation: {err:?}"
        );
    }

    // 3C: Invalid `cabi_realloc` signature on `canon lower`.
    {
        let mut cm = CoreMod::new();
        cm.memory(1);
        cm.export_memory("memory");
        let t_bad_realloc = cm.ty(&[CORE_I32, CORE_I32, CORE_I32, CORE_I32], &[]); // missing i32 result!
        let f_bad_realloc = cm.func(t_bad_realloc, &[], vec![0x0b]);
        cm.export_func("bad_realloc", f_bad_realloc);

        let mut cb = CompBuilder::new();
        let ty_imp = cb.func_type(&[], Some(ValTypeEnc::Prim(COMP_STRING)));
        let fn_imp = cb.import_func("get-str", ty_imp);
        let m0 = cb.core_module(&cm.finish());
        let ci0 = cb.instantiate_core(m0, &[]);
        let mem0 = cb.alias_core_memory(ci0, "memory");
        let cf_realloc = cb.alias_core_func(ci0, "bad_realloc");
        let _cf_low = cb.canon_lower(
            fn_imp,
            &[
                CanonOptEnc::Utf8,
                CanonOptEnc::Memory(mem0),
                CanonOptEnc::Realloc(cf_realloc),
            ],
        );

        let comp = NativeComponent::from_binary(&engine, &cb.finish()).unwrap();
        let mut l2 = NativeComponentLinker::<()>::new(&engine);
        l2.func(
            "get-str",
            ComponentFuncType::new(vec![], Some(ValType::String)),
            |_ctx, _args| Ok(Some(ComponentVal::String("hi".into()))),
        )
        .unwrap();
        let mut store = Store::new(&engine, ());
        let err = l2.instantiate(&mut store, &comp).unwrap_err();
        assert_eq!(
            component_error_kind(&err),
            Some(ComponentErrorKind::Validation),
            "invalid cabi_realloc signature on canon lower must fail at instantiation: {err:?}"
        );
    }

    // 3D: Mismatched lifted core target signature (`(i64) -> (i32)` lifted as `(u32) -> u32`).
    {
        let mut cm = CoreMod::new();
        let t_wrong = cm.ty(&[CORE_I64], &[CORE_I32]);
        let f_wrong = cm.func(t_wrong, &[], vec![0x41, 0, 0x0b]);
        cm.export_func("wrong", f_wrong);

        let mut cb = CompBuilder::new();
        let m0 = cb.core_module(&cm.finish());
        let ci0 = cb.instantiate_core(m0, &[]);
        let cf_wrong = cb.alias_core_func(ci0, "wrong");
        let ty_u32 = cb.func_type(
            &[("x", ValTypeEnc::Prim(COMP_U32))],
            Some(ValTypeEnc::Prim(COMP_U32)),
        );
        let fn_wrong = cb.canon_lift(cf_wrong, &[], ty_u32);
        cb.export_func("wrong", fn_wrong);

        let comp = NativeComponent::from_binary(&engine, &cb.finish()).unwrap();
        let mut store = Store::new(&engine, ());
        let err = linker.instantiate(&mut store, &comp).unwrap_err();
        assert_eq!(
            component_error_kind(&err),
            Some(ComponentErrorKind::Validation),
            "mismatched lifted core target signature must fail at instantiation: {err:?}"
        );
    }
}

/// Finding 4: An imported instance declaring an `(eq ...)` type export must fail instantiation
/// when the host instance omits that type export (or provides a non-equal type).
#[test]
fn imported_instance_must_provide_required_equality_bound_type_exports() {
    let mut cb = CompBuilder::new();
    // Instance type:
    //   decl 0: local type 0 = record { x: u32 }
    //   decl 1: export "point" (type (eq 0))
    let mut decl_t0 = vec![0x01, 0x72, 0x01]; // InstanceTypeDecl::Type, Record(1 field)
    push_str(&mut decl_t0, "x");
    decl_t0.push(COMP_U32);
    let mut decl_exp = vec![0x04, 0x00]; // InstanceTypeDecl::Export, plain kebab name
    push_str(&mut decl_exp, "point");
    decl_exp.extend_from_slice(&[0x03, 0x00]); // ExternDesc::Type(TypeBound::Eq(0))
    push_leb_u32(&mut decl_exp, 0);

    let inst_ty = cb.instance_type(&[decl_t0, decl_exp]);
    let _imp = cb.import_interface("demo:types/iface@0.1.0", inst_ty);

    let engine = Engine::new(&Config::new()).unwrap();
    let comp = NativeComponent::from_binary(&engine, &cb.finish()).unwrap();

    // 1. Empty host instance omits "point" -> MUST fail instantiation with Link error!
    {
        let mut linker = NativeComponentLinker::<()>::new(&engine);
        let _ = linker.instance("demo:types/iface@0.1.0");
        let mut store = Store::new(&engine, ());
        let err = linker.instantiate(&mut store, &comp).unwrap_err();
        assert_eq!(component_error_kind(&err), Some(ComponentErrorKind::Link));
    }

    // 2. Host instance exports wrong type under "point" -> MUST fail instantiation with Link error!
    {
        let mut linker = NativeComponentLinker::<()>::new(&engine);
        linker
            .instance("demo:types/iface@0.1.0")
            .ty("point", ComponentType::Val(ValType::U64));
        let mut store = Store::new(&engine, ());
        let err = linker.instantiate(&mut store, &comp).unwrap_err();
        assert_eq!(component_error_kind(&err), Some(ComponentErrorKind::Link));
    }

    // 3. Host instance exports exact matching record type -> SUCCEEDS!
    {
        let mut linker = NativeComponentLinker::<()>::new(&engine);
        linker.instance("demo:types/iface@0.1.0").ty(
            "point",
            ComponentType::Val(ValType::Record(vec![("x".into(), ValType::U32)])),
        );
        let mut store = Store::new(&engine, ());
        assert!(linker.instantiate(&mut store, &comp).is_ok());
    }
}

/// Finding 5: Component-specific `max_list_elements` and `max_string_bytes` set on
/// `NativeComponent::from_binary_with_limits` must be intersected (not overwritten) when
/// instantiating with a default `NativeComponentLinker`.
#[test]
fn component_specific_list_and_string_limits_preserved_at_instantiation() {
    let mut cm = CoreMod::new();
    cm.memory(1);
    cm.export_memory("m");
    let r_idx = cm.add_bump_realloc(1024);
    cm.export_func("r", r_idx);
    let t_two = cm.ty(&[CORE_I32, CORE_I32], &[CORE_I32]);
    let f_len = cm.func(t_two, &[], vec![0x20, 1, 0x0b]);
    cm.export_func("l", f_len);

    let mut cb = CompBuilder::new();
    let m0 = cb.core_module(&cm.finish());
    let ci0 = cb.instantiate_core(m0, &[]);
    let mem0 = cb.alias_core_memory(ci0, "m");
    let realloc0 = cb.alias_core_func(ci0, "r");
    let cf_len = cb.alias_core_func(ci0, "l");

    let list_u32 = cb.list_type(ValTypeEnc::Prim(COMP_U32));
    let ty_list = cb.func_type(
        &[("xs", ValTypeEnc::Idx(list_u32))],
        Some(ValTypeEnc::Prim(COMP_U32)),
    );
    let ty_str = cb.func_type(
        &[("s", ValTypeEnc::Prim(COMP_STRING))],
        Some(ValTypeEnc::Prim(COMP_U32)),
    );
    let opts = [
        CanonOptEnc::Utf8,
        CanonOptEnc::Memory(mem0),
        CanonOptEnc::Realloc(realloc0),
    ];
    let fn_list = cb.canon_lift(cf_len, &opts, ty_list);
    let fn_str = cb.canon_lift(cf_len, &opts, ty_str);
    cb.export_func("ll", fn_list);
    cb.export_func("sl", fn_str);

    let engine = Engine::new(&Config::new()).unwrap();
    let strict_limits = ComponentLimits {
        max_list_elements: 1,
        max_string_bytes: 4,
        ..ComponentLimits::default()
    };
    let comp =
        NativeComponent::from_binary_with_limits(&engine, &cb.finish(), strict_limits).unwrap();
    // Default linker has default generous caps (1_000_000 / 16 MiB); component caps must win!
    let default_linker = NativeComponentLinker::<()>::new(&engine);
    let mut store = Store::new(&engine, ());
    let inst = default_linker.instantiate(&mut store, &comp).unwrap();

    // Within limits: 1-element list and 4-byte string succeed.
    assert_eq!(
        inst.call(
            &mut store,
            "ll",
            &[ComponentVal::List(vec![ComponentVal::U32(9)])],
        )
        .unwrap(),
        Some(ComponentVal::U32(1))
    );
    assert_eq!(
        inst.call(&mut store, "sl", &[ComponentVal::String("abcd".into())])
            .unwrap(),
        Some(ComponentVal::U32(4))
    );

    // Exceeding component limits: 2-element list and 5-byte string must fail with LimitExceeded!
    let list_err = inst
        .call(
            &mut store,
            "ll",
            &[ComponentVal::List(vec![
                ComponentVal::U32(1),
                ComponentVal::U32(2),
            ])],
        )
        .unwrap_err();
    assert_eq!(
        component_error_kind(&list_err),
        Some(ComponentErrorKind::LimitExceeded)
    );

    let str_err = inst
        .call(&mut store, "sl", &[ComponentVal::String("abcde".into())])
        .unwrap_err();
    assert_eq!(
        component_error_kind(&str_err),
        Some(ComponentErrorKind::LimitExceeded)
    );
}

/// Finding 6: Compact Latin-1 strings under `latin1+utf16` encoding must require alignment 2 on
/// BOTH lift (odd pointer traps) and lower (`cabi_realloc` receives `align == 2`).
#[test]
fn latin1_utf16_compact_strings_enforce_alignment_2() {
    let engine = Engine::new(&Config::new()).unwrap();

    // Part A: Lift traps on odd pointer for compact Latin-1 string under `latin1+utf16`.
    {
        let mut store = Store::new(&engine, ());
        let mem = Memory::new(&mut store, MemoryType::new(1, Some(1))).unwrap();
        // Write "abc" at odd address 101 and at even address 102.
        mem.write(&mut store, 101, b"abc").unwrap();
        mem.write(&mut store, 102, b"abc").unwrap();
        // Write string descriptor (ptr=101, len=3) at 0 and (ptr=102, len=3) at 16.
        mem.write(&mut store, 0, &101u32.to_le_bytes()).unwrap();
        mem.write(&mut store, 4, &3u32.to_le_bytes()).unwrap();
        mem.write(&mut store, 16, &102u32.to_le_bytes()).unwrap();
        mem.write(&mut store, 20, &3u32.to_le_bytes()).unwrap();

        let opts = NativeCanonOptions {
            encoding: StringEncoding::Latin1Utf16,
            memory: Some(mem),
            ..NativeCanonOptions::default()
        };
        let table = Arc::new(Mutex::new(ResourceTable::default()));
        let mut scope = CallBorrowScope::new();

        let odd_err =
            load_from_memory(&store, &opts, &table, &mut scope, 0, &ValType::String).unwrap_err();
        assert_eq!(
            component_error_kind(&odd_err),
            Some(ComponentErrorKind::CanonicalAbi),
            "odd pointer in latin1+utf16 lift must trap"
        );
        let ok = load_from_memory(&store, &opts, &table, &mut scope, 16, &ValType::String).unwrap();
        assert_eq!(ok, ComponentVal::String("abc".into()));
    }

    // Part B: Lower passes `align == 2` to `cabi_realloc` for compact Latin-1 string.
    {
        let mut cm = CoreMod::new();
        cm.memory(1);
        cm.export_memory("memory");
        let g_last_align = cm.global_i32_mut(0);
        // Custom cabi_realloc(old_ptr, old_size, align, new_size) -> stores `align` into global
        // and returns aligned pointer 256.
        let t_realloc = cm.ty(&[CORE_I32, CORE_I32, CORE_I32, CORE_I32], &[CORE_I32]);
        let mut r_body = vec![0x20, 2, 0x24];
        push_leb_u32(&mut r_body, g_last_align);
        r_body.push(0x41);
        push_leb_i32(&mut r_body, 256);
        r_body.push(0x0b);
        let f_realloc = cm.func(t_realloc, &[], r_body);
        cm.export_func("cabi_realloc", f_realloc);

        let t_take = cm.ty(&[CORE_I32, CORE_I32], &[CORE_I32]);
        let mut take_body = vec![0x23];
        push_leb_u32(&mut take_body, g_last_align);
        take_body.push(0x0b);
        let f_take = cm.func(t_take, &[], take_body);
        cm.export_func("take", f_take);

        let mut cb = CompBuilder::new();
        let m0 = cb.core_module(&cm.finish());
        let ci0 = cb.instantiate_core(m0, &[]);
        let mem0 = cb.alias_core_memory(ci0, "memory");
        let realloc0 = cb.alias_core_func(ci0, "cabi_realloc");
        let cf_take = cb.alias_core_func(ci0, "take");
        let ty_take = cb.func_type(
            &[("s", ValTypeEnc::Prim(COMP_STRING))],
            Some(ValTypeEnc::Prim(COMP_U32)),
        );
        let fn_take = cb.canon_lift(
            cf_take,
            &[
                CanonOptEnc::Latin1Utf16,
                CanonOptEnc::Memory(mem0),
                CanonOptEnc::Realloc(realloc0),
            ],
            ty_take,
        );
        cb.export_func("take", fn_take);

        let comp = NativeComponent::from_binary(&engine, &cb.finish()).unwrap();
        let linker = NativeComponentLinker::<()>::new(&engine);
        let mut store = Store::new(&engine, ());
        let inst = linker.instantiate(&mut store, &comp).unwrap();

        let align_seen = inst
            .call(
                &mut store,
                "take",
                &[ComponentVal::String("caf\u{e9}".into())],
            )
            .unwrap();
        assert_eq!(
            align_seen,
            Some(ComponentVal::U32(2)),
            "compact Latin-1 lower under latin1+utf16 must pass align=2 to cabi_realloc"
        );
    }
}

/// Finding 7: Guest-lowered `open-at` must SUCCEED when filling the exact last `ResourceTable`
/// slot (capacity-neutral `transfer_own`), AND if writing the lowered return area traps OOB, the
/// newly opened descriptor and its host OS FD must be dropped cleanly with zero leak.
#[test]
fn wasi_p2_open_at_succeeds_at_exact_handle_limit_and_does_not_leak_fd_on_retptr_trap() {
    let dir = temp_dir("open_at_cap_and_leak");
    fs::write(dir.join("a.txt"), b"hello-cap").unwrap();

    // Build a component whose guest core module calls lowered `get-directories` and lowered
    // `open-at` directly, taking `retptr: u32` as a parameter so we can test both valid and OOB
    // return pointers!
    let mut m_mem = CoreMod::new();
    m_mem.memory(1);
    m_mem.export_memory("memory");
    m_mem.add_bump_realloc(1024);
    m_mem.data(64, b"a.txt");

    let mut m_app = CoreMod::new();
    let t_get_dirs = m_app.ty(&[CORE_I32], &[]);
    let t_open_at = m_app.ty(
        &[
            CORE_I32, CORE_I32, CORE_I32, CORE_I32, CORE_I32, CORE_I32, CORE_I32,
        ],
        &[],
    );
    let t_drop = m_app.ty(&[CORE_I32], &[]);
    let t_init = m_app.ty(&[], &[CORE_I32]);
    let t_open_to = m_app.ty(&[CORE_I32, CORE_I32], &[]);
    let t_drop_fn = m_app.ty(&[CORE_I32], &[]);

    let imp_get_dirs = m_app.import_func("wasi", "get_dirs", t_get_dirs);
    let imp_open_at = m_app.import_func("wasi", "open_at", t_open_at);
    let imp_drop = m_app.import_func("wasi", "drop_desc", t_drop);
    let t_mem_ptr = m_app.ty(&[CORE_I32], &[CORE_I32]);
    let imp_mem_ptr = m_app.import_func("mem", "read_u32", t_mem_ptr);

    // init_preopen() -> preopen handle id: calls get_dirs(retptr=256), reads list ptr at [256],
    // reads first tuple's descriptor handle at [list_ptr].
    let mut init_body = vec![0x41];
    push_leb_i32(&mut init_body, 256);
    init_body.push(0x10);
    push_leb_u32(&mut init_body, imp_get_dirs);
    init_body.push(0x41);
    push_leb_i32(&mut init_body, 256);
    init_body.push(0x10);
    push_leb_u32(&mut init_body, imp_mem_ptr);
    init_body.push(0x10);
    push_leb_u32(&mut init_body, imp_mem_ptr);
    init_body.push(0x0b);
    let f_init = m_app.func(t_init, &[], init_body);

    // open_into(dir_h, retptr): calls open_at(dir_h, 0, ptr=64, len=5, oflags=0, dflags=1, retptr)
    let mut open_body = vec![0x20, 0, 0x41, 0, 0x41];
    push_leb_i32(&mut open_body, 64);
    open_body.extend_from_slice(&[0x41, 5, 0x41, 0, 0x41, 1, 0x20, 1, 0x10]);
    push_leb_u32(&mut open_body, imp_open_at);
    open_body.push(0x0b);
    let f_open_into = m_app.func(t_open_to, &[], open_body);

    // drop_h(h): calls drop_desc(h)
    let mut drop_body = vec![0x20, 0, 0x10];
    push_leb_u32(&mut drop_body, imp_drop);
    drop_body.push(0x0b);
    let f_drop_h = m_app.func(t_drop_fn, &[], drop_body);

    // read_u32 helper in m_mem so m_app can read linear memory at arbitrary address
    let t_ru32 = m_mem.ty(&[CORE_I32], &[CORE_I32]);
    let f_ru32 = m_mem.func(t_ru32, &[], vec![0x20, 0, 0x28, 0x02, 0x00, 0x0b]);
    m_mem.export_func("read_u32", f_ru32);

    m_app.export_func("init_preopen", f_init);
    m_app.export_func("open_into", f_open_into);
    m_app.export_func("drop_h", f_drop_h);

    let mut cb = CompBuilder::new();
    let empty_ty = cb.empty_instance_type();
    let mut exp_desc_decl = vec![0x04, 0x00];
    push_str(&mut exp_desc_decl, "descriptor");
    exp_desc_decl.extend_from_slice(&[0x03, 0x01]);
    let preopens_ty = cb.instance_type(&[exp_desc_decl]);

    let inst_pre = cb.import_interface(WASI_FILESYSTEM_PREOPENS, preopens_ty);
    let inst_fs = cb.import_interface(WASI_FILESYSTEM_TYPES, empty_ty);
    let desc_ty = cb.alias_instance_type(inst_pre, "descriptor");
    let fn_get_dirs = cb.alias_instance_func(inst_pre, "get-directories");
    let fn_open_at = cb.alias_instance_func(inst_fs, "[method]descriptor.open-at");

    let m0 = cb.core_module(&m_mem.finish());
    let ci0 = cb.instantiate_core(m0, &[]);
    let mem0 = cb.alias_core_memory(ci0, "memory");
    let realloc0 = cb.alias_core_func(ci0, "cabi_realloc");
    let cf_ru32 = cb.alias_core_func(ci0, "read_u32");

    let cf_get_dirs = cb.canon_lower(
        fn_get_dirs,
        &[
            CanonOptEnc::Utf8,
            CanonOptEnc::Memory(mem0),
            CanonOptEnc::Realloc(realloc0),
        ],
    );
    let cf_open_at = cb.canon_lower(
        fn_open_at,
        &[
            CanonOptEnc::Utf8,
            CanonOptEnc::Memory(mem0),
            CanonOptEnc::Realloc(realloc0),
        ],
    );
    let cf_drop_desc = cb.canon_resource_drop(desc_ty);

    let ci_wasi = cb.core_instance_from_exports(&[
        ("get_dirs", 0x00, cf_get_dirs),
        ("open_at", 0x00, cf_open_at),
        ("drop_desc", 0x00, cf_drop_desc),
    ]);
    let ci_mem_fns = cb.core_instance_from_exports(&[("read_u32", 0x00, cf_ru32)]);
    let m1 = cb.core_module(&m_app.finish());
    let ci1 = cb.instantiate_core(m1, &[("wasi", ci_wasi), ("mem", ci_mem_fns)]);

    let cf_init = cb.alias_core_func(ci1, "init_preopen");
    let cf_open_into = cb.alias_core_func(ci1, "open_into");
    let cf_drop_h = cb.alias_core_func(ci1, "drop_h");

    let ty_init = cb.func_type(&[], Some(ValTypeEnc::Prim(COMP_U32)));
    let ty_open_into = cb.func_type(
        &[
            ("dir", ValTypeEnc::Prim(COMP_U32)),
            ("retptr", ValTypeEnc::Prim(COMP_U32)),
        ],
        None,
    );
    let ty_drop_h = cb.func_type(&[("h", ValTypeEnc::Prim(COMP_U32))], None);
    let ty_read_u32 = cb.func_type(
        &[("addr", ValTypeEnc::Prim(COMP_U32))],
        Some(ValTypeEnc::Prim(COMP_U32)),
    );

    let fn_init = cb.canon_lift(cf_init, &[], ty_init);
    let fn_open_into = cb.canon_lift(cf_open_into, &[], ty_open_into);
    let fn_drop_h = cb.canon_lift(cf_drop_h, &[], ty_drop_h);
    let fn_read_u32 = cb.canon_lift(cf_ru32, &[], ty_read_u32);
    cb.export_func("init-preopen", fn_init);
    cb.export_func("open-into", fn_open_into);
    cb.export_func("drop-h", fn_drop_h);
    cb.export_func("read-u32", fn_read_u32);

    let engine = Engine::new(&Config::new()).unwrap();
    let limits = ComponentLimits {
        max_resource_handles: 2, // 1 preopen + 1 opened file = exact threshold!
        ..ComponentLimits::default()
    };
    let comp = NativeComponent::from_binary_with_limits(&engine, &cb.finish(), limits).unwrap();
    let mut linker = NativeComponentLinker::<WasiHostCtx>::new(&engine).with_limits(limits);
    add_wasi_p2_to_linker(&mut linker, |ctx| ctx).unwrap();

    let mut b = WasiHostCtxBuilder::new();
    b.preopened_dir(&dir, "/dir", DirPerms::READ, FilePerms::READ)
        .unwrap();
    let mut store = Store::new(&engine, b.build());
    let inst = linker.instantiate(&mut store, &comp).unwrap();

    // Slot 1/2: acquire preopen descriptor.
    let Some(ComponentVal::U32(dir_h)) = inst.call(&mut store, "init-preopen", &[]).unwrap() else {
        panic!("expected preopen handle id");
    };
    assert_eq!(inst.resources().lock().unwrap().live_count(), 1);

    // Part A: Slot 2/2 via lowered `open-at` with valid retptr=512 MUST SUCCEED (capacity-neutral transfer_own)!
    inst.call(
        &mut store,
        "open-into",
        &[ComponentVal::U32(dir_h), ComponentVal::U32(512)],
    )
    .unwrap();
    assert_eq!(inst.resources().lock().unwrap().live_count(), 2);
    // Read Result discriminant (0 = Ok) at 512 and opened file handle at 516.
    assert_eq!(
        inst.call(&mut store, "read-u32", &[ComponentVal::U32(512)])
            .unwrap(),
        Some(ComponentVal::U32(0))
    );
    let Some(ComponentVal::U32(file_h)) = inst
        .call(&mut store, "read-u32", &[ComponentVal::U32(516)])
        .unwrap()
    else {
        panic!("expected opened file handle");
    };
    inst.call(&mut store, "drop-h", &[ComponentVal::U32(file_h)])
        .unwrap();
    assert_eq!(inst.resources().lock().unwrap().live_count(), 1);

    // Part B: Lowered `open-at` with OOB retptr traps cleanly AND drops the newly returned
    // descriptor (running its store-aware `fd_close` destructor -> zero handle or OS FD leak)!
    #[cfg(target_os = "linux")]
    let count_test_file_fds = || -> usize {
        let target_file = dir.join("a.txt");
        let target_canon = fs::canonicalize(&target_file).unwrap_or_else(|_| target_file.clone());
        fs::read_dir("/proc/self/fd")
            .unwrap()
            .flatten()
            .filter(|entry| {
                fs::read_link(entry.path())
                    .ok()
                    .is_some_and(|link| link == target_file || link == target_canon)
            })
            .count()
    };

    #[cfg(target_os = "linux")]
    assert_eq!(count_test_file_fds(), 0);

    for _ in 0..32 {
        let err = inst
            .call(
                &mut store,
                "open-into",
                &[ComponentVal::U32(dir_h), ComponentVal::U32(0xFFFF_FF00)],
            )
            .unwrap_err();
        assert_eq!(
            component_error_kind(&err),
            Some(ComponentErrorKind::CanonicalAbi)
        );
        assert_eq!(
            inst.resources().lock().unwrap().live_count(),
            1,
            "failed return-area lowering must drop newly created descriptor handle"
        );
    }

    #[cfg(target_os = "linux")]
    assert_eq!(
        count_test_file_fds(),
        0,
        "OOB return-area traps leaked OS FDs for test file"
    );

    // Subsequent valid open-at still succeeds!
    inst.call(
        &mut store,
        "open-into",
        &[ComponentVal::U32(dir_h), ComponentVal::U32(512)],
    )
    .unwrap();
    assert_eq!(inst.resources().lock().unwrap().live_count(), 2);
    #[cfg(target_os = "linux")]
    assert_eq!(
        count_test_file_fds(),
        1,
        "valid open-into must hold exactly one OS FD for test file"
    );

    let _ = fs::remove_dir_all(&dir);
}

/// Finding 8: Derived streams (`read-via-stream`, `write-via-stream`, `append-via-stream`,
/// `read-directory`) retain a reference count on the underlying WASI P1 FD so dropping the parent
/// `descriptor` resource keeps the derived stream functional and closes the FD cleanly when the
/// stream drops.
#[test]
fn wasi_p2_derived_streams_survive_parent_descriptor_drop_and_close_fd_cleanly() {
    let dir = temp_dir("derived_streams_refcount");
    fs::write(dir.join("hello.txt"), b"Hello, refcounted stream!").unwrap();
    let sub = dir.join("sub");
    fs::create_dir_all(&sub).unwrap();
    fs::write(sub.join("one.txt"), b"1").unwrap();
    fs::write(sub.join("two.txt"), b"2").unwrap();

    let engine = Engine::new(&Config::new()).unwrap();
    let comp = NativeComponent::from_binary(&engine, &build_wasi_p2_reexport_component()).unwrap();
    let mut linker = NativeComponentLinker::<WasiHostCtx>::new(&engine);
    add_wasi_p2_to_linker(&mut linker, |ctx| ctx).unwrap();

    let mut b = WasiHostCtxBuilder::new();
    b.preopened_dir(&dir, "/work", DirPerms::all(), FilePerms::all())
        .unwrap();
    let mut store = Store::new(&engine, b.build());
    let inst = linker.instantiate(&mut store, &comp).unwrap();

    let Some(ComponentVal::List(preopens)) = inst
        .call_interface(&mut store, WASI_FILESYSTEM_PREOPENS, "get-directories", &[])
        .unwrap()
    else {
        panic!("expected preopens");
    };
    let ComponentVal::Tuple(pair) = &preopens[0] else {
        panic!("expected tuple");
    };
    let ComponentVal::Own(preopen_h) = pair[0] else {
        panic!("expected descriptor");
    };

    // A. `read-via-stream`: drop parent descriptor BEFORE reading stream!
    let Some(ComponentVal::Result(Ok(Some(fh_box)))) = inst
        .call_interface(
            &mut store,
            WASI_FILESYSTEM_TYPES,
            "[method]descriptor.open-at",
            &[
                ComponentVal::Own(preopen_h),
                ComponentVal::flags_u32(0),
                ComponentVal::String("hello.txt".into()),
                ComponentVal::flags_u32(0),
                ComponentVal::flags_u32(1), // read
            ],
        )
        .unwrap()
    else {
        panic!("open-at hello.txt failed");
    };
    let ComponentVal::Own(file_h) = *fh_box else {
        panic!("expected own<descriptor>");
    };
    let Some(ComponentVal::Result(Ok(Some(in_box)))) = inst
        .call_interface(
            &mut store,
            WASI_FILESYSTEM_TYPES,
            "[method]descriptor.read-via-stream",
            &[ComponentVal::Own(file_h), ComponentVal::U64(0)],
        )
        .unwrap()
    else {
        panic!("read-via-stream failed");
    };
    let ComponentVal::Own(in_h) = *in_box else {
        panic!("expected own<input-stream>");
    };

    // Drop parent descriptor now!
    inst.drop_resource(&mut store, file_h).unwrap();
    assert_eq!(inst.resources().lock().unwrap().live_count(), 2); // preopen + input-stream

    let Some(ComponentVal::Result(Ok(Some(data)))) = inst
        .call_interface(
            &mut store,
            WASI_IO_STREAMS,
            "[method]input-stream.blocking-read",
            &[ComponentVal::Own(in_h), ComponentVal::U64(64)],
        )
        .unwrap()
    else {
        panic!("reading derived input-stream after parent descriptor drop failed");
    };
    assert_eq!(data.as_bytes().unwrap(), b"Hello, refcounted stream!");
    inst.drop_resource(&mut store, in_h).unwrap();
    assert_eq!(inst.resources().lock().unwrap().live_count(), 1);

    // B. `write-via-stream` and `append-via-stream`: drop parent descriptor BEFORE writing!
    let Some(ComponentVal::Result(Ok(Some(wh_box)))) = inst
        .call_interface(
            &mut store,
            WASI_FILESYSTEM_TYPES,
            "[method]descriptor.open-at",
            &[
                ComponentVal::Own(preopen_h),
                ComponentVal::flags_u32(0),
                ComponentVal::String("out.txt".into()),
                ComponentVal::flags_u32(1 | 8), // create | truncate
                ComponentVal::flags_u32(1 | 2), // read | write
            ],
        )
        .unwrap()
    else {
        panic!("open-at out.txt failed");
    };
    let ComponentVal::Own(out_file_h) = *wh_box else {
        panic!("expected own<descriptor>");
    };
    let Some(ComponentVal::Result(Ok(Some(ws_box)))) = inst
        .call_interface(
            &mut store,
            WASI_FILESYSTEM_TYPES,
            "[method]descriptor.write-via-stream",
            &[ComponentVal::Own(out_file_h), ComponentVal::U64(0)],
        )
        .unwrap()
    else {
        panic!("write-via-stream failed");
    };
    let ComponentVal::Own(ws_h) = *ws_box else {
        panic!("expected own<output-stream>");
    };
    let Some(ComponentVal::Result(Ok(Some(as_box)))) = inst
        .call_interface(
            &mut store,
            WASI_FILESYSTEM_TYPES,
            "[method]descriptor.append-via-stream",
            &[ComponentVal::Own(out_file_h)],
        )
        .unwrap()
    else {
        panic!("append-via-stream failed");
    };
    let ComponentVal::Own(as_h) = *as_box else {
        panic!("expected own<output-stream>");
    };

    // Drop parent descriptor while BOTH derived output streams are still active!
    inst.drop_resource(&mut store, out_file_h).unwrap();
    assert!(matches!(
        inst.call_interface(
            &mut store,
            WASI_IO_STREAMS,
            "[method]output-stream.blocking-write-and-flush",
            &[ComponentVal::Own(ws_h), ComponentVal::bytes(b"first-")],
        )
        .unwrap(),
        Some(ComponentVal::Result(Ok(_)))
    ));
    inst.drop_resource(&mut store, ws_h).unwrap();

    // Append stream must STILL work after both parent descriptor and write stream dropped!
    assert!(matches!(
        inst.call_interface(
            &mut store,
            WASI_IO_STREAMS,
            "[method]output-stream.blocking-write-and-flush",
            &[ComponentVal::Own(as_h), ComponentVal::bytes(b"second")],
        )
        .unwrap(),
        Some(ComponentVal::Result(Ok(_)))
    ));
    inst.drop_resource(&mut store, as_h).unwrap();
    assert_eq!(fs::read(dir.join("out.txt")).unwrap(), b"first-second");

    // C. `read-directory`: drop opened subdir descriptor BEFORE iterating directory entries!
    let Some(ComponentVal::Result(Ok(Some(sub_box)))) = inst
        .call_interface(
            &mut store,
            WASI_FILESYSTEM_TYPES,
            "[method]descriptor.open-at",
            &[
                ComponentVal::Own(preopen_h),
                ComponentVal::flags_u32(0),
                ComponentVal::String("sub".into()),
                ComponentVal::flags_u32(2), // directory
                ComponentVal::flags_u32(1), // read
            ],
        )
        .unwrap()
    else {
        panic!("open-at sub failed");
    };
    let ComponentVal::Own(sub_h) = *sub_box else {
        panic!("expected own<descriptor>");
    };
    let Some(ComponentVal::Result(Ok(Some(ds_box)))) = inst
        .call_interface(
            &mut store,
            WASI_FILESYSTEM_TYPES,
            "[method]descriptor.read-directory",
            &[ComponentVal::Own(sub_h)],
        )
        .unwrap()
    else {
        panic!("read-directory failed");
    };
    let ComponentVal::Own(ds_h) = *ds_box else {
        panic!("expected own<directory-entry-stream>");
    };

    // Drop subdir descriptor before iterating!
    inst.drop_resource(&mut store, sub_h).unwrap();
    let mut names = BTreeSet::new();
    loop {
        let Some(ComponentVal::Result(Ok(Some(opt_box)))) = inst
            .call_interface(
                &mut store,
                WASI_FILESYSTEM_TYPES,
                "[method]directory-entry-stream.read-directory-entry",
                &[ComponentVal::Own(ds_h)],
            )
            .unwrap()
        else {
            panic!("read-directory-entry failed after parent descriptor drop");
        };
        match *opt_box {
            ComponentVal::Option(None) => break,
            ComponentVal::Option(Some(rec_box)) => {
                let ComponentVal::Record(fields) = *rec_box else {
                    panic!("expected directory-entry record");
                };
                let ComponentVal::String(name) = &fields[1].1 else {
                    panic!("expected name");
                };
                names.insert(name.clone());
            }
            other => panic!("unexpected value: {other:?}"),
        }
    }
    assert_eq!(
        names,
        BTreeSet::from(["one.txt".to_owned(), "two.txt".to_owned()])
    );
    inst.drop_resource(&mut store, ds_h).unwrap();
    assert_eq!(inst.resources().lock().unwrap().live_count(), 1);

    let _ = fs::remove_dir_all(&dir);
}

/// Finding 9: Nonblocking `input-stream.read(1)` on an open empty inherited stdin pipe must return
/// immediately with 0 bytes (`Ok([])`) without hanging the host thread.
#[test]
fn wasi_p2_nonblocking_stdin_read_returns_immediately_on_empty_pipe() {
    // Build a WASI P2 command component that calls `get-stdin()`, invokes NONBLOCKING
    // `input-stream.read(1)`, writes "OK0\n" to stdout if it returned `Ok([])`, and exits 0.
    let mut m_mem = CoreMod::new();
    m_mem.memory(1);
    m_mem.export_memory("memory");
    m_mem.add_bump_realloc(1024);
    m_mem.data(64, b"OK0\n");
    m_mem.data(80, b"BAD\n");
    let t_ru8 = m_mem.ty(&[CORE_I32], &[CORE_I32]);
    let f_ru8 = m_mem.func(t_ru8, &[], vec![0x20, 0, 0x2d, 0x00, 0x00, 0x0b]);
    let t_ru32 = m_mem.ty(&[CORE_I32], &[CORE_I32]);
    let f_ru32 = m_mem.func(t_ru32, &[], vec![0x20, 0, 0x28, 0x02, 0x00, 0x0b]);
    m_mem.export_func("read_u8", f_ru8);
    m_mem.export_func("read_u32", f_ru32);

    let mut m_app = CoreMod::new();
    let t_get = m_app.ty(&[], &[CORE_I32]);
    let t_read = m_app.ty(&[CORE_I32, CORE_I64, CORE_I32], &[]);
    let t_write = m_app.ty(&[CORE_I32, CORE_I32, CORE_I32, CORE_I32], &[]);
    let t_drop = m_app.ty(&[CORE_I32], &[]);
    let t_ru = m_app.ty(&[CORE_I32], &[CORE_I32]);

    let imp_get_in = m_app.import_func("wasi", "get_stdin", t_get);
    let imp_read = m_app.import_func("wasi", "read", t_read);
    let imp_drop_in = m_app.import_func("wasi", "drop_in", t_drop);
    let imp_get_out = m_app.import_func("wasi", "get_stdout", t_get);
    let imp_write = m_app.import_func("wasi", "write", t_write);
    let imp_drop_out = m_app.import_func("wasi", "drop_out", t_drop);
    let imp_ru8 = m_app.import_func("mem", "read_u8", t_ru);
    let imp_ru32 = m_app.import_func("mem", "read_u32", t_ru);

    // run() -> i32:
    //   local 0 = in_h = get_stdin()
    //   read(in_h, 1, retptr=256)
    //   result<list<u8>, stream-error> layout at 256:
    //     [256] = disc (u8): 0 == Ok
    //     [260] = ptr (u32)
    //     [264] = len (u32): 0 == empty
    //   if disc == 0 && len == 0 -> write("OK0\n") else write("BAD\n")
    let mut body = Vec::new();
    body.push(0x10);
    push_leb_u32(&mut body, imp_get_in);
    body.extend_from_slice(&[0x22, 0]); // local.tee 0
    body.extend_from_slice(&[0x42, 1]); // i64.const 1
    body.push(0x41);
    push_leb_i32(&mut body, 256);
    body.push(0x10);
    push_leb_u32(&mut body, imp_read);
    body.extend_from_slice(&[0x20, 0, 0x10]);
    push_leb_u32(&mut body, imp_drop_in);

    // local 1 = out_h = get_stdout()
    body.push(0x10);
    push_leb_u32(&mut body, imp_get_out);
    body.extend_from_slice(&[0x21, 1]);

    // Check disc == 0 && len == 0
    body.push(0x41);
    push_leb_i32(&mut body, 256);
    body.push(0x10);
    push_leb_u32(&mut body, imp_ru8);
    body.push(0x45); // i32.eqz (disc == 0)
    body.push(0x41);
    push_leb_i32(&mut body, 264);
    body.push(0x10);
    push_leb_u32(&mut body, imp_ru32);
    body.push(0x45); // i32.eqz (len == 0)
    body.push(0x71); // i32.and
    body.extend_from_slice(&[0x04, 0x40]); // if
    body.extend_from_slice(&[0x20, 1, 0x41]);
    push_leb_i32(&mut body, 64);
    body.extend_from_slice(&[0x41, 4, 0x41]);
    push_leb_i32(&mut body, 512);
    body.push(0x10);
    push_leb_u32(&mut body, imp_write);
    body.push(0x05); // else
    body.extend_from_slice(&[0x20, 1, 0x41]);
    push_leb_i32(&mut body, 80);
    body.extend_from_slice(&[0x41, 4, 0x41]);
    push_leb_i32(&mut body, 512);
    body.push(0x10);
    push_leb_u32(&mut body, imp_write);
    body.push(0x0b); // end if

    body.extend_from_slice(&[0x20, 1, 0x10]);
    push_leb_u32(&mut body, imp_drop_out);
    body.extend_from_slice(&[0x41, 0, 0x0b]); // return Ok(())
    let f_run = m_app.func(t_get, &[(2, CORE_I32)], body);
    m_app.export_func("run", f_run);

    let mut cb = CompBuilder::new();
    let empty_ty = cb.empty_instance_type();
    let mut exp_in = vec![0x04, 0x00];
    push_str(&mut exp_in, "input-stream");
    exp_in.extend_from_slice(&[0x03, 0x01]);
    let stdin_ty = cb.instance_type(&[exp_in]);
    let mut exp_out = vec![0x04, 0x00];
    push_str(&mut exp_out, "output-stream");
    exp_out.extend_from_slice(&[0x03, 0x01]);
    let stdout_ty = cb.instance_type(&[exp_out]);

    let inst_stdin = cb.import_interface(WASI_CLI_STDIN, stdin_ty);
    let inst_stdout = cb.import_interface(WASI_CLI_STDOUT, stdout_ty);
    let inst_streams = cb.import_interface(WASI_IO_STREAMS, empty_ty);

    let in_res_ty = cb.alias_instance_type(inst_stdin, "input-stream");
    let out_res_ty = cb.alias_instance_type(inst_stdout, "output-stream");
    let fn_get_in = cb.alias_instance_func(inst_stdin, "get-stdin");
    let fn_get_out = cb.alias_instance_func(inst_stdout, "get-stdout");
    let fn_read = cb.alias_instance_func(inst_streams, "[method]input-stream.read");
    let fn_write = cb.alias_instance_func(
        inst_streams,
        "[method]output-stream.blocking-write-and-flush",
    );

    let m0 = cb.core_module(&m_mem.finish());
    let ci0 = cb.instantiate_core(m0, &[]);
    let mem0 = cb.alias_core_memory(ci0, "memory");
    let realloc0 = cb.alias_core_func(ci0, "cabi_realloc");
    let cf_ru8 = cb.alias_core_func(ci0, "read_u8");
    let cf_ru32 = cb.alias_core_func(ci0, "read_u32");

    let cf_get_in = cb.canon_lower(fn_get_in, &[]);
    let cf_get_out = cb.canon_lower(fn_get_out, &[]);
    let cf_read = cb.canon_lower(
        fn_read,
        &[
            CanonOptEnc::Utf8,
            CanonOptEnc::Memory(mem0),
            CanonOptEnc::Realloc(realloc0),
        ],
    );
    let cf_write = cb.canon_lower(
        fn_write,
        &[
            CanonOptEnc::Utf8,
            CanonOptEnc::Memory(mem0),
            CanonOptEnc::Realloc(realloc0),
        ],
    );
    let cf_drop_in = cb.canon_resource_drop(in_res_ty);
    let cf_drop_out = cb.canon_resource_drop(out_res_ty);

    let ci_wasi = cb.core_instance_from_exports(&[
        ("get_stdin", 0x00, cf_get_in),
        ("read", 0x00, cf_read),
        ("drop_in", 0x00, cf_drop_in),
        ("get_stdout", 0x00, cf_get_out),
        ("write", 0x00, cf_write),
        ("drop_out", 0x00, cf_drop_out),
    ]);
    let ci_mem =
        cb.core_instance_from_exports(&[("read_u8", 0x00, cf_ru8), ("read_u32", 0x00, cf_ru32)]);
    let m1 = cb.core_module(&m_app.finish());
    let ci1 = cb.instantiate_core(m1, &[("wasi", ci_wasi), ("mem", ci_mem)]);
    let cf_run = cb.alias_core_func(ci1, "run");

    let ty_res_unit = cb.result_type(None, None);
    let ty_run = cb.func_type(&[], Some(ValTypeEnc::Idx(ty_res_unit)));
    let fn_run = cb.canon_lift(cf_run, &[], ty_run);
    let run_iface = cb.instance_from_exports(&[("run", 0x01, fn_run)]);
    cb.export_interface(WASI_CLI_RUN, run_iface);

    let work = temp_dir("nonblocking_pipe");
    let comp_path = work.join("nonblocking_stdin.wasm");
    fs::write(&comp_path, cb.finish()).unwrap();

    let bin = env!("CARGO_BIN_EXE_wtime-run");
    let mut child = Command::new(bin)
        .arg(&comp_path)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();

    // Keep stdin write-end OPEN and EMPTY! If `input-stream.read(1)` blocked, `wtime-run` would hang.
    let _open_empty_stdin = child.stdin.take().unwrap();
    let deadline = Instant::now() + Duration::from_secs(5);
    let status = loop {
        if let Some(st) = child.try_wait().unwrap() {
            break st;
        }
        if Instant::now() >= deadline {
            let _ = child.kill();
            panic!("nonblocking input-stream.read(1) hung on open empty stdin pipe!");
        }
        std::thread::sleep(Duration::from_millis(10));
    };
    let mut stdout_buf = Vec::new();
    let mut stderr_buf = Vec::new();
    std::io::Read::read_to_end(child.stdout.as_mut().unwrap(), &mut stdout_buf).unwrap();
    std::io::Read::read_to_end(child.stderr.as_mut().unwrap(), &mut stderr_buf).unwrap();
    assert_eq!(
        status.code(),
        Some(0),
        "stderr: {}",
        String::from_utf8_lossy(&stderr_buf)
    );
    assert_eq!(String::from_utf8_lossy(&stdout_buf), "OK0\n");

    drop(_open_empty_stdin);
    let _ = fs::remove_dir_all(&work);
}

/// Finding 10: `output-stream.write` and `write-zeroes` enforce the `check-write` permit (trapping
/// on excess, NEVER silently truncating `65_537 -> 65_536` and returning `Ok`), and
/// `blocking-write-zeroes-and-flush` writes all requested bytes across chunks without truncating.
#[test]
fn wasi_p2_output_stream_enforces_write_permit_and_never_truncates_write_zeroes() {
    let dir = temp_dir("write_permit");
    let engine = Engine::new(&Config::new()).unwrap();
    let comp = NativeComponent::from_binary(&engine, &build_wasi_p2_reexport_component()).unwrap();
    let mut linker = NativeComponentLinker::<WasiHostCtx>::new(&engine);
    add_wasi_p2_to_linker(&mut linker, |ctx| ctx).unwrap();

    let mut b = WasiHostCtxBuilder::new();
    b.preopened_dir(&dir, "/work", DirPerms::all(), FilePerms::all())
        .unwrap();
    let mut store = Store::new(&engine, b.build());
    let inst = linker.instantiate(&mut store, &comp).unwrap();

    // Test on stdout output-stream
    let Some(ComponentVal::Own(out_h)) = inst
        .call_interface(&mut store, WASI_CLI_STDOUT, "get-stdout", &[])
        .unwrap()
    else {
        panic!("expected stdout handle");
    };

    // 1. Calling `write` before `check-write` (permit == 0) MUST trap!
    let err_no_permit = inst
        .call_interface(
            &mut store,
            WASI_IO_STREAMS,
            "[method]output-stream.write",
            &[ComponentVal::Own(out_h), ComponentVal::bytes(b"hello")],
        )
        .unwrap_err();
    assert_eq!(
        component_error_kind(&err_no_permit),
        Some(ComponentErrorKind::CanonicalAbi)
    );

    // 2. Call `check-write` -> get permit N (<= 65_536). Calling `write-zeroes(65_537)` MUST NOT
    //    silently clamp to 65_536 and return Ok!
    let Some(ComponentVal::Result(Ok(Some(permit_box)))) = inst
        .call_interface(
            &mut store,
            WASI_IO_STREAMS,
            "[method]output-stream.check-write",
            &[ComponentVal::Own(out_h)],
        )
        .unwrap()
    else {
        panic!("check-write failed");
    };
    let ComponentVal::U64(permit) = *permit_box else {
        panic!("expected u64 permit");
    };
    assert!(permit > 0 && permit <= 65_536);

    let err_zeroes = inst
        .call_interface(
            &mut store,
            WASI_IO_STREAMS,
            "[method]output-stream.write-zeroes",
            &[ComponentVal::Own(out_h), ComponentVal::U64(65_537)],
        )
        .unwrap_err();
    assert_eq!(
        component_error_kind(&err_zeroes),
        Some(ComponentErrorKind::CanonicalAbi),
        "write-zeroes(65_537) must trap when exceeding check-write permit, never silently truncate"
    );

    // 3. Writing within permit succeeds and consumes permit!
    assert!(matches!(
        inst.call_interface(
            &mut store,
            WASI_IO_STREAMS,
            "[method]output-stream.write",
            &[ComponentVal::Own(out_h), ComponentVal::bytes(b"permit-ok")],
        )
        .unwrap(),
        Some(ComponentVal::Result(Ok(_)))
    ));
    assert_eq!(store.data().stdout_string(), "permit-ok");
    inst.drop_resource(&mut store, out_h).unwrap();

    // 4. `blocking-write-zeroes-and-flush(70_000)` on a file stream writes ALL 70,000 bytes (not 65,536!)
    //    and `blocking-write-zeroes-and-flush(u64::MAX)` is cleanly rejected with LimitExceeded.
    let Some(ComponentVal::List(preopens)) = inst
        .call_interface(&mut store, WASI_FILESYSTEM_PREOPENS, "get-directories", &[])
        .unwrap()
    else {
        panic!("expected preopens");
    };
    let ComponentVal::Tuple(pair) = &preopens[0] else {
        panic!("expected tuple");
    };
    let ComponentVal::Own(preopen_h) = pair[0] else {
        panic!("expected descriptor");
    };
    let Some(ComponentVal::Result(Ok(Some(fh_box)))) = inst
        .call_interface(
            &mut store,
            WASI_FILESYSTEM_TYPES,
            "[method]descriptor.open-at",
            &[
                ComponentVal::Own(preopen_h),
                ComponentVal::flags_u32(0),
                ComponentVal::String("zeroes.bin".into()),
                ComponentVal::flags_u32(1 | 8),
                ComponentVal::flags_u32(1 | 2),
            ],
        )
        .unwrap()
    else {
        panic!("open-at failed");
    };
    let ComponentVal::Own(file_h) = *fh_box else {
        panic!("expected file descriptor");
    };
    let Some(ComponentVal::Result(Ok(Some(ws_box)))) = inst
        .call_interface(
            &mut store,
            WASI_FILESYSTEM_TYPES,
            "[method]descriptor.write-via-stream",
            &[ComponentVal::Own(file_h), ComponentVal::U64(0)],
        )
        .unwrap()
    else {
        panic!("write-via-stream failed");
    };
    let ComponentVal::Own(ws_h) = *ws_box else {
        panic!("expected output-stream");
    };

    assert!(matches!(
        inst.call_interface(
            &mut store,
            WASI_IO_STREAMS,
            "[method]output-stream.blocking-write-zeroes-and-flush",
            &[ComponentVal::Own(ws_h), ComponentVal::U64(70_000)],
        )
        .unwrap(),
        Some(ComponentVal::Result(Ok(_)))
    ));
    let huge_err = inst
        .call_interface(
            &mut store,
            WASI_IO_STREAMS,
            "[method]output-stream.blocking-write-zeroes-and-flush",
            &[ComponentVal::Own(ws_h), ComponentVal::U64(u64::MAX)],
        )
        .unwrap_err();
    assert_eq!(
        component_error_kind(&huge_err),
        Some(ComponentErrorKind::LimitExceeded)
    );

    inst.drop_resource(&mut store, ws_h).unwrap();
    inst.drop_resource(&mut store, file_h).unwrap();
    let written = fs::read(dir.join("zeroes.bin")).unwrap();
    assert_eq!(written.len(), 70_000);
    assert!(written.iter().all(|&b| b == 0));

    let _ = fs::remove_dir_all(&dir);
}

/// Findings 11 & 14: `wasi:filesystem/types@0.2.0` exposes `link-at`, `set-times-at`, and `advise`
/// (with `advice` enum), and translates `requested-write-sync` (bit 4) <-> P1 `RSYNC`.
#[test]
fn wasi_p2_filesystem_link_at_set_times_at_advise_and_requested_write_sync() {
    let dir = temp_dir("fs_methods_and_rsync");
    fs::write(dir.join("orig.txt"), b"hardlink-data").unwrap();

    let engine = Engine::new(&Config::new()).unwrap();
    let comp = NativeComponent::from_binary(&engine, &build_wasi_p2_reexport_component()).unwrap();
    let mut linker = NativeComponentLinker::<WasiHostCtx>::new(&engine);
    add_wasi_p2_to_linker(&mut linker, |ctx| ctx).unwrap();

    let mut b = WasiHostCtxBuilder::new();
    b.preopened_dir(&dir, "/work", DirPerms::all(), FilePerms::all())
        .unwrap();
    let mut store = Store::new(&engine, b.build());
    let inst = linker.instantiate(&mut store, &comp).unwrap();

    let Some(ComponentVal::List(preopens)) = inst
        .call_interface(&mut store, WASI_FILESYSTEM_PREOPENS, "get-directories", &[])
        .unwrap()
    else {
        panic!("expected preopens");
    };
    let ComponentVal::Tuple(pair) = &preopens[0] else {
        panic!("expected tuple");
    };
    let ComponentVal::Own(preopen_h) = pair[0] else {
        panic!("expected descriptor");
    };

    // 1. `link-at`: create hard link `orig.txt` -> `linked.txt` and verify confinement.
    assert!(matches!(
        inst.call_interface(
            &mut store,
            WASI_FILESYSTEM_TYPES,
            "[method]descriptor.link-at",
            &[
                ComponentVal::Own(preopen_h),
                ComponentVal::flags_u32(0),
                ComponentVal::String("orig.txt".into()),
                ComponentVal::Own(preopen_h),
                ComponentVal::String("linked.txt".into()),
            ],
        )
        .unwrap(),
        Some(ComponentVal::Result(Ok(_)))
    ));
    assert_eq!(fs::read(dir.join("linked.txt")).unwrap(), b"hardlink-data");

    // Escaping link-at target is rejected with not-permitted!
    let Some(ComponentVal::Result(Err(Some(esc_err)))) = inst
        .call_interface(
            &mut store,
            WASI_FILESYSTEM_TYPES,
            "[method]descriptor.link-at",
            &[
                ComponentVal::Own(preopen_h),
                ComponentVal::flags_u32(0),
                ComponentVal::String("orig.txt".into()),
                ComponentVal::Own(preopen_h),
                ComponentVal::String("../escape_link.txt".into()),
            ],
        )
        .unwrap()
    else {
        panic!("escaping link-at must fail");
    };
    assert_eq!(*esc_err, ComponentVal::enum_val(31, "not-permitted"));

    // 2. `set-times-at`: update access & modification timestamps on `linked.txt` and verify via `stat-at`.
    let target_sec = 1_700_000_123u64;
    let ts_val = ComponentVal::variant(
        2,
        "timestamp",
        Some(ComponentVal::Record(vec![
            ("seconds".into(), ComponentVal::U64(target_sec)),
            ("nanoseconds".into(), ComponentVal::U32(0)),
        ])),
    );
    assert!(matches!(
        inst.call_interface(
            &mut store,
            WASI_FILESYSTEM_TYPES,
            "[method]descriptor.set-times-at",
            &[
                ComponentVal::Own(preopen_h),
                ComponentVal::flags_u32(0),
                ComponentVal::String("linked.txt".into()),
                ts_val.clone(),
                ts_val,
            ],
        )
        .unwrap(),
        Some(ComponentVal::Result(Ok(_)))
    ));
    let Some(ComponentVal::Result(Ok(Some(stat_box)))) = inst
        .call_interface(
            &mut store,
            WASI_FILESYSTEM_TYPES,
            "[method]descriptor.stat-at",
            &[
                ComponentVal::Own(preopen_h),
                ComponentVal::flags_u32(0),
                ComponentVal::String("linked.txt".into()),
            ],
        )
        .unwrap()
    else {
        panic!("stat-at failed");
    };
    let ComponentVal::Record(stat_fields) = *stat_box else {
        panic!("expected descriptor-stat record");
    };
    assert_eq!(stat_fields[1].1, ComponentVal::U64(2)); // link-count == 2
    let ComponentVal::Option(Some(mtim_box)) = &stat_fields[4].1 else {
        panic!("expected mtim");
    };
    let ComponentVal::Record(mtim_fields) = mtim_box.as_ref() else {
        panic!("expected datetime record");
    };
    assert_eq!(mtim_fields[0].1, ComponentVal::U64(target_sec));

    // 3. `advise`: open `orig.txt` and invoke advise with `sequential` (1) and `will-need` (3).
    let Some(ComponentVal::Result(Ok(Some(fh_box)))) = inst
        .call_interface(
            &mut store,
            WASI_FILESYSTEM_TYPES,
            "[method]descriptor.open-at",
            &[
                ComponentVal::Own(preopen_h),
                ComponentVal::flags_u32(0),
                ComponentVal::String("orig.txt".into()),
                ComponentVal::flags_u32(0),
                ComponentVal::flags_u32(1), // read
            ],
        )
        .unwrap()
    else {
        panic!("open-at orig.txt failed");
    };
    let ComponentVal::Own(file_h) = *fh_box else {
        panic!("expected own<descriptor>");
    };
    assert!(matches!(
        inst.call_interface(
            &mut store,
            WASI_FILESYSTEM_TYPES,
            "[method]descriptor.advise",
            &[
                ComponentVal::Own(file_h),
                ComponentVal::U64(0),
                ComponentVal::U64(13),
                ComponentVal::enum_val(1, "sequential"),
            ],
        )
        .unwrap(),
        Some(ComponentVal::Result(Ok(_)))
    ));
    inst.drop_resource(&mut store, file_h).unwrap();

    // 4. Finding 14: `requested-write-sync` (bit 4) round-trips on Linux and returns `unsupported`
    //    on OSes without `O_RSYNC`.
    let rsync_res = inst
        .call_interface(
            &mut store,
            WASI_FILESYSTEM_TYPES,
            "[method]descriptor.open-at",
            &[
                ComponentVal::Own(preopen_h),
                ComponentVal::flags_u32(0),
                ComponentVal::String("orig.txt".into()),
                ComponentVal::flags_u32(0),
                ComponentVal::flags_u32((1 << 0) | (1 << 1) | (1 << 4)), // read | write | requested-write-sync
            ],
        )
        .unwrap();
    #[cfg(target_os = "linux")]
    {
        let Some(ComponentVal::Result(Ok(Some(rh_box)))) = rsync_res else {
            panic!(
                "expected open-at with requested-write-sync to succeed on Linux, got {rsync_res:?}"
            );
        };
        let ComponentVal::Own(rh) = *rh_box else {
            panic!("expected own<descriptor>");
        };
        let Some(ComponentVal::Result(Ok(Some(flags_box)))) = inst
            .call_interface(
                &mut store,
                WASI_FILESYSTEM_TYPES,
                "[method]descriptor.get-flags",
                &[ComponentVal::Own(rh)],
            )
            .unwrap()
        else {
            panic!("get-flags failed");
        };
        let ComponentVal::Flags(words) = *flags_box else {
            panic!("expected flags");
        };
        assert_ne!(
            words[0] & (1 << 4),
            0,
            "get-flags must preserve requested-write-sync (bit 4)"
        );
        inst.drop_resource(&mut store, rh).unwrap();
    }
    #[cfg(not(target_os = "linux"))]
    {
        let Some(ComponentVal::Result(Err(Some(err_box)))) = rsync_res else {
            panic!("expected unsupported on non-Linux, got {rsync_res:?}");
        };
        assert_eq!(*err_box, ComponentVal::enum_val(27, "unsupported"));
    }

    let _ = fs::remove_dir_all(&dir);
}
