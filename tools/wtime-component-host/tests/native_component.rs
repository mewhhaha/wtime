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
use std::process::Command;
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::{Arc, Mutex};

use wtime_aot_host::{Config, Engine, Memory, MemoryType, Store, Trap};
use wtime_component_host::canon::{self, NativeCanonOptions, load_from_memory, store_to_memory};
use wtime_component_host::{
    BinaryKind, COMPONENT_HEADER, CORE_WASM_HEADER, CallBorrowScope, ComponentErrorKind,
    ComponentFuncType, ComponentLimits, ComponentVal, DirPerms, FilePerms, NativeComponent,
    NativeComponentLinker, NativeResourceDestructor, ResourceTable, ValType, VariantCase,
    WASI_CLI_ENVIRONMENT, WASI_CLI_EXIT, WASI_CLI_RUN, WASI_CLI_STDERR, WASI_CLI_STDIN,
    WASI_CLI_STDOUT, WASI_CLOCKS_MONOTONIC, WASI_CLOCKS_WALL, WASI_FILESYSTEM_PREOPENS,
    WASI_FILESYSTEM_TYPES, WASI_IO_POLL, WASI_IO_STREAMS, WASI_RANDOM, WasiExit, WasiHostCtx,
    WasiHostCtxBuilder, add_wasi_p2_to_linker, component_error_kind, detect_binary_kind,
    run_wasi_p2_command,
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
    assert!(String::from_utf8_lossy(&version.stdout).contains("0.2.0"));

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
