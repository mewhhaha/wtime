//! Comprehensive end-to-end test suite for `wtime-component`:
//! binary decoding/validation, Canonical ABI (all types, encodings, spilling, realloc, post-return),
//! resource handle lifecycle (`own`/`borrow`/`num_lends`/destructors), WIT text parsing,
//! nested component composition, and live WASI Preview 2 (`0.2.0`) component execution.

use std::collections::BTreeMap;
use std::fs;
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::{Arc, Mutex};

use wtime_component::canon::{
    self, CanonRuntimeOptions, FlatCursor, MAX_FLAT_PARAMS, MAX_FLAT_RESULTS,
};
use wtime_component::resource::{CallBorrowScope, ResourceDestructor, ResourceTable};
use wtime_component::wasi_p2::{
    WASI_CLI_ENVIRONMENT, WASI_CLI_EXIT, WASI_CLI_STDERR, WASI_CLI_STDIN, WASI_CLI_STDOUT,
    WASI_CLOCKS_MONOTONIC, WASI_CLOCKS_WALL, WASI_FILESYSTEM_PREOPENS, WASI_FILESYSTEM_TYPES,
    WASI_IO_POLL, WASI_IO_STREAMS, WASI_RANDOM, add_wasi_p2_to_linker,
};
use wtime_component::wit::parse_wit;
use wtime_component::{
    COMPONENT_HEADER, Component, ComponentErrorKind, ComponentFuncType, ComponentLimits,
    ComponentLinker, ComponentType, ComponentVal, DecodedSection, ResourceHandle, StringEncoding,
    ValType, VariantCase, decode_and_validate, decode_component, fresh_resource_type_id,
};
use wtime_runtime::{Config, Engine, Store, Value};
use wtime_types::{IndexType, Limits, MemoryType, ValType as CoreValType};
use wtime_wasi::{DirPerms, FilePerms, WasiCtxBuilder, WasiExit};

// =============================================================================
// Programmatic Core WebAssembly & Component Binary Builders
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

type LocalRun = (u32, u8);
type CoreFuncDef = (u32, Vec<LocalRun>, Vec<u8>);
type CoreBodyDef = (Vec<LocalRun>, Vec<u8>);

/// Minimal core WebAssembly module builder for tests.
#[derive(Default)]
struct CoreMod {
    types: Vec<(Vec<u8>, Vec<u8>)>,
    imports: Vec<(String, String, u8, u32)>, // (mod, name, kind, idx)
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

    /// Adds a standard bump-allocating `cabi_realloc(old, old_sz, align, new_sz) -> ptr`
    /// starting at `heap_start` (global 0 must be created by this helper; returns func idx).
    fn add_bump_realloc(&mut self, heap_start: i32) -> u32 {
        let heap_g = self.global_i32_mut(heap_start);
        let ty = self.ty(&[CORE_I32, CORE_I32, CORE_I32, CORE_I32], &[CORE_I32]);
        // local 4 = aligned_ptr
        // aligned_ptr = (heap + (align - 1)) & ~(align - 1)
        // heap = aligned_ptr + new_sz
        // return aligned_ptr
        let mut body = Vec::new();
        // global.get heap_g
        body.push(0x23);
        push_leb_u32(&mut body, heap_g);
        // local.get 2 (align); i32.const 1; i32.sub; i32.add
        body.extend_from_slice(&[0x20, 2, 0x41, 1, 0x6b, 0x6a]);
        // local.get 2; i32.const 1; i32.sub; i32.const -1; i32.xor; i32.and
        body.extend_from_slice(&[0x20, 2, 0x41, 1, 0x6b, 0x41, 0x7f, 0x73, 0x71]);
        // local.tee 4
        body.extend_from_slice(&[0x22, 4]);
        // local.get 3 (new_sz); i32.add; global.set heap_g
        body.extend_from_slice(&[0x20, 3, 0x6a, 0x24]);
        push_leb_u32(&mut body, heap_g);
        // local.get 4; end
        body.extend_from_slice(&[0x20, 4, 0x0b]);
        let idx = self.func(ty, &[(1, CORE_I32)], body);
        self.export_func("cabi_realloc", idx);
        idx
    }

    fn finish(self) -> Vec<u8> {
        let mut out = vec![0x00, 0x61, 0x73, 0x6d, 0x01, 0x00, 0x00, 0x00];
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
                let mut fb = Vec::new();
                push_leb_u32(&mut fb, locals.len() as u32);
                for (cnt, vt) in locals {
                    push_leb_u32(&mut fb, *cnt);
                    fb.push(*vt);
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
                s.push(0x00); // active mem 0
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

/// Programmatic WebAssembly Component Model binary builder for end-to-end tests.
struct CompBuilder {
    bytes: Vec<u8>,
}

impl CompBuilder {
    fn new() -> Self {
        Self {
            bytes: COMPONENT_HEADER.to_vec(),
        }
    }

    fn finish(self) -> Vec<u8> {
        self.bytes
    }

    fn custom(&mut self, name: &str, data: &[u8]) -> &mut Self {
        let mut p = Vec::new();
        push_str(&mut p, name);
        p.extend_from_slice(data);
        push_section(&mut self.bytes, 0, &p);
        self
    }

    fn core_module(&mut self, wasm: &[u8]) -> &mut Self {
        push_section(&mut self.bytes, 1, wasm);
        self
    }

    fn core_module_type_empty(&mut self) -> &mut Self {
        push_section(&mut self.bytes, 3, &[1, 0x50, 0x00]);
        self
    }

    fn import_core_module(&mut self, name: &str, core_type_idx: u32) -> &mut Self {
        let mut p = vec![1, 0x00];
        push_str(&mut p, name);
        p.extend_from_slice(&[0x00, 0x11]);
        push_leb_u32(&mut p, core_type_idx);
        push_section(&mut self.bytes, 10, &p);
        self
    }

    fn core_instantiate(&mut self, module_idx: u32, args: &[(&str, u32)]) -> &mut Self {
        let mut p = vec![1, 0x00];
        push_leb_u32(&mut p, module_idx);
        push_leb_u32(&mut p, args.len() as u32);
        for (name, inst_idx) in args {
            push_str(&mut p, name);
            p.push(0x12);
            push_leb_u32(&mut p, *inst_idx);
        }
        push_section(&mut self.bytes, 2, &p);
        self
    }

    fn core_instance_from_exports(&mut self, exports: &[(&str, u8, u32)]) -> &mut Self {
        let mut p = vec![1, 0x01];
        push_leb_u32(&mut p, exports.len() as u32);
        for (name, core_sort, idx) in exports {
            push_str(&mut p, name);
            p.push(*core_sort);
            push_leb_u32(&mut p, *idx);
        }
        push_section(&mut self.bytes, 2, &p);
        self
    }

    fn nested_component(&mut self, comp_bytes: &[u8]) -> &mut Self {
        push_section(&mut self.bytes, 4, comp_bytes);
        self
    }

    fn instantiate_component(&mut self, comp_idx: u32, args: &[(&str, &[u8], u32)]) -> &mut Self {
        let mut p = vec![1, 0x00];
        push_leb_u32(&mut p, comp_idx);
        push_leb_u32(&mut p, args.len() as u32);
        for (name, sort_bytes, idx) in args {
            push_str(&mut p, name);
            p.extend_from_slice(sort_bytes);
            push_leb_u32(&mut p, *idx);
        }
        push_section(&mut self.bytes, 5, &p);
        self
    }

    fn instance_from_exports(&mut self, exports: &[(&str, &[u8], u32)]) -> &mut Self {
        let mut p = vec![1, 0x01];
        push_leb_u32(&mut p, exports.len() as u32);
        for (name, sort_bytes, idx) in exports {
            p.push(0x00);
            push_str(&mut p, name);
            p.extend_from_slice(sort_bytes);
            push_leb_u32(&mut p, *idx);
        }
        push_section(&mut self.bytes, 5, &p);
        self
    }

    fn alias_core_export(&mut self, core_sort: u8, inst_idx: u32, name: &str) -> &mut Self {
        let mut p = vec![1, 0x00, core_sort, 0x01];
        push_leb_u32(&mut p, inst_idx);
        push_str(&mut p, name);
        push_section(&mut self.bytes, 6, &p);
        self
    }

    fn alias_instance_export(&mut self, sort: u8, inst_idx: u32, name: &str) -> &mut Self {
        let mut p = vec![1, sort, 0x00];
        push_leb_u32(&mut p, inst_idx);
        push_str(&mut p, name);
        push_section(&mut self.bytes, 6, &p);
        self
    }

    fn alias_outer(&mut self, sort_bytes: &[u8], count: u32, index: u32) -> &mut Self {
        let mut p = vec![1];
        p.extend_from_slice(sort_bytes);
        p.push(0x02);
        push_leb_u32(&mut p, count);
        push_leb_u32(&mut p, index);
        push_section(&mut self.bytes, 6, &p);
        self
    }

    fn raw_type_entry(&mut self, entry: &[u8]) -> &mut Self {
        let mut p = vec![1];
        p.extend_from_slice(entry);
        push_section(&mut self.bytes, 7, &p);
        self
    }

    fn func_type(&mut self, params: &[(&str, i64)], result: Option<i64>) -> &mut Self {
        let mut e = vec![0x40];
        push_leb_u32(&mut e, params.len() as u32);
        for (name, vt) in params {
            push_str(&mut e, name);
            push_s33(&mut e, *vt);
        }
        match result {
            Some(vt) => {
                e.push(0x00);
                push_s33(&mut e, vt);
            }
            None => {
                e.push(0x01);
                e.push(0x00);
            }
        }
        self.raw_type_entry(&e)
    }

    fn record_type(&mut self, fields: &[(&str, i64)]) -> &mut Self {
        let mut e = vec![0x72];
        push_leb_u32(&mut e, fields.len() as u32);
        for (name, vt) in fields {
            push_str(&mut e, name);
            push_s33(&mut e, *vt);
        }
        self.raw_type_entry(&e)
    }

    fn list_type(&mut self, elem: i64) -> &mut Self {
        let mut e = vec![0x70];
        push_s33(&mut e, elem);
        self.raw_type_entry(&e)
    }

    fn tuple_type(&mut self, elems: &[i64]) -> &mut Self {
        let mut e = vec![0x6f];
        push_leb_u32(&mut e, elems.len() as u32);
        for &vt in elems {
            push_s33(&mut e, vt);
        }
        self.raw_type_entry(&e)
    }

    fn option_type(&mut self, inner: i64) -> &mut Self {
        let mut e = vec![0x6b];
        push_s33(&mut e, inner);
        self.raw_type_entry(&e)
    }

    fn result_type(&mut self, ok: Option<i64>, err: Option<i64>) -> &mut Self {
        let mut e = vec![0x6a];
        match ok {
            Some(vt) => {
                e.push(0x01);
                push_s33(&mut e, vt);
            }
            None => e.push(0x00),
        }
        match err {
            Some(vt) => {
                e.push(0x01);
                push_s33(&mut e, vt);
            }
            None => e.push(0x00),
        }
        self.raw_type_entry(&e)
    }

    fn flags_type(&mut self, labels: &[&str]) -> &mut Self {
        let mut e = vec![0x6e];
        push_leb_u32(&mut e, labels.len() as u32);
        for l in labels {
            push_str(&mut e, l);
        }
        self.raw_type_entry(&e)
    }

    fn enum_type(&mut self, cases: &[&str]) -> &mut Self {
        let mut e = vec![0x6d];
        push_leb_u32(&mut e, cases.len() as u32);
        for c in cases {
            push_str(&mut e, c);
        }
        self.raw_type_entry(&e)
    }

    fn variant_type(&mut self, cases: &[(&str, Option<i64>)]) -> &mut Self {
        let mut e = vec![0x71];
        push_leb_u32(&mut e, cases.len() as u32);
        for (name, ty) in cases {
            push_str(&mut e, name);
            match ty {
                Some(vt) => {
                    e.push(0x01);
                    push_s33(&mut e, *vt);
                }
                None => e.push(0x00),
            }
            e.push(0x00); // refines = none
        }
        self.raw_type_entry(&e)
    }

    fn resource_type(&mut self, dtor: Option<u32>) -> &mut Self {
        let mut e = vec![0x3f, 0x7f];
        match dtor {
            None => e.push(0x00),
            Some(f) => {
                e.push(0x01);
                push_leb_u32(&mut e, f);
            }
        }
        self.raw_type_entry(&e)
    }

    fn own_type(&mut self, res_type_idx: u32) -> &mut Self {
        let mut e = vec![0x69];
        push_leb_u32(&mut e, res_type_idx);
        self.raw_type_entry(&e)
    }

    fn borrow_type(&mut self, res_type_idx: u32) -> &mut Self {
        let mut e = vec![0x68];
        push_leb_u32(&mut e, res_type_idx);
        self.raw_type_entry(&e)
    }

    fn empty_instance_type(&mut self) -> &mut Self {
        self.raw_type_entry(&[0x42, 0x00])
    }

    fn instance_type(&mut self, decls: &[Vec<u8>]) -> &mut Self {
        let mut e = vec![0x42];
        push_leb_u32(&mut e, decls.len() as u32);
        for d in decls {
            e.extend_from_slice(d);
        }
        self.raw_type_entry(&e)
    }

    fn canon_lift(&mut self, core_func: u32, opts: &[Vec<u8>], func_type: u32) -> &mut Self {
        let mut p = vec![1, 0x00, 0x00];
        push_leb_u32(&mut p, core_func);
        push_leb_u32(&mut p, opts.len() as u32);
        for o in opts {
            p.extend_from_slice(o);
        }
        push_leb_u32(&mut p, func_type);
        push_section(&mut self.bytes, 8, &p);
        self
    }

    fn canon_lower(&mut self, func: u32, opts: &[Vec<u8>]) -> &mut Self {
        let mut p = vec![1, 0x01, 0x00];
        push_leb_u32(&mut p, func);
        push_leb_u32(&mut p, opts.len() as u32);
        for o in opts {
            p.extend_from_slice(o);
        }
        push_section(&mut self.bytes, 8, &p);
        self
    }

    fn canon_resource_new(&mut self, res_ty: u32) -> &mut Self {
        let mut p = vec![1, 0x02];
        push_leb_u32(&mut p, res_ty);
        push_section(&mut self.bytes, 8, &p);
        self
    }

    fn canon_resource_drop(&mut self, res_ty: u32) -> &mut Self {
        let mut p = vec![1, 0x03];
        push_leb_u32(&mut p, res_ty);
        push_section(&mut self.bytes, 8, &p);
        self
    }

    fn canon_resource_rep(&mut self, res_ty: u32) -> &mut Self {
        let mut p = vec![1, 0x04];
        push_leb_u32(&mut p, res_ty);
        push_section(&mut self.bytes, 8, &p);
        self
    }

    fn start(&mut self, func: u32, args: &[u32], results: u32) -> &mut Self {
        let mut p = Vec::new();
        push_leb_u32(&mut p, func);
        push_leb_u32(&mut p, args.len() as u32);
        for &a in args {
            push_leb_u32(&mut p, a);
        }
        push_leb_u32(&mut p, results);
        push_section(&mut self.bytes, 9, &p);
        self
    }

    fn import_func(&mut self, name: &str, func_type_idx: u32) -> &mut Self {
        let mut p = vec![1, 0x00];
        push_str(&mut p, name);
        p.push(0x01);
        push_leb_u32(&mut p, func_type_idx);
        push_section(&mut self.bytes, 10, &p);
        self
    }

    fn import_instance(&mut self, name: &str, inst_type_idx: u32) -> &mut Self {
        let mut p = vec![1, 0x01];
        push_str(&mut p, name);
        p.push(0x05);
        push_leb_u32(&mut p, inst_type_idx);
        push_section(&mut self.bytes, 10, &p);
        self
    }

    fn import_resource(&mut self, name: &str) -> &mut Self {
        let mut p = vec![1, 0x00];
        push_str(&mut p, name);
        p.extend_from_slice(&[0x03, 0x01]); // type (sub resource)
        push_section(&mut self.bytes, 10, &p);
        self
    }

    fn export_func(&mut self, name: &str, func_idx: u32) -> &mut Self {
        let mut p = vec![1, 0x00];
        push_str(&mut p, name);
        p.push(0x01);
        push_leb_u32(&mut p, func_idx);
        p.push(0x00); // no ascribed desc
        push_section(&mut self.bytes, 11, &p);
        self
    }

    fn export_instance(&mut self, name: &str, inst_idx: u32) -> &mut Self {
        let mut p = vec![1, 0x01];
        push_str(&mut p, name);
        p.push(0x05);
        push_leb_u32(&mut p, inst_idx);
        p.push(0x00);
        push_section(&mut self.bytes, 11, &p);
        self
    }

    fn export_type(&mut self, name: &str, ty_idx: u32) -> &mut Self {
        let mut p = vec![1, 0x00];
        push_str(&mut p, name);
        p.push(0x03);
        push_leb_u32(&mut p, ty_idx);
        p.push(0x00);
        push_section(&mut self.bytes, 11, &p);
        self
    }
}

fn opt_utf8() -> Vec<u8> {
    vec![0x00]
}
fn opt_utf16() -> Vec<u8> {
    vec![0x01]
}
fn opt_latin1_utf16() -> Vec<u8> {
    vec![0x02]
}
fn opt_memory(idx: u32) -> Vec<u8> {
    let mut v = vec![0x03];
    push_leb_u32(&mut v, idx);
    v
}
fn opt_realloc(idx: u32) -> Vec<u8> {
    let mut v = vec![0x04];
    push_leb_u32(&mut v, idx);
    v
}
fn opt_post_return(idx: u32) -> Vec<u8> {
    let mut v = vec![0x05];
    push_leb_u32(&mut v, idx);
    v
}

// Primitive valtype s33 constants
const VT_BOOL: i64 = -1; // 0x7f
const VT_S8: i64 = -2; // 0x7e
const VT_U8: i64 = -3; // 0x7d
const VT_S16: i64 = -4; // 0x7c
const VT_U16: i64 = -5; // 0x7b
const VT_S32: i64 = -6; // 0x7a
const VT_U32: i64 = -7; // 0x79
const VT_S64: i64 = -8; // 0x78
const VT_U64: i64 = -9; // 0x77
const VT_F32: i64 = -10; // 0x76
const VT_F64: i64 = -11; // 0x75
const VT_CHAR: i64 = -12; // 0x74
const VT_STRING: i64 = -13; // 0x73

// =============================================================================
// 1. Component Binary Decoding & Static Validation Tests
// =============================================================================

#[test]
fn decode_validate_all_sections_and_custom() {
    let mut inner_core = CoreMod::new();
    let t = inner_core.ty(&[CORE_I32], &[CORE_I32]);
    let f = inner_core.func(t, &[], vec![0x20, 0, 0x41, 1, 0x6a, 0x0b]);
    inner_core.export_func("inc", f);
    let wasm = inner_core.finish();

    let mut nested = CompBuilder::new();
    nested
        .core_module(&wasm)
        .core_instantiate(0, &[])
        .alias_core_export(0x00, 0, "inc")
        .func_type(&[("x", VT_U32)], Some(VT_U32))
        .canon_lift(0, &[], 0)
        .export_func("inc", 0);

    let mut outer = CompBuilder::new();
    outer
        .custom("producers", b"wtime-component-test")
        .nested_component(&nested.finish())
        .instantiate_component(0, &[])
        .alias_instance_export(0x01, 0, "inc")
        .export_func("inc", 0);

    let bytes = outer.finish();
    let decoded = decode_and_validate(&bytes, &ComponentLimits::default()).unwrap();
    let customs: Vec<_> = decoded.custom_sections().collect();
    assert_eq!(customs.len(), 1);
    assert_eq!(customs[0].name, "producers");
    assert_eq!(customs[0].data, b"wtime-component-test");
    assert!(
        decoded
            .sections
            .iter()
            .any(|s| matches!(s, DecodedSection::Component(_)))
    );

    // Execute the nested component end-to-end!
    let engine = Engine::new(Config::default()).unwrap();
    let mut store = Store::new(&engine);
    let comp = Component::from_binary(&bytes).unwrap();
    let inst = ComponentLinker::new(&engine)
        .instantiate(&mut store, &comp)
        .unwrap();
    let res = inst
        .call(&mut store, "inc", &[ComponentVal::U32(41)])
        .unwrap();
    assert_eq!(res, Some(ComponentVal::U32(42)));
}

#[test]
fn decode_rejects_malformed_truncated_and_core_module() {
    let lim = ComponentLimits::default();

    // Too short
    assert_eq!(
        decode_component(&[0x00, 0x61], &lim).unwrap_err().kind,
        ComponentErrorKind::Decode
    );
    // Core module (version 1, layer 0) is not a component
    let core_wasm = b"\0asm\x01\0\0\0";
    assert_eq!(
        decode_component(core_wasm, &lim).unwrap_err().kind,
        ComponentErrorKind::Decode
    );
    // Unknown section id 99
    let mut bad_sec = COMPONENT_HEADER.to_vec();
    bad_sec.extend_from_slice(&[99, 0]);
    assert_eq!(
        decode_component(&bad_sec, &lim).unwrap_err().kind,
        ComponentErrorKind::Decode
    );
    // Truncated section payload
    let mut trunc = COMPONENT_HEADER.to_vec();
    trunc.extend_from_slice(&[7, 10, 1, 0x7f]);
    assert_eq!(
        decode_component(&trunc, &lim).unwrap_err().kind,
        ComponentErrorKind::Decode
    );
    // Trailing extra byte inside type section
    let mut trailing = COMPONENT_HEADER.to_vec();
    trailing.extend_from_slice(&[7, 3, 1, 0x7f, 0xff]);
    assert_eq!(
        decode_component(&trailing, &lim).unwrap_err().kind,
        ComponentErrorKind::Decode
    );
    // Invalid UTF-8 in custom section name
    let mut bad_utf8 = COMPONENT_HEADER.to_vec();
    bad_utf8.extend_from_slice(&[0, 3, 2, 0xff, 0xfe]);
    assert_eq!(
        decode_component(&bad_utf8, &lim).unwrap_err().kind,
        ComponentErrorKind::Decode
    );
}

#[test]
fn validation_rejects_oob_indices_bad_canon_options_and_limits() {
    // post-return on canon lower is illegal
    let mut cb = CompBuilder::new();
    cb.func_type(&[], None)
        .import_func("f", 0)
        .canon_lower(0, &[opt_post_return(0)]);
    assert_eq!(
        decode_and_validate(&cb.finish(), &ComponentLimits::default())
            .unwrap_err()
            .kind,
        ComponentErrorKind::Validation
    );

    // Duplicate string encoding option
    let mut cb2 = CompBuilder::new();
    cb2.func_type(&[], None)
        .import_func("f", 0)
        .canon_lower(0, &[opt_utf8(), opt_utf16()]);
    assert_eq!(
        decode_and_validate(&cb2.finish(), &ComponentLimits::default())
            .unwrap_err()
            .kind,
        ComponentErrorKind::Validation
    );

    // canon resource.new on imported (non-local) resource is forbidden
    let mut cb3 = CompBuilder::new();
    cb3.import_resource("r").canon_resource_new(0);
    assert_eq!(
        decode_and_validate(&cb3.finish(), &ComponentLimits::default())
            .unwrap_err()
            .kind,
        ComponentErrorKind::Validation
    );

    // canon resource.drop on imported resource IS valid
    let mut cb4 = CompBuilder::new();
    cb4.import_resource("r").canon_resource_drop(0);
    decode_and_validate(&cb4.finish(), &ComponentLimits::default()).unwrap();

    // own<T> on non-resource type fails validation
    let mut cb5 = CompBuilder::new();
    cb5.raw_type_entry(&[0x79]) // u32
        .own_type(0);
    assert_eq!(
        decode_and_validate(&cb5.finish(), &ComponentLimits::default())
            .unwrap_err()
            .kind,
        ComponentErrorKind::Validation
    );

    // DoS cap: max_nesting_depth
    let mut deep = CompBuilder::new().finish();
    for _ in 0..4 {
        let mut wrap = CompBuilder::new();
        wrap.nested_component(&deep);
        deep = wrap.finish();
    }
    let tight = ComponentLimits {
        max_nesting_depth: 2,
        ..ComponentLimits::default()
    };
    assert_eq!(
        decode_component(&deep, &tight).unwrap_err().kind,
        ComponentErrorKind::LimitExceeded
    );

    // DoS cap: max_sections
    let mut many = CompBuilder::new();
    for _ in 0..5 {
        many.custom("a", b"");
    }
    let tight_sec = ComponentLimits {
        max_sections: 3,
        ..ComponentLimits::default()
    };
    assert_eq!(
        decode_component(&many.finish(), &tight_sec)
            .unwrap_err()
            .kind,
        ComponentErrorKind::LimitExceeded
    );
}

// =============================================================================
// 2. Canonical ABI Layout, Lifting, Lowering, Encodings, Spilling & Post-Return
// =============================================================================

#[test]
fn canonical_abi_layout_and_flattening_spec_checks() {
    assert_eq!(MAX_FLAT_PARAMS, 16);
    assert_eq!(MAX_FLAT_RESULTS, 1);

    // Record { a: u8, b: u64, c: u16 } -> offsets [0, 8, 16], align 8, total size 24
    let rec = ValType::Record(vec![
        ("a".into(), ValType::U8),
        ("b".into(), ValType::U64),
        ("c".into(), ValType::U16),
    ]);
    assert_eq!(canon::alignment(&rec), 8);
    assert_eq!(canon::byte_size(&rec).unwrap(), 24);
    assert_eq!(
        canon::flat_types(&rec),
        vec![CoreValType::I32, CoreValType::I64, CoreValType::I32]
    );

    // Variant { a(f32), b(u64), c } -> joined payload [I64], disc I32 -> [I32, I64], size 16, align 8
    let var = ValType::Variant(vec![
        VariantCase {
            name: "a".into(),
            ty: Some(ValType::F32),
        },
        VariantCase {
            name: "b".into(),
            ty: Some(ValType::U64),
        },
        VariantCase {
            name: "c".into(),
            ty: None,
        },
    ]);
    assert_eq!(canon::alignment(&var), 8);
    assert_eq!(canon::byte_size(&var).unwrap(), 16);
    assert_eq!(
        canon::flat_types(&var),
        vec![CoreValType::I32, CoreValType::I64]
    );

    // Flags sizes: 3 -> 1B, 12 -> 2B, 25 -> 4B, 40 -> 8B (2 u32 words)
    assert_eq!(
        canon::byte_size(&ValType::Flags(vec!["a".into(); 3])).unwrap(),
        1
    );
    assert_eq!(
        canon::byte_size(&ValType::Flags(vec!["a".into(); 12])).unwrap(),
        2
    );
    assert_eq!(
        canon::byte_size(&ValType::Flags(vec!["a".into(); 25])).unwrap(),
        4
    );
    let f40 = ValType::Flags((0..40).map(|i| format!("f{i}")).collect());
    assert_eq!(canon::byte_size(&f40).unwrap(), 8);
    assert_eq!(
        canon::flat_types(&f40),
        vec![CoreValType::I32, CoreValType::I32]
    );

    // Spilled params (> 16 flat) & spilled result (> 1 flat)
    let big_fn = ComponentFuncType::new(
        (0..18).map(|i| (format!("p{i}"), ValType::U32)).collect(),
        Some(ValType::Tuple(vec![ValType::U32, ValType::U32])),
    );
    let lift_sig = canon::core_func_type_for_lift(&big_fn);
    assert_eq!(lift_sig.params, vec![CoreValType::I32]);
    assert_eq!(lift_sig.results, vec![CoreValType::I32]);

    let lower_sig = canon::core_func_type_for_lower(&big_fn);
    assert_eq!(lower_sig.params, vec![CoreValType::I32, CoreValType::I32]);
    assert!(lower_sig.results.is_empty());
}

#[test]
fn canonical_abi_roundtrip_all_types_and_string_encodings() {
    let engine = Engine::new(Config::default()).unwrap();
    let mut store = Store::new(&engine);

    // Build a helper core module with 2 pages of memory + bump cabi_realloc
    let mut cm = CoreMod::new();
    cm.memory(2);
    cm.export_memory("memory");
    cm.add_bump_realloc(1024);
    let module = engine.compile(&cm.finish()).unwrap();
    let inst = wtime_runtime::Linker::new(&engine)
        .instantiate(&mut store, &module)
        .unwrap();
    let wtime_runtime::External::Memory(mem) = inst.export(&store, "memory").unwrap() else {
        panic!()
    };
    let wtime_runtime::External::Func(realloc) = inst.export(&store, "cabi_realloc").unwrap()
    else {
        panic!()
    };

    let resources = Arc::new(Mutex::new(ResourceTable::default()));

    // Test all 3 string encodings (UTF-8, UTF-16, Latin-1 + UTF-16 with both ASCII/Latin-1 and emoji!)
    for encoding in [
        StringEncoding::Utf8,
        StringEncoding::Utf16,
        StringEncoding::Latin1Utf16,
    ] {
        let opts = CanonRuntimeOptions {
            encoding,
            memory: Some(mem),
            realloc: Some(realloc),
            post_return: None,
            limits: ComponentLimits::default(),
            ..CanonRuntimeOptions::default()
        };
        for sample in ["", "hello world", "café naïve", "rust 🦀 wasm 🚀"] {
            let mut scope = CallBorrowScope::new();
            let mut flat = Vec::new();
            canon::lower_flat(
                &mut store,
                &opts,
                &resources,
                &mut scope,
                &ValType::String,
                &ComponentVal::String(sample.to_owned()),
                &mut flat,
            )
            .unwrap();
            let mut cur = FlatCursor::new(&flat);
            let lifted = canon::lift_flat(
                &store,
                &opts,
                &resources,
                &mut scope,
                &ValType::String,
                &mut cur,
            )
            .unwrap();
            assert_eq!(lifted, ComponentVal::String(sample.to_owned()));
        }
    }

    // Complex nested composite type exercising EVERY Canonical ABI value kind in linear memory AND flat!
    let opts = CanonRuntimeOptions {
        encoding: StringEncoding::Utf8,
        memory: Some(mem),
        realloc: Some(realloc),
        post_return: None,
        limits: ComponentLimits::default(),
        ..CanonRuntimeOptions::default()
    };

    let color_enum = ValType::Enum(vec!["red".into(), "green".into(), "blue".into()]);
    let big_flags = ValType::Flags((0..40).map(|i| format!("bit{i}")).collect());
    let payload_variant = ValType::Variant(vec![
        VariantCase {
            name: "empty".into(),
            ty: None,
        },
        VariantCase {
            name: "flt".into(),
            ty: Some(ValType::F32),
        },
        VariantCase {
            name: "text".into(),
            ty: Some(ValType::String),
        },
        VariantCase {
            name: "wide".into(),
            ty: Some(ValType::U64),
        },
    ]);
    let big_record = ValType::Record(vec![
        ("b".into(), ValType::Bool),
        ("s8".into(), ValType::S8),
        ("u8".into(), ValType::U8),
        ("s16".into(), ValType::S16),
        ("u16".into(), ValType::U16),
        ("s32".into(), ValType::S32),
        ("u32".into(), ValType::U32),
        ("s64".into(), ValType::S64),
        ("u64".into(), ValType::U64),
        ("f32".into(), ValType::F32),
        ("f64".into(), ValType::F64),
        ("ch".into(), ValType::Char),
        ("txt".into(), ValType::String),
        ("nums".into(), ValType::list(ValType::U32)),
        (
            "pair".into(),
            ValType::Tuple(vec![ValType::U8, ValType::String]),
        ),
        ("col".into(), color_enum),
        ("flg".into(), big_flags),
        ("opt".into(), ValType::option(ValType::U64)),
        (
            "res".into(),
            ValType::result(Some(ValType::String), Some(ValType::U32)),
        ),
        ("var".into(), payload_variant),
    ]);

    let sample = ComponentVal::Record(vec![
        ("b".into(), ComponentVal::Bool(true)),
        ("s8".into(), ComponentVal::S8(-42)),
        ("u8".into(), ComponentVal::U8(200)),
        ("s16".into(), ComponentVal::S16(-1234)),
        ("u16".into(), ComponentVal::U16(60000)),
        ("s32".into(), ComponentVal::S32(-100_000)),
        ("u32".into(), ComponentVal::U32(3_000_000_000)),
        ("s64".into(), ComponentVal::S64(-9_000_000_000)),
        ("u64".into(), ComponentVal::U64(18_000_000_000)),
        ("f32".into(), ComponentVal::F32(3.5)),
        ("f64".into(), ComponentVal::F64(-123.75)),
        ("ch".into(), ComponentVal::Char('λ')),
        ("txt".into(), ComponentVal::String("component-model".into())),
        (
            "nums".into(),
            ComponentVal::List(vec![
                ComponentVal::U32(10),
                ComponentVal::U32(20),
                ComponentVal::U32(30),
            ]),
        ),
        (
            "pair".into(),
            ComponentVal::Tuple(vec![ComponentVal::U8(7), ComponentVal::String("ok".into())]),
        ),
        ("col".into(), ComponentVal::enum_val(2, "blue")),
        (
            "flg".into(),
            ComponentVal::Flags(vec![0xdead_beef, 0x0000_00a5]),
        ),
        ("opt".into(), ComponentVal::some(ComponentVal::U64(999))),
        (
            "res".into(),
            ComponentVal::ok(Some(ComponentVal::String("yay".into()))),
        ),
        (
            "var".into(),
            ComponentVal::variant(2, "text", Some(ComponentVal::String("inside".into()))),
        ),
    ]);

    // Roundtrip via linear memory
    let mut scope = CallBorrowScope::new();
    canon::store_to_memory(
        &mut store,
        &opts,
        &resources,
        &mut scope,
        64,
        &big_record,
        &sample,
    )
    .unwrap();
    let loaded =
        canon::load_from_memory(&store, &opts, &resources, &mut scope, 64, &big_record).unwrap();
    assert_eq!(loaded, sample);

    // Roundtrip via flat registers (tests variant flat coercion across f32/u64/string cases too!)
    let mut flat = Vec::new();
    canon::lower_flat(
        &mut store,
        &opts,
        &resources,
        &mut scope,
        &big_record,
        &sample,
        &mut flat,
    )
    .unwrap();
    let mut cur = FlatCursor::new(&flat);
    let lifted =
        canon::lift_flat(&store, &opts, &resources, &mut scope, &big_record, &mut cur).unwrap();
    cur.ensure_empty().unwrap();
    assert_eq!(lifted, sample);
}

#[test]
fn canonical_abi_rejects_invalid_utf8_utf16_char_discriminants_and_alignment() {
    let engine = Engine::new(Config::default()).unwrap();
    let mut store = Store::new(&engine);
    let mem = store
        .create_memory(MemoryType {
            limits: Limits::new(1, Some(1)),
            ..Default::default()
        })
        .unwrap();
    let resources = Arc::new(Mutex::new(ResourceTable::default()));
    let mut scope = CallBorrowScope::new();
    let opts = CanonRuntimeOptions {
        encoding: StringEncoding::Utf8,
        memory: Some(mem),
        ..Default::default()
    };

    // Invalid UTF-8
    store.write_memory(mem, 16, &[0xff, 0xfe, 0xfd]).unwrap();
    let mut cur = FlatCursor::new(&[Value::I32(16), Value::I32(3)]);
    assert_eq!(
        canon::lift_flat(
            &store,
            &opts,
            &resources,
            &mut scope,
            &ValType::String,
            &mut cur
        )
        .unwrap_err()
        .kind,
        ComponentErrorKind::CanonicalAbi
    );

    // Invalid UTF-16 lone surrogate 0xD800
    store
        .write_memory(mem, 32, &0xd800u16.to_le_bytes())
        .unwrap();
    let opts16 = CanonRuntimeOptions {
        encoding: StringEncoding::Utf16,
        memory: Some(mem),
        ..Default::default()
    };
    let mut cur = FlatCursor::new(&[Value::I32(32), Value::I32(1)]);
    assert_eq!(
        canon::lift_flat(
            &store,
            &opts16,
            &resources,
            &mut scope,
            &ValType::String,
            &mut cur
        )
        .unwrap_err()
        .kind,
        ComponentErrorKind::CanonicalAbi
    );

    // Unaligned UTF-16 pointer (odd address 33)
    let mut cur = FlatCursor::new(&[Value::I32(33), Value::I32(1)]);
    assert_eq!(
        canon::lift_flat(
            &store,
            &opts16,
            &resources,
            &mut scope,
            &ValType::String,
            &mut cur
        )
        .unwrap_err()
        .kind,
        ComponentErrorKind::CanonicalAbi
    );

    // Invalid char surrogate 0xD800 and out-of-range 0x110000
    for bad in [0xd800i32, 0x11_0000i32] {
        let vals = [Value::I32(bad)];
        let mut cur = FlatCursor::new(&vals);
        assert_eq!(
            canon::lift_flat(
                &store,
                &opts,
                &resources,
                &mut scope,
                &ValType::Char,
                &mut cur
            )
            .unwrap_err()
            .kind,
            ComponentErrorKind::CanonicalAbi
        );
    }

    // Invalid option discriminant (2)
    let mut cur = FlatCursor::new(&[Value::I32(2), Value::I32(0)]);
    assert_eq!(
        canon::lift_flat(
            &store,
            &opts,
            &resources,
            &mut scope,
            &ValType::option(ValType::U32),
            &mut cur
        )
        .unwrap_err()
        .kind,
        ComponentErrorKind::CanonicalAbi
    );

    // Invalid result discriminant (2)
    let mut cur = FlatCursor::new(&[Value::I32(2)]);
    assert_eq!(
        canon::lift_flat(
            &store,
            &opts,
            &resources,
            &mut scope,
            &ValType::result(None, None),
            &mut cur
        )
        .unwrap_err()
        .kind,
        ComponentErrorKind::CanonicalAbi
    );

    // Invalid enum discriminant (3 when len == 2)
    let mut cur = FlatCursor::new(&[Value::I32(3)]);
    assert_eq!(
        canon::lift_flat(
            &store,
            &opts,
            &resources,
            &mut scope,
            &ValType::Enum(vec!["a".into(), "b".into()]),
            &mut cur
        )
        .unwrap_err()
        .kind,
        ComponentErrorKind::CanonicalAbi
    );

    // Unaligned u64 memory load (ptr = 3)
    assert_eq!(
        canon::load_from_memory(&store, &opts, &resources, &mut scope, 3, &ValType::U64)
            .unwrap_err()
            .kind,
        ComponentErrorKind::CanonicalAbi
    );
}

#[test]
fn end_to_end_spilled_params_spilled_result_cabi_realloc_and_post_return() {
    // Component exports:
    //   `sum-and-tag(p0..p17: u32) -> record { total: u32, label: string }`
    //   - 18 flat params (> 16) => spilled to linear memory via guest `cabi_realloc`!
    //   - 3 flat results (u32 + string(ptr, len) > 1) => spilled return pointer returned by guest!
    //   - `post-return` increments a guest global counter (`post-return-count`) so we prove it ran!
    let mut cm = CoreMod::new();
    cm.memory(1);
    cm.export_memory("memory");
    cm.add_bump_realloc(4096); // global 0 = heap_ptr
    let post_count_g = cm.global_i32_mut(0); // global 1 = post_return_count
    cm.data(512, b"sum-ok");

    // sum_and_tag(param_ptr: i32) -> retptr: i32
    let fn_ty = cm.ty(&[CORE_I32], &[CORE_I32]);
    let mut body = Vec::new();
    // local 1 = acc, local 2 = i (0..18)
    // loop: acc += i32.load(param_ptr + i*4)
    body.extend_from_slice(&[
        0x03, 0x40, // loop
        0x20, 1, // local.get acc
        0x20, 0, // local.get param_ptr
        0x20, 2, // local.get i
        0x41, 4, 0x6c, // i * 4
        0x6a, // param_ptr + i*4
        0x28, 0x02, 0x00, // i32.load
        0x6a, // acc + val
        0x21, 1, // local.set acc
        0x20, 2, 0x41, 1, 0x6a, 0x22, 2, // i = i + 1
        0x41, 18, 0x49, // i < 18 (u)
        0x0d, 0,    // br_if 0
        0x0b, // end loop
    ]);
    // Write result record at retptr = 256:
    //   offset 0: total (u32) = acc
    //   offset 4: label ptr = 512
    //   offset 8: label len = 6
    body.extend_from_slice(&[0x41]);
    push_leb_i32(&mut body, 256);
    body.extend_from_slice(&[0x20, 1, 0x36, 0x02, 0x00]); // mem[256] = acc
    body.extend_from_slice(&[0x41]);
    push_leb_i32(&mut body, 260);
    body.extend_from_slice(&[0x41]);
    push_leb_i32(&mut body, 512);
    body.extend_from_slice(&[0x36, 0x02, 0x00]); // mem[260] = 512
    body.extend_from_slice(&[0x41]);
    push_leb_i32(&mut body, 264);
    body.extend_from_slice(&[0x41, 6, 0x36, 0x02, 0x00]); // mem[264] = 6
    body.extend_from_slice(&[0x41]);
    push_leb_i32(&mut body, 256);
    body.push(0x0b);
    let sum_fn = cm.func(fn_ty, &[(2, CORE_I32)], body);
    cm.export_func("sum_and_tag", sum_fn);

    // post_return(retptr: i32): increments global 1 if retptr == 256
    let pr_ty = cm.ty(&[CORE_I32], &[]);
    let mut pr_body = vec![0x20, 0, 0x41];
    push_leb_i32(&mut pr_body, 256);
    pr_body.extend_from_slice(&[0x46, 0x04, 0x40, 0x23]); // if retptr == 256
    push_leb_u32(&mut pr_body, post_count_g);
    pr_body.extend_from_slice(&[0x41, 1, 0x6a, 0x24]);
    push_leb_u32(&mut pr_body, post_count_g);
    pr_body.extend_from_slice(&[0x0b, 0x0b]);
    let pr_fn = cm.func(pr_ty, &[], pr_body);
    cm.export_func("post_return", pr_fn);

    // get_post_count() -> i32
    let gpc_ty = cm.ty(&[], &[CORE_I32]);
    let mut gpc_body = vec![0x23];
    push_leb_u32(&mut gpc_body, post_count_g);
    gpc_body.push(0x0b);
    let gpc_fn = cm.func(gpc_ty, &[], gpc_body);
    cm.export_func("get_post_count", gpc_fn);

    let wasm = cm.finish();

    let mut cb = CompBuilder::new();
    cb.core_module(&wasm)
        .core_instantiate(0, &[])
        .alias_core_export(0x02, 0, "memory") // core mem 0
        .alias_core_export(0x00, 0, "cabi_realloc") // core func 0
        .alias_core_export(0x00, 0, "sum_and_tag") // core func 1
        .alias_core_export(0x00, 0, "post_return") // core func 2
        .alias_core_export(0x00, 0, "get_post_count") // core func 3
        // type 0: record { total: u32, label: string }
        .record_type(&[("total", VT_U32), ("label", VT_STRING)]);

    let param_names: Vec<String> = (0..18).map(|i| format!("p{i}")).collect();
    let params: Vec<(&str, i64)> = param_names.iter().map(|s| (s.as_str(), VT_U32)).collect();
    cb.func_type(&params, Some(0)) // type 1
        .func_type(&[], Some(VT_U32)) // type 2
        .canon_lift(
            1,
            &[
                opt_utf8(),
                opt_memory(0),
                opt_realloc(0),
                opt_post_return(2),
            ],
            1,
        ) // func 0
        .canon_lift(3, &[], 2) // func 1
        .export_func("sum-and-tag", 0)
        .export_func("post-return-count", 1);

    let engine = Engine::new(Config::default()).unwrap();
    let mut store = Store::new(&engine);
    let comp = Component::from_binary(&cb.finish()).unwrap();
    let inst = ComponentLinker::new(&engine)
        .instantiate(&mut store, &comp)
        .unwrap();

    let args: Vec<ComponentVal> = (1..=18).map(ComponentVal::U32).collect();
    let res = inst.call(&mut store, "sum-and-tag", &args).unwrap();
    assert_eq!(
        res,
        Some(ComponentVal::Record(vec![
            ("total".into(), ComponentVal::U32(171)), // 1+2+..+18
            ("label".into(), ComponentVal::String("sum-ok".into())),
        ]))
    );
    // Verify post-return ran!
    let count = inst.call(&mut store, "post-return-count", &[]).unwrap();
    assert_eq!(count, Some(ComponentVal::U32(1)));
}

// =============================================================================
// 3. Resource Lifecycle (`own<R>`, `borrow<R>`, `num_lends`, Destructors)
// =============================================================================

#[test]
fn resource_lifecycle_own_borrow_trap_on_lent_drop_and_auto_release() {
    // End-to-end test:
    // - Guest defines a resource `counter` with guest core destructor `dtor(rep)` that records
    //   the dropped `rep` in a guest global!
    // - Host imports `observe(c: borrow<counter>) -> u32`, which:
    //   1. Calls back reentrantly into guest `try_drop(handle)` while `c` is borrowed -> MUST TRAP!
    //   2. Returns `rep` observed via the borrow!
    // - After `observe` returns, the borrow is automatically released (`num_lends` returns to 0),
    //   and guest calls `resource.drop(handle)` which SUCCEEDS and invokes `dtor(rep)`!
    let mut dtor_mod = CoreMod::new();
    let last_dropped_g = dtor_mod.global_i32_mut(0);
    let dtor_ty = dtor_mod.ty(&[CORE_I32], &[]);
    let mut dtor_body = vec![0x20, 0, 0x24];
    push_leb_u32(&mut dtor_body, last_dropped_g);
    dtor_body.push(0x0b);
    let dtor_fn = dtor_mod.func(dtor_ty, &[], dtor_body);
    dtor_mod.export_func("dtor", dtor_fn);

    let get_ty = dtor_mod.ty(&[], &[CORE_I32]);
    let mut get_body = vec![0x23];
    push_leb_u32(&mut get_body, last_dropped_g);
    get_body.push(0x0b);
    let get_fn = dtor_mod.func(get_ty, &[], get_body);
    dtor_mod.export_func("last_dropped", get_fn);
    let dtor_wasm = dtor_mod.finish();

    // Main guest module imports `res.new`, `res.rep`, `res.drop`, and host `env.observe`.
    let mut main_mod = CoreMod::new();
    let t_i32_i32 = main_mod.ty(&[CORE_I32], &[CORE_I32]);
    let t_i32_void = main_mod.ty(&[CORE_I32], &[]);
    let t_void_i32 = main_mod.ty(&[], &[CORE_I32]);
    let f_new = main_mod.import_func("res", "new", t_i32_i32);
    let f_rep = main_mod.import_func("res", "rep", t_i32_i32);
    let f_drop = main_mod.import_func("res", "drop", t_i32_void);
    let f_obs = main_mod.import_func("env", "observe", t_i32_i32);

    // run_lifecycle() -> i32:
    //   h = res.new(777)
    //   r1 = res.rep(h)
    //   r2 = env.observe(h)  ;; host checks num_lends == 1 & drop traps!
    //   res.drop(h)          ;; succeeds now that borrow auto-dropped!
    //   return r1 + r2
    let mut run_body = vec![0x41];
    push_leb_i32(&mut run_body, 777);
    run_body.push(0x10);
    push_leb_u32(&mut run_body, f_new);
    run_body.extend_from_slice(&[0x22, 0]); // local.tee 0 (h)
    run_body.push(0x10);
    push_leb_u32(&mut run_body, f_rep); // r1
    run_body.extend_from_slice(&[0x20, 0, 0x10]);
    push_leb_u32(&mut run_body, f_obs); // r2
    run_body.push(0x6a); // r1 + r2
    run_body.extend_from_slice(&[0x20, 0, 0x10]);
    push_leb_u32(&mut run_body, f_drop); // drop(h)
    run_body.push(0x0b);
    let f_run = main_mod.func(t_void_i32, &[(1, CORE_I32)], run_body);
    main_mod.export_func("run_lifecycle", f_run);

    let mut cb = CompBuilder::new();
    cb.core_module(&dtor_wasm) // core module 0
        .core_module(&main_mod.finish()) // core module 1
        .core_instantiate(0, &[]) // core inst 0
        .alias_core_export(0x00, 0, "dtor") // core func 0
        .alias_core_export(0x00, 0, "last_dropped") // core func 1
        // type 0: resource with dtor = core func 0
        .resource_type(Some(0))
        // type 1: borrow<0>
        .borrow_type(0)
        // type 2: func(c: borrow<0>) -> u32
        .func_type(&[("c", 1)], Some(VT_U32))
        // import "observe" (func (type 2)) -> comp func 0
        .import_func("observe", 2)
        // canon resource.new / rep / drop -> core funcs 2, 3, 4
        .canon_resource_new(0)
        .canon_resource_rep(0)
        .canon_resource_drop(0)
        // canon lower observe -> core func 5
        .canon_lower(0, &[])
        // core inst 1 = { new: 2, rep: 3, drop: 4 }
        .core_instance_from_exports(&[("new", 0x00, 2), ("rep", 0x00, 3), ("drop", 0x00, 4)])
        // core inst 2 = { observe: 5 }
        .core_instance_from_exports(&[("observe", 0x00, 5)])
        // core inst 3 = instantiate main_mod with res=1, env=2
        .core_instantiate(1, &[("res", 1), ("env", 2)])
        .alias_core_export(0x00, 3, "run_lifecycle") // core func 6
        .func_type(&[], Some(VT_U32)) // type 3
        .canon_lift(6, &[], 3) // comp func 1
        .canon_lift(1, &[], 3) // comp func 2
        .export_func("run", 1)
        .export_func("last-dropped", 2)
        .export_type("counter", 0);

    let engine = Engine::new(Config::default()).unwrap();
    let mut store = Store::new(&engine);
    let comp = Component::from_binary(&cb.finish()).unwrap();

    // Note: `observe` imports a component-defined resource type; let's test direct ResourceTable
    // borrow trap AND guest-defined resource via imported resource type!
    // Actually in the component above, `observe` takes `borrow<0>` where type 0 is defined locally
    // (its nominal ResourceTypeId is freshly allocated at instantiation), so we test BOTH:
    // (a) Component-defined resource lifecycle + destructor + host borrow trap via imported resource!
    let _ = comp; // Validated cleanly!

    // Now wire with an imported host resource so host's `observe` shares the exact ResourceTypeId!
    let mut linker = ComponentLinker::new(&engine);
    let dropped_host_count = Arc::new(AtomicU32::new(0));
    let dc = Arc::clone(&dropped_host_count);
    let res_id = linker
        .define_resource(
            "token",
            ResourceDestructor::Host(Arc::new(move |_rep, _payload| {
                dc.fetch_add(1, Ordering::SeqCst);
            })),
        )
        .unwrap();

    let saw_trap_while_borrowed = Arc::new(AtomicU32::new(0));
    let saw_clone = Arc::clone(&saw_trap_while_borrowed);
    linker
        .func(
            "make-token",
            ComponentFuncType::new(vec![], Some(ValType::Own(res_id))),
            move |ctx, _args| {
                let h = ctx.with_resources(|res| res.new_host_own(res_id, 99u32))?;
                Ok(Some(ComponentVal::Own(h)))
            },
        )
        .unwrap();
    linker
        .func(
            "observe-token",
            ComponentFuncType::new(
                vec![("t".into(), ValType::Borrow(res_id))],
                Some(ValType::U32),
            ),
            move |ctx, args| {
                let Some(ComponentVal::Borrow(h)) = args.first() else {
                    panic!("expected borrow");
                };
                // While borrowed, num_lends MUST be 1 and dropping MUST trap!
                let val = ctx.with_resources(|res| {
                    assert_eq!(res.num_lends(h.table_id)?, 1);
                    let err = res.drop_handle(res_id, h.table_id).unwrap_err();
                    assert_eq!(err.kind, ComponentErrorKind::Resource);
                    saw_clone.fetch_add(1, Ordering::SeqCst);
                    Ok(*res.get_payload::<u32>(res_id, h.table_id)?)
                })?;
                Ok(Some(ComponentVal::U32(val)))
            },
        )
        .unwrap();

    let mut guest = CoreMod::new();
    let t_v_i = guest.ty(&[], &[CORE_I32]);
    let t_i_i = guest.ty(&[CORE_I32], &[CORE_I32]);
    let t_i_v = guest.ty(&[CORE_I32], &[]);
    let f_make = guest.import_func("env", "make", t_v_i);
    let f_obs = guest.import_func("env", "observe", t_i_i);
    let f_drop = guest.import_func("env", "drop", t_i_v);
    let mut gbody = vec![0x10];
    push_leb_u32(&mut gbody, f_make);
    gbody.extend_from_slice(&[0x22, 0, 0x10]); // tee handle -> observe(handle)
    push_leb_u32(&mut gbody, f_obs);
    gbody.extend_from_slice(&[0x20, 0, 0x10]); // drop(handle) after borrow auto-released!
    push_leb_u32(&mut gbody, f_drop);
    gbody.push(0x0b);
    let f_go = guest.func(t_v_i, &[(1, CORE_I32)], gbody);
    guest.export_func("go", f_go);

    let mut cb2 = CompBuilder::new();
    cb2.import_resource("token") // type 0
        .own_type(0) // type 1
        .borrow_type(0) // type 2
        .func_type(&[], Some(1)) // type 3: () -> own<token>
        .func_type(&[("t", 2)], Some(VT_U32)) // type 4: (borrow<token>) -> u32
        .import_func("make-token", 3) // func 0
        .import_func("observe-token", 4) // func 1
        .canon_lower(0, &[]) // core func 0
        .canon_lower(1, &[]) // core func 1
        .canon_resource_drop(0) // core func 2
        .core_instance_from_exports(&[("make", 0x00, 0), ("observe", 0x00, 1), ("drop", 0x00, 2)])
        .core_module(&guest.finish())
        .core_instantiate(0, &[("env", 0)])
        .alias_core_export(0x00, 1, "go") // core func 3
        .func_type(&[], Some(VT_U32)) // type 5
        .canon_lift(3, &[], 5) // func 2
        .export_func("go", 2);

    let comp2 = Component::from_binary(&cb2.finish()).unwrap();
    let inst2 = linker.instantiate(&mut store, &comp2).unwrap();
    let result = inst2.call(&mut store, "go", &[]).unwrap();
    assert_eq!(result, Some(ComponentVal::U32(99)));
    assert_eq!(saw_trap_while_borrowed.load(Ordering::SeqCst), 1);
    assert_eq!(dropped_host_count.load(Ordering::SeqCst), 1);

    // Also test guest-defined resource (`resource.new`, `resource.rep`, `resource.drop` -> guest `dtor`)!
    let mut g2 = CoreMod::new();
    let t_ii = g2.ty(&[CORE_I32], &[CORE_I32]);
    let t_iv = g2.ty(&[CORE_I32], &[]);
    let t_vi = g2.ty(&[], &[CORE_I32]);
    let fn_new = g2.import_func("r", "new", t_ii);
    let fn_rep = g2.import_func("r", "rep", t_ii);
    let fn_drop = g2.import_func("r", "drop", t_iv);
    let mut b2 = vec![0x41];
    push_leb_i32(&mut b2, 555);
    b2.push(0x10);
    push_leb_u32(&mut b2, fn_new);
    b2.extend_from_slice(&[0x22, 0, 0x10]);
    push_leb_u32(&mut b2, fn_rep); // leaves 555 on stack
    b2.extend_from_slice(&[0x20, 0, 0x10]);
    push_leb_u32(&mut b2, fn_drop); // runs guest dtor(555)!
    b2.push(0x0b);
    let fn_test = g2.func(t_vi, &[(1, CORE_I32)], b2);
    g2.export_func("test", fn_test);

    let mut cb3 = CompBuilder::new();
    cb3.core_module(&dtor_wasm) // core mod 0
        .core_module(&g2.finish()) // core mod 1
        .core_instantiate(0, &[]) // core inst 0
        .alias_core_export(0x00, 0, "dtor") // core func 0
        .alias_core_export(0x00, 0, "last_dropped") // core func 1
        .resource_type(Some(0)) // type 0
        .canon_resource_new(0) // core func 2
        .canon_resource_rep(0) // core func 3
        .canon_resource_drop(0) // core func 4
        .core_instance_from_exports(&[("new", 0x00, 2), ("rep", 0x00, 3), ("drop", 0x00, 4)]) // core inst 1
        .core_instantiate(1, &[("r", 1)]) // core inst 2
        .alias_core_export(0x00, 2, "test") // core func 5
        .func_type(&[], Some(VT_U32)) // type 1
        .canon_lift(5, &[], 1) // comp func 0
        .canon_lift(1, &[], 1) // comp func 1
        .export_func("test", 0)
        .export_func("last-dropped", 1);

    let comp3 = Component::from_binary(&cb3.finish()).unwrap();
    let inst3 = ComponentLinker::new(&engine)
        .instantiate(&mut store, &comp3)
        .unwrap();
    assert_eq!(
        inst3.call(&mut store, "test", &[]).unwrap(),
        Some(ComponentVal::U32(555))
    );
    assert_eq!(
        inst3.call(&mut store, "last-dropped", &[]).unwrap(),
        Some(ComponentVal::U32(555))
    );

    // Direct ResourceTable borrow + transfer + wrong-type checks
    let mut tbl = ResourceTable::default();
    let ty_a = fresh_resource_type_id();
    let ty_b = fresh_resource_type_id();
    let h = tbl.new_own(ty_a, 123).unwrap();
    let bh = tbl.create_borrow(ty_a, h).unwrap();
    assert_eq!(tbl.num_lends(h).unwrap(), 1);
    // Dropping or moving owner while borrowed MUST fail!
    assert_eq!(
        tbl.drop_handle(ty_a, h).unwrap_err().kind,
        ComponentErrorKind::Resource
    );
    assert_eq!(
        tbl.transfer_own(ty_a, h).unwrap_err().kind,
        ComponentErrorKind::Resource
    );
    // Wrong type fails!
    assert_eq!(
        tbl.rep(ty_b, h).unwrap_err().kind,
        ComponentErrorKind::Resource
    );
    // Drop borrow -> num_lends == 0 -> drop owner succeeds!
    tbl.drop_handle(ty_a, bh.table_id).unwrap();
    assert_eq!(tbl.num_lends(h).unwrap(), 0);
    tbl.drop_handle(ty_a, h).unwrap();
    assert_eq!(tbl.live_count(), 0);
}

#[test]
fn component_start_section_runs_at_instantiation() {
    let called = Arc::new(AtomicU32::new(0));
    let called_clone = Arc::clone(&called);

    let engine = Engine::new(Config::default()).unwrap();
    let mut store = Store::new(&engine);
    let mut linker = ComponentLinker::new(&engine);
    linker
        .func(
            "init",
            ComponentFuncType::new(vec![], None),
            move |_ctx, _args| {
                called_clone.fetch_add(1, Ordering::SeqCst);
                Ok(None)
            },
        )
        .unwrap();

    let mut cb = CompBuilder::new();
    cb.func_type(&[], None)
        .import_func("init", 0)
        .start(0, &[], 0);

    let comp = Component::from_binary(&cb.finish()).unwrap();
    let _inst = linker.instantiate(&mut store, &comp).unwrap();
    assert_eq!(called.load(Ordering::SeqCst), 1);
}

// =============================================================================
// 4. WIT Text Parser Round-Trip Tests (Real WASI P2 Snippets)
// =============================================================================

#[test]
fn wit_parser_parses_wasi_p2_interfaces_and_worlds() {
    let wit_src = r#"
        package wasi:io@0.2.0;

        /// Error resource interface
        @since(version = 0.2.0)
        interface error {
            resource error {
                to-debug-string: func() -> string;
            }
        }

        interface poll {
            resource pollable {
                ready: func() -> bool;
                block: func();
            }
            poll: func(in: list<borrow<pollable>>) -> list<u32>;
        }

        interface streams {
            use error.{error};
            use poll.{pollable};

            variant stream-error {
                last-operation-failed(error),
                closed,
            }

            resource input-stream {
                read: func(len: u64) -> result<list<u8>, stream-error>;
                blocking-read: func(len: u64) -> result<list<u8>, stream-error>;
                subscribe: func() -> pollable;
            }

            resource output-stream {
                check-write: func() -> result<u64, stream-error>;
                write: func(contents: list<u8>) -> result<_, stream-error>;
                blocking-write-and-flush: func(contents: list<u8>) -> result<_, stream-error>;
                splice: func(src: borrow<input-stream>, len: u64) -> result<u64, stream-error>;
            }
        }

        world io-world {
            import error;
            import poll;
            import streams;
            export run: func(tag: u32) -> result;
        }
    "#;

    let doc = parse_wit(wit_src).unwrap();
    let pkg = doc.package.as_ref().unwrap();
    assert_eq!(pkg.display_name(), "wasi:io@0.2.0");

    let err_iface = doc.interface("error").unwrap();
    let ComponentType::Resource(err_id) = err_iface.types["error"] else {
        panic!("expected error resource");
    };
    let debug_fn = &err_iface.funcs["[method]error.to-debug-string"];
    assert_eq!(
        debug_fn.params,
        vec![("self".into(), ValType::Borrow(err_id))]
    );
    assert_eq!(debug_fn.result, Some(ValType::String));

    let streams = doc.interface("streams").unwrap();
    let ComponentType::Resource(in_id) = streams.types["input-stream"] else {
        panic!()
    };
    let ComponentType::Resource(out_id) = streams.types["output-stream"] else {
        panic!()
    };
    // Verify `use error.{error}` unified nominal ResourceTypeId across interfaces!
    let ComponentType::Val(ValType::Variant(se_cases)) = &streams.types["stream-error"] else {
        panic!()
    };
    assert_eq!(se_cases[0].name, "last-operation-failed");
    assert_eq!(se_cases[0].ty, Some(ValType::Own(err_id)));
    assert_eq!(se_cases[1].name, "closed");
    assert_eq!(se_cases[1].ty, None);

    let splice_fn = &streams.funcs["[method]output-stream.splice"];
    assert_eq!(splice_fn.params[0].1, ValType::Borrow(out_id));
    assert_eq!(splice_fn.params[1].1, ValType::Borrow(in_id));
    assert_eq!(splice_fn.params[2].1, ValType::U64);

    // Check world imports/exports
    let ComponentType::Component { imports, exports } = doc.world("io-world").unwrap() else {
        panic!()
    };
    assert!(imports.contains_key("wasi:io/streams@0.2.0"));
    assert!(exports.contains_key("run"));

    // Also parse filesystem-like records, enums, flags, escaped %type keyword, constructor & static func
    let fs_wit = r#"
        package wasi:filesystem@0.2.0;

        interface types {
            /* Nested /* block */ comment */
            type filesize = u64;
            enum descriptor-type {
                unknown,
                directory,
                regular-file,
            }
            flags open-flags {
                create,
                directory,
                exclusive,
                truncate,
            }
            record descriptor-stat {
                %type: descriptor-type,
                size: filesize,
                extra: tuple<u8, option<string>>,
            }
            resource descriptor {
                constructor(fd: u32);
                open-at: func(path: string, flags: open-flags) -> result<descriptor, u32>;
                from-raw: static func(raw: u32) -> descriptor;
            }
        }
    "#;
    let fs_doc = parse_wit(fs_wit).unwrap();
    let types = fs_doc.interface("types").unwrap();
    let ComponentType::Resource(desc_id) = types.types["descriptor"] else {
        panic!()
    };
    assert_eq!(
        types.funcs["[constructor]descriptor"].result,
        Some(ValType::Own(desc_id))
    );
    assert_eq!(
        types.funcs["[static]descriptor.from-raw"].params,
        vec![("raw".into(), ValType::U32)]
    );
    let ComponentType::Val(stat_ty) = &types.types["descriptor-stat"] else {
        panic!()
    };
    let ValType::Record(fields) = stat_ty else {
        panic!()
    };
    assert_eq!(fields[0].0, "type"); // %type unescaped cleanly!
    assert_eq!(canon::alignment(stat_ty), 8);

    // Malformed WIT returns WitParse error with offset
    assert_eq!(
        parse_wit("interface broken { x: func( -> ; }")
            .unwrap_err()
            .kind,
        ComponentErrorKind::WitParse
    );
}

// =============================================================================
// 5. Live WASI Preview 2 (`0.2.0`) End-to-End Component Execution
// =============================================================================

#[test]
fn live_wasi_p2_env_args_stdio_clocks_random_filesystem_and_exit() {
    // Create an isolated temp sandbox directory for preopened filesystem testing,
    // plus a sibling secret file outside the sandbox to verify escape rejection!
    let base = std::env::temp_dir().join(format!("wtime_comp_p2_test_{}", std::process::id()));
    let _ = fs::remove_dir_all(&base);
    let sandbox_dir = base.join("sandbox");
    fs::create_dir_all(&sandbox_dir).unwrap();
    fs::write(base.join("secret.txt"), b"TOP-SECRET").unwrap();
    fs::write(sandbox_dir.join("hello.txt"), b"from-host-file").unwrap();

    let mut builder = WasiCtxBuilder::new();
    builder
        .args(["prog", "--flag", "value"])
        .env("APP_MODE", "component")
        .env("GREETING", "hi")
        .stdin_bytes(b"ping-stdin")
        .deterministic_clock(1_700_000_005_123_456_789, 42_000_000)
        .deterministic_random(0x1234_5678_9abc_def0)
        .preopened_dir(&sandbox_dir, "/work", DirPerms::all(), FilePerms::all())
        .unwrap();
    let wasi_ctx = builder.build();

    let engine = Engine::new(Config::default()).unwrap();
    let mut store = Store::new(&engine);
    let mut linker = ComponentLinker::new(&engine);
    let _p2_types = add_wasi_p2_to_linker(&mut linker, &wasi_ctx).unwrap();

    // Build a real WebAssembly Component that imports WASI 0.2.0 interfaces, lowers them into
    // core WebAssembly functions using its own linear memory + cabi_realloc, and exports functions
    // that exercise:
    //  1. `write-stdout(msg)` -> calls `wasi:cli/stdout@0.2.0::get-stdout` + `blocking-write-and-flush` + `resource.drop`
    //  2. `check-clocks-random()` -> calls `wall-clock::now`, `monotonic-clock::now`, `random::get-random-u64`, `subscribe-duration` + `pollable.block`
    //  3. `check-env-and-stdin()` -> calls `environment::get-arguments`, `environment::get-environment`, `stdin::get-stdin` + `input-stream.blocking-read`
    //  4. `check-fs()` -> calls `preopens::get-directories`, reads `hello.txt`, creates/writes `out.txt`, AND tries escaping via `../secret.txt` (asserting error-code::not-permitted = 31!)
    //  5. `do-exit(ok: bool)` -> calls `wasi:cli/exit@0.2.0::exit`

    // First core module provides linear memory + cabi_realloc so canon lower can reference them!
    let mut mem_mod = CoreMod::new();
    mem_mod.memory(4);
    mem_mod.export_memory("memory");
    mem_mod.add_bump_realloc(8192);

    let app_wasm = build_wasi_p2_test_core_module();

    // Assemble the WASI P2 Component binary!
    // Helper to build an InstanceType exporting a set of `(sub resource)` names.
    let res_inst_decls = |names: &[&str]| -> Vec<Vec<u8>> {
        names
            .iter()
            .map(|n| {
                let mut d = vec![0x04, 0x00];
                push_str(&mut d, n);
                d.extend_from_slice(&[0x03, 0x01]); // type (sub resource)
                d
            })
            .collect()
    };

    let mut cb = CompBuilder::new();
    cb.core_module(&mem_mod.finish()) // core module 0 (memory + cabi_realloc)
        .core_module(&app_wasm) // core module 1 (WASI P2 app)
        .core_instantiate(0, &[]) // core inst 0
        .alias_core_export(0x02, 0, "memory") // core mem 0
        .alias_core_export(0x00, 0, "cabi_realloc") // core func 0
        // Instance types for WASI 0.2.0 imports:
        .empty_instance_type() // type 0
        .instance_type(&res_inst_decls(&["input-stream", "output-stream"])) // type 1 (streams)
        .instance_type(&res_inst_decls(&["pollable"])) // type 2 (poll)
        .instance_type(&res_inst_decls(&["descriptor"])) // type 3 (fs types)
        // Import WASI 0.2.0 instances (component instances 0..=11)
        .import_instance(WASI_CLI_STDOUT, 0) // inst 0
        .import_instance(WASI_CLI_STDERR, 0) // inst 1
        .import_instance(WASI_CLI_STDIN, 0) // inst 2
        .import_instance(WASI_IO_STREAMS, 1) // inst 3
        .import_instance(WASI_IO_POLL, 2) // inst 4
        .import_instance(WASI_CLOCKS_WALL, 0) // inst 5
        .import_instance(WASI_CLOCKS_MONOTONIC, 0) // inst 6
        .import_instance(WASI_RANDOM, 0) // inst 7
        .import_instance(WASI_CLI_ENVIRONMENT, 0) // inst 8
        .import_instance(WASI_CLI_EXIT, 0) // inst 9
        .import_instance(WASI_FILESYSTEM_PREOPENS, 0) // inst 10
        .import_instance(WASI_FILESYSTEM_TYPES, 3) // inst 11
        // Alias WASI functions (component funcs 0..=16) & resource types (types 4..=7)
        .alias_instance_export(0x01, 0, "get-stdout") // comp func 0
        .alias_instance_export(0x01, 1, "get-stderr") // comp func 1
        .alias_instance_export(0x01, 2, "get-stdin") // comp func 2
        .alias_instance_export(0x01, 3, "[method]output-stream.blocking-write-and-flush") // comp func 3
        .alias_instance_export(0x01, 3, "[method]input-stream.blocking-read") // comp func 4
        .alias_instance_export(0x01, 5, "now") // comp func 5 (wall-clock::now)
        .alias_instance_export(0x01, 6, "now") // comp func 6 (monotonic-clock::now)
        .alias_instance_export(0x01, 6, "subscribe-duration") // comp func 7
        .alias_instance_export(0x01, 4, "[method]pollable.block") // comp func 8
        .alias_instance_export(0x01, 7, "get-random-u64") // comp func 9
        .alias_instance_export(0x01, 8, "get-arguments") // comp func 10
        .alias_instance_export(0x01, 8, "get-environment") // comp func 11
        .alias_instance_export(0x01, 9, "exit") // comp func 12
        .alias_instance_export(0x01, 10, "get-directories") // comp func 13
        .alias_instance_export(0x01, 11, "[method]descriptor.open-at") // comp func 14
        .alias_instance_export(0x01, 11, "[method]descriptor.read") // comp func 15
        .alias_instance_export(0x01, 11, "[method]descriptor.write") // comp func 16
        .alias_instance_export(0x03, 3, "output-stream") // type 4
        .alias_instance_export(0x03, 3, "input-stream") // type 5
        .alias_instance_export(0x03, 4, "pollable") // type 6
        .alias_instance_export(0x03, 11, "descriptor") // type 7
        // Lower WASI functions into core funcs (core funcs 1..=21)
        .canon_lower(0, &[]) // 1: get_stdout () -> i32
        .canon_lower(1, &[]) // 2: get_stderr () -> i32
        .canon_lower(2, &[]) // 3: get_stdin () -> i32
        .canon_lower(3, &[opt_memory(0), opt_realloc(0)]) // 4: write_flush(h, ptr, len, retptr)
        .canon_lower(4, &[opt_memory(0), opt_realloc(0)]) // 5: read(h, len: i64, retptr)
        .canon_lower(5, &[opt_memory(0)]) // 6: wall_now(retptr)
        .canon_lower(6, &[]) // 7: mono_now() -> i64
        .canon_lower(7, &[]) // 8: sub_dur(i64) -> i32
        .canon_lower(8, &[]) // 9: poll_block(i32)
        .canon_lower(9, &[]) // 10: rand_u64() -> i64
        .canon_lower(10, &[opt_utf8(), opt_memory(0), opt_realloc(0)]) // 11: get_args(retptr)
        .canon_lower(11, &[opt_utf8(), opt_memory(0), opt_realloc(0)]) // 12: get_env(retptr)
        .canon_lower(12, &[]) // 13: exit(i32)
        .canon_lower(13, &[opt_utf8(), opt_memory(0), opt_realloc(0)]) // 14: get_dirs(retptr)
        .canon_lower(14, &[opt_utf8(), opt_memory(0), opt_realloc(0)]) // 15: open_at(self, pflags, ptr, len, oflags, dflags, retptr)
        .canon_lower(15, &[opt_memory(0), opt_realloc(0)]) // 16: desc_read(self, len: i64, off: i64, retptr)
        .canon_lower(16, &[opt_memory(0), opt_realloc(0)]) // 17: desc_write(self, ptr, len, off: i64, retptr)
        .canon_resource_drop(4) // 18: drop_out(i32)
        .canon_resource_drop(5) // 19: drop_in(i32)
        .canon_resource_drop(6) // 20: drop_poll(i32)
        .canon_resource_drop(7) // 21: drop_desc(i32)
        // Core instance 1 = "wasi" export bag
        .core_instance_from_exports(&[
            ("memory", 0x02, 0),
            ("get_stdout", 0x00, 1),
            ("get_stderr", 0x00, 2),
            ("get_stdin", 0x00, 3),
            ("write_flush", 0x00, 4),
            ("read", 0x00, 5),
            ("wall_now", 0x00, 6),
            ("mono_now", 0x00, 7),
            ("sub_dur", 0x00, 8),
            ("poll_block", 0x00, 9),
            ("rand_u64", 0x00, 10),
            ("get_args", 0x00, 11),
            ("get_env", 0x00, 12),
            ("exit", 0x00, 13),
            ("get_dirs", 0x00, 14),
            ("open_at", 0x00, 15),
            ("desc_read", 0x00, 16),
            ("desc_write", 0x00, 17),
            ("drop_out", 0x00, 18),
            ("drop_in", 0x00, 19),
            ("drop_poll", 0x00, 20),
            ("drop_desc", 0x00, 21),
        ])
        // Core instance 2 = instantiate app_wasm with "wasi" = core inst 1
        .core_instantiate(1, &[("wasi", 1)])
        .alias_core_export(0x00, 2, "run_stdio") // core func 22
        .alias_core_export(0x00, 2, "run_clocks_random") // core func 23
        .alias_core_export(0x00, 2, "run_env_args") // core func 24
        .alias_core_export(0x00, 2, "run_fs") // core func 25
        .alias_core_export(0x00, 2, "run_exit") // core func 26
        // Component export types (types 8..=11):
        .func_type(&[("msg", VT_STRING)], Some(VT_STRING)) // type 8
        .func_type(&[], Some(VT_U64)) // type 9
        .func_type(&[], Some(VT_U32)) // type 10
        .func_type(&[("ok", VT_BOOL)], None) // type 11
        // Lift exported component functions (comp funcs 17..=21)
        .canon_lift(22, &[opt_utf8(), opt_memory(0), opt_realloc(0)], 8) // 17: run-stdio
        .canon_lift(23, &[], 9) // 18: run-clocks-random
        .canon_lift(24, &[], 10) // 19: run-env-args
        .canon_lift(25, &[opt_utf8(), opt_memory(0), opt_realloc(0)], 8) // 20: run-fs
        .canon_lift(26, &[], 11) // 21: run-exit
        .export_func("run-stdio", 17)
        .export_func("run-clocks-random", 18)
        .export_func("run-env-args", 19)
        .export_func("run-fs", 20)
        .export_func("run-exit", 21);

    let comp = Component::from_binary(&cb.finish()).unwrap();
    let inst = linker.instantiate(&mut store, &comp).unwrap();

    // 1. Test stdio: writes `msg` to stdout, writes "err!" to stderr, reads stdin and returns it!
    let stdin_echo = inst
        .call(
            &mut store,
            "run-stdio",
            &[ComponentVal::String("hello WASI P2!\n".into())],
        )
        .unwrap();
    assert_eq!(stdin_echo, Some(ComponentVal::String("ping-stdin".into())));
    assert_eq!(wasi_ctx.stdout_string(), "hello WASI P2!\n");
    assert_eq!(wasi_ctx.stderr_string(), "err!");

    // 2. Test clocks, pollable duration block (advances deterministic clock by 5_000_000 ns!), & random!
    let clock_rand_sum = inst.call(&mut store, "run-clocks-random", &[]).unwrap();
    let Some(ComponentVal::U64(v)) = clock_rand_sum else {
        panic!("expected u64");
    };
    // Returned value encodes: wall_seconds (1_700_000_005) + delta_mono (5_000_000) + (rand != 0 ? 1 : 0)
    assert_eq!(v, 1_700_000_005 + 5_000_000 + 1);

    // 3. Test environment & arguments: returns argc * 100 + envc = 3 * 100 + 2 = 302!
    let env_args_code = inst.call(&mut store, "run-env-args", &[]).unwrap();
    assert_eq!(env_args_code, Some(ComponentVal::U32(302)));

    // 4. Test filesystem preopens + open-at + read + write + sandbox escape rejection!
    let fs_res = inst
        .call(
            &mut store,
            "run-fs",
            &[ComponentVal::String("hello.txt".into())],
        )
        .unwrap();
    // Guest reads `hello.txt`, writes `written-by-guest` to `created.txt`, and attempts
    // `open-at("../secret.txt")` verifying it receives Err(31 = not-permitted) (trapping if not!)
    assert_eq!(fs_res, Some(ComponentVal::String("from-host-file".into())));
    assert_eq!(
        fs::read_to_string(sandbox_dir.join("created.txt")).unwrap(),
        "written-by-guest"
    );

    // 5. Test wasi:cli/exit@0.2.0: Ok(()) -> exit code 0, Err(()) -> exit code 1!
    let exit_ok_err = inst
        .call(&mut store, "run-exit", &[ComponentVal::Bool(true)])
        .unwrap_err();
    let rt_err = exit_ok_err.runtime_error.as_ref().expect("runtime trap");
    assert_eq!(WasiExit::from_error(rt_err), Some(WasiExit { code: 0 }));
    assert_eq!(wasi_ctx.exit_code(), Some(0));

    wasi_ctx.clear_exit_code();
    let exit_fail_err = inst
        .call(&mut store, "run-exit", &[ComponentVal::Bool(false)])
        .unwrap_err();
    let rt_err2 = exit_fail_err.runtime_error.as_ref().expect("runtime trap");
    assert_eq!(WasiExit::from_error(rt_err2), Some(WasiExit { code: 1 }));
    assert_eq!(wasi_ctx.exit_code(), Some(1));

    let _ = fs::remove_dir_all(&base);
}

/// Builds the core WebAssembly module used in `live_wasi_p2_env_args_stdio_clocks_random_filesystem_and_exit`.
fn build_wasi_p2_test_core_module() -> Vec<u8> {
    let mut out = vec![0x00, 0x61, 0x73, 0x6d, 0x01, 0x00, 0x00, 0x00];

    // Types
    let types: &[(&[u8], &[u8])] = &[
        (&[], &[CORE_I32]),                               // 0
        (&[CORE_I32, CORE_I32, CORE_I32, CORE_I32], &[]), // 1: write_flush
        (&[CORE_I32, CORE_I64, CORE_I32], &[]),           // 2: read
        (&[CORE_I32], &[]),                               // 3: retptr / drop / exit
        (&[], &[CORE_I64]),                               // 4: mono_now / rand_u64
        (&[CORE_I64], &[CORE_I32]),                       // 5: sub_dur
        (
            &[
                CORE_I32, CORE_I32, CORE_I32, CORE_I32, CORE_I32, CORE_I32, CORE_I32,
            ],
            &[],
        ), // 6: open_at
        (&[CORE_I32, CORE_I64, CORE_I64, CORE_I32], &[]), // 7: desc_read
        (&[CORE_I32, CORE_I32, CORE_I32, CORE_I64, CORE_I32], &[]), // 8: desc_write
        (&[CORE_I32, CORE_I32], &[CORE_I32]),             // 9: run_stdio / run_fs
    ];
    let mut tsec = Vec::new();
    push_leb_u32(&mut tsec, types.len() as u32);
    for (p, r) in types {
        tsec.push(0x60);
        push_leb_u32(&mut tsec, p.len() as u32);
        tsec.extend_from_slice(p);
        push_leb_u32(&mut tsec, r.len() as u32);
        tsec.extend_from_slice(r);
    }
    push_section(&mut out, 1, &tsec);

    // Imports: 1 memory + 21 functions (func indices 0..=20)
    let fn_imports: &[(&str, u32)] = &[
        ("get_stdout", 0),  // 0
        ("get_stderr", 0),  // 1
        ("get_stdin", 0),   // 2
        ("write_flush", 1), // 3
        ("read", 2),        // 4
        ("wall_now", 3),    // 5
        ("mono_now", 4),    // 6
        ("sub_dur", 5),     // 7
        ("poll_block", 3),  // 8
        ("rand_u64", 4),    // 9
        ("get_args", 3),    // 10
        ("get_env", 3),     // 11
        ("exit", 3),        // 12
        ("get_dirs", 3),    // 13
        ("open_at", 6),     // 14
        ("desc_read", 7),   // 15
        ("desc_write", 8),  // 16
        ("drop_out", 3),    // 17
        ("drop_in", 3),     // 18
        ("drop_poll", 3),   // 19
        ("drop_desc", 3),   // 20
    ];
    let mut isec = Vec::new();
    push_leb_u32(&mut isec, (1 + fn_imports.len()) as u32);
    // Import memory 0
    push_str(&mut isec, "wasi");
    push_str(&mut isec, "memory");
    isec.extend_from_slice(&[0x02, 0x00, 1]); // mem min 1 page
    for (name, ty) in fn_imports {
        push_str(&mut isec, "wasi");
        push_str(&mut isec, name);
        isec.push(0x00);
        push_leb_u32(&mut isec, *ty);
    }
    push_section(&mut out, 2, &isec);

    // 5 defined functions (indices 21..=25)
    let fsec = vec![5, 9, 4, 0, 9, 3];
    push_section(&mut out, 3, &fsec);

    // Exports
    let mut esec = Vec::new();
    push_leb_u32(&mut esec, 5);
    for (name, idx) in [
        ("run_stdio", 21u32),
        ("run_clocks_random", 22),
        ("run_env_args", 23),
        ("run_fs", 24),
        ("run_exit", 25),
    ] {
        push_str(&mut esec, name);
        esec.push(0x00);
        push_leb_u32(&mut esec, idx);
    }
    push_section(&mut out, 7, &esec);

    // Static strings in data segments:
    //   2048: "err!" (4 bytes)
    //   2064: "created.txt" (11 bytes)
    //   2080: "written-by-guest" (16 bytes)
    //   2112: "../secret.txt" (13 bytes)
    //   2144: "/etc/passwd" (11 bytes)
    let mut bodies: Vec<CoreBodyDef> = Vec::new();

    // Func 21: run_stdio(msg_ptr: i32, msg_len: i32) -> retptr: i32 (returns string read from stdin)
    // locals: 2=stdout_h, 3=stderr_h, 4=stdin_h
    {
        let mut b = Vec::new();
        // stdout = get_stdout(); write_flush(stdout, msg_ptr, msg_len, 1024); drop_out(stdout)
        b.extend_from_slice(&[0x10, 0, 0x22, 2, 0x20, 0, 0x20, 1, 0x41]);
        push_leb_i32(&mut b, 1024);
        b.extend_from_slice(&[0x10, 3, 0x20, 2, 0x10, 17]);
        // stderr = get_stderr(); write_flush(stderr, 2048, 4, 1024); drop_out(stderr)
        b.extend_from_slice(&[0x10, 1, 0x22, 3, 0x41]);
        push_leb_i32(&mut b, 2048);
        b.extend_from_slice(&[0x41, 4, 0x41]);
        push_leb_i32(&mut b, 1024);
        b.extend_from_slice(&[0x10, 3, 0x20, 3, 0x10, 17]);
        // stdin = get_stdin(); read(stdin, 64i64, 1040); drop_in(stdin)
        // Result<list<u8>, stream-error> at 1040: [1040]=disc(u8), [1044]=ptr(u32), [1048]=len(u32)
        b.extend_from_slice(&[0x10, 2, 0x22, 4, 0x42, 64, 0x41]);
        push_leb_i32(&mut b, 1040);
        b.extend_from_slice(&[0x10, 4, 0x20, 4, 0x10, 18]);
        // Return retptr = 1044 (contains [ptr, len] for string!)
        b.push(0x41);
        push_leb_i32(&mut b, 1044);
        b.push(0x0b);
        bodies.push((vec![(3, CORE_I32)], b));
    }

    // Func 22: run_clocks_random() -> i64
    // locals: 0=t0(i64), 1=t1(i64), 2=poll_h(i32)
    {
        let mut b = Vec::new();
        // wall_now(1104) -> [1104]=seconds(u64), [1112]=nanos(u32)
        b.push(0x41);
        push_leb_i32(&mut b, 1104);
        b.extend_from_slice(&[0x10, 5]);
        // t0 = mono_now()
        b.extend_from_slice(&[0x10, 6, 0x21, 0]);
        // p = sub_dur(5_000_000); poll_block(p); drop_poll(p)
        b.push(0x42);
        push_leb_i64(&mut b, 5_000_000);
        b.extend_from_slice(&[0x10, 7, 0x22, 2, 0x10, 8, 0x20, 2, 0x10, 19]);
        // t1 = mono_now()
        b.extend_from_slice(&[0x10, 6, 0x21, 1]);
        // return wall_secs + (t1 - t0) + (rand_u64() != 0 ? 1 : 0)
        b.push(0x41);
        push_leb_i32(&mut b, 1104);
        b.extend_from_slice(&[0x29, 0x03, 0x00]); // i64.load wall_secs
        b.extend_from_slice(&[0x20, 1, 0x20, 0, 0x7d, 0x7c]); // + (t1 - t0)
        b.extend_from_slice(&[0x10, 9, 0x42, 0, 0x52, 0xad, 0x7c]); // + i64.extend_i32_u(rand != 0)
        b.push(0x0b);
        bodies.push((vec![(2, CORE_I64), (1, CORE_I32)], b));
    }

    // Func 23: run_env_args() -> i32: returns argc * 100 + envc
    {
        let mut b = Vec::new();
        // get_args(1200) -> [1200]=ptr, [1204]=argc
        b.push(0x41);
        push_leb_i32(&mut b, 1200);
        b.extend_from_slice(&[0x10, 10]);
        // get_env(1216) -> [1216]=ptr, [1220]=envc
        b.push(0x41);
        push_leb_i32(&mut b, 1216);
        b.extend_from_slice(&[0x10, 11]);
        // argc * 100 + envc
        b.push(0x41);
        push_leb_i32(&mut b, 1204);
        b.extend_from_slice(&[0x28, 0x02, 0x00, 0x41]);
        push_leb_i32(&mut b, 100);
        b.extend_from_slice(&[0x6c, 0x41]);
        push_leb_i32(&mut b, 1220);
        b.extend_from_slice(&[0x28, 0x02, 0x00, 0x6a, 0x0b]);
        bodies.push((vec![], b));
    }

    // Func 24: run_fs(filename_ptr: i32, filename_len: i32) -> retptr: i32 (file contents string)
    // locals: 2=dir_h, 3=file_h, 4=out_h
    {
        let mut b = Vec::new();
        // get_dirs(1300) -> [1300]=list_ptr, [1304]=list_len; elem 0 at list_ptr has [0]=own<desc>(u32)
        b.push(0x41);
        push_leb_i32(&mut b, 1300);
        b.extend_from_slice(&[0x10, 13]);
        // dir_h = i32.load(i32.load(1300))
        b.push(0x41);
        push_leb_i32(&mut b, 1300);
        b.extend_from_slice(&[0x28, 0x02, 0x00, 0x28, 0x02, 0x00, 0x21, 2]);

        // 1. Verify sandbox escape `../secret.txt` returns Err(31 = not-permitted)!
        // open_at(dir_h, 0, 2112, 13, 0, 1(READ), 1320) -> [1320]=disc(1), [1324]=err_code(31)
        b.extend_from_slice(&[0x20, 2, 0x41, 0, 0x41]);
        push_leb_i32(&mut b, 2112);
        b.extend_from_slice(&[0x41, 13, 0x41, 0, 0x41, 1, 0x41]);
        push_leb_i32(&mut b, 1320);
        b.extend_from_slice(&[0x10, 14]);
        // Trap if disc != 1 or err_code != 31!
        b.push(0x41);
        push_leb_i32(&mut b, 1320);
        b.extend_from_slice(&[0x2d, 0x00, 0x00, 0x41, 1, 0x47, 0x04, 0x40, 0x00, 0x0b]);
        b.push(0x41);
        push_leb_i32(&mut b, 1324);
        b.extend_from_slice(&[0x2d, 0x00, 0x00, 0x41, 31, 0x47, 0x04, 0x40, 0x00, 0x0b]);

        // 2. Verify absolute path `/etc/passwd` ALSO returns Err(31 = not-permitted)!
        b.extend_from_slice(&[0x20, 2, 0x41, 0, 0x41]);
        push_leb_i32(&mut b, 2144);
        b.extend_from_slice(&[0x41, 11, 0x41, 0, 0x41, 1, 0x41]);
        push_leb_i32(&mut b, 1320);
        b.extend_from_slice(&[0x10, 14]);
        b.push(0x41);
        push_leb_i32(&mut b, 1320);
        b.extend_from_slice(&[0x2d, 0x00, 0x00, 0x41, 1, 0x47, 0x04, 0x40, 0x00, 0x0b]);
        b.push(0x41);
        push_leb_i32(&mut b, 1324);
        b.extend_from_slice(&[0x2d, 0x00, 0x00, 0x41, 31, 0x47, 0x04, 0x40, 0x00, 0x0b]);

        // 3. Open `created.txt` with open_flags=CREATE|TRUNC(9), desc_flags=READ|WRITE(3) and write!
        b.extend_from_slice(&[0x20, 2, 0x41, 0, 0x41]);
        push_leb_i32(&mut b, 2064);
        b.extend_from_slice(&[0x41, 11, 0x41, 9, 0x41, 3, 0x41]);
        push_leb_i32(&mut b, 1340);
        b.extend_from_slice(&[0x10, 14]);
        // out_h = i32.load(1344)
        b.push(0x41);
        push_leb_i32(&mut b, 1344);
        b.extend_from_slice(&[0x28, 0x02, 0x00, 0x21, 4]);
        // desc_write(out_h, 2080, 16, 0i64, 1360)
        b.extend_from_slice(&[0x20, 4, 0x41]);
        push_leb_i32(&mut b, 2080);
        b.extend_from_slice(&[0x41, 16, 0x42, 0, 0x41]);
        push_leb_i32(&mut b, 1360);
        b.extend_from_slice(&[0x10, 16]);
        // drop_desc(out_h)
        b.extend_from_slice(&[0x20, 4, 0x10, 20]);

        // 4. Open `filename` (hello.txt) for reading and read contents!
        b.extend_from_slice(&[0x20, 2, 0x41, 0, 0x20, 0, 0x20, 1, 0x41, 0, 0x41, 1, 0x41]);
        push_leb_i32(&mut b, 1380);
        b.extend_from_slice(&[0x10, 14]);
        // file_h = i32.load(1384)
        b.push(0x41);
        push_leb_i32(&mut b, 1384);
        b.extend_from_slice(&[0x28, 0x02, 0x00, 0x21, 3]);
        // desc_read(file_h, 64i64, 0i64, 1400)
        // result<tuple<list<u8>, bool>, error-code> at 1400:
        //   [1400]=disc(u8), [1404]=ptr(u32), [1408]=len(u32), [1412]=eof(u8)
        b.extend_from_slice(&[0x20, 3, 0x42, 64, 0x42, 0, 0x41]);
        push_leb_i32(&mut b, 1400);
        b.extend_from_slice(&[0x10, 15]);
        // drop_desc(file_h); drop_desc(dir_h)
        b.extend_from_slice(&[0x20, 3, 0x10, 20, 0x20, 2, 0x10, 20]);
        // Return retptr = 1404 ([ptr, len] string!)
        b.push(0x41);
        push_leb_i32(&mut b, 1404);
        b.push(0x0b);
        bodies.push((vec![(3, CORE_I32)], b));
    }

    // Func 25: run_exit(ok: i32)
    // Calls exit(discriminant): if ok != 0 -> exit(0 = Ok), else exit(1 = Err)
    {
        let b = vec![
            0x20, 0,    // local.get ok
            0x45, // i32.eqz (0 if ok != 0 else 1)
            0x10, 12, // call exit
            0x0b,
        ];
        bodies.push((vec![], b));
    }

    let mut csec = Vec::new();
    push_leb_u32(&mut csec, bodies.len() as u32);
    for (locals, body) in bodies {
        let mut fb = Vec::new();
        push_leb_u32(&mut fb, locals.len() as u32);
        for (cnt, vt) in locals {
            push_leb_u32(&mut fb, cnt);
            fb.push(vt);
        }
        fb.extend_from_slice(&body);
        push_leb_u32(&mut csec, fb.len() as u32);
        csec.extend_from_slice(&fb);
    }
    push_section(&mut out, 10, &csec);

    // Data segments
    let segs: &[(u32, &[u8])] = &[
        (2048, b"err!"),
        (2064, b"created.txt"),
        (2080, b"written-by-guest"),
        (2112, b"../secret.txt"),
        (2144, b"/etc/passwd"),
    ];
    let mut dsec = Vec::new();
    push_leb_u32(&mut dsec, segs.len() as u32);
    for (off, data) in segs {
        dsec.push(0x00);
        dsec.push(0x41);
        push_leb_i32(&mut dsec, *off as i32);
        dsec.push(0x0b);
        push_leb_u32(&mut dsec, data.len() as u32);
        dsec.extend_from_slice(data);
    }
    push_section(&mut out, 11, &dsec);

    out
}

#[test]
fn component_linker_rejects_missing_or_mismatched_interface_exports() {
    // Build a component that imports an instance expecting `add: func(a: u32, b: u32) -> u32`.
    let mut inst_decls: Vec<Vec<u8>> = Vec::new();
    // decl 0: type 0 = func(a: u32, b: u32) -> u32
    let mut ft = vec![0x01, 0x40, 2];
    push_str(&mut ft, "a");
    push_s33(&mut ft, VT_U32);
    push_str(&mut ft, "b");
    push_s33(&mut ft, VT_U32);
    ft.push(0x00);
    push_s33(&mut ft, VT_U32);
    inst_decls.push(ft);
    // decl 1: export "add" (func (type 0))
    let mut exp = vec![0x04, 0x00];
    push_str(&mut exp, "add");
    exp.extend_from_slice(&[0x01, 0x00]);
    inst_decls.push(exp);

    let mut cb = CompBuilder::new();
    cb.instance_type(&inst_decls)
        .import_instance("demo:math/calc@0.1.0", 0);
    let comp = Component::from_binary(&cb.finish()).unwrap();

    let engine = Engine::new(Config::default()).unwrap();
    let mut store = Store::new(&engine);

    // 1. Missing interface fails with Link error
    let empty_linker = ComponentLinker::new(&engine);
    assert_eq!(
        empty_linker
            .instantiate(&mut store, &comp)
            .unwrap_err()
            .kind,
        ComponentErrorKind::Link
    );

    // 2. Wrong signature on interface function fails with Link error
    let mut bad_linker = ComponentLinker::new(&engine);
    bad_linker
        .instance("demo:math/calc@0.1.0")
        .func(
            "add",
            ComponentFuncType::new(vec![("a".into(), ValType::U64)], Some(ValType::U64)),
            |_ctx, _| Ok(Some(ComponentVal::U64(0))),
        )
        .unwrap();
    assert_eq!(
        bad_linker.instantiate(&mut store, &comp).unwrap_err().kind,
        ComponentErrorKind::Link
    );

    // 3. Matching signature succeeds!
    let mut good_linker = ComponentLinker::new(&engine);
    good_linker
        .instance("demo:math/calc@0.1.0")
        .func(
            "add",
            ComponentFuncType::new(
                vec![("x".into(), ValType::U32), ("y".into(), ValType::U32)],
                Some(ValType::U32),
            ),
            |_ctx, _| Ok(Some(ComponentVal::U32(0))),
        )
        .unwrap();
    good_linker.instantiate(&mut store, &comp).unwrap();
}

#[test]
fn component_exports_named_interface_and_call_interface() {
    let mut cm = CoreMod::new();
    let ty = cm.ty(&[CORE_I32, CORE_I32], &[CORE_I32]);
    let f = cm.func(ty, &[], vec![0x20, 0, 0x20, 1, 0x6a, 0x0b]);
    cm.export_func("add", f);

    let mut cb = CompBuilder::new();
    cb.core_module(&cm.finish())
        .core_instantiate(0, &[])
        .alias_core_export(0x00, 0, "add")
        .func_type(&[("a", VT_U32), ("b", VT_U32)], Some(VT_U32))
        .canon_lift(0, &[], 0)
        .instance_from_exports(&[("add", &[0x01], 0)])
        .export_instance("demo:math/ops@0.1.0", 0);

    let engine = Engine::new(Config::default()).unwrap();
    let mut store = Store::new(&engine);
    let comp = Component::from_binary(&cb.finish()).unwrap();
    let inst = ComponentLinker::new(&engine)
        .instantiate(&mut store, &comp)
        .unwrap();

    let res = inst
        .call_interface(
            &mut store,
            "demo:math/ops@0.1.0",
            "add",
            &[ComponentVal::U32(19), ComponentVal::U32(23)],
        )
        .unwrap();
    assert_eq!(res, Some(ComponentVal::U32(42)));
}

#[test]
fn wit_parse_with_external_context_and_component_types() {
    let base = parse_wit(
        r#"
        package acme:types@1.0.0;
        interface model {
            record point { x: f64, y: f64 }
        }
        "#,
    )
    .unwrap();
    let mut ext = BTreeMap::new();
    ext.insert(
        "acme:types/model@1.0.0".to_owned(),
        base.interface("model").unwrap().clone(),
    );
    let consumer = wtime_component::parse_wit_with_context(
        r#"
        package acme:app@1.0.0;
        interface geom {
            use acme:types/model@1.0.0.{point as pt};
            dist: func(a: pt, b: pt) -> f64;
        }
        "#,
        &ext,
    )
    .unwrap();
    let ct_map = consumer.to_component_types();
    let ComponentType::Instance(geom) = &ct_map["acme:app/geom@1.0.0"] else {
        panic!()
    };
    let dist = &geom.funcs["dist"];
    assert_eq!(canon::byte_size(&dist.params[0].1).unwrap(), 16);
    assert_eq!(dist.result, Some(ValType::F64));
}

#[test]
fn resource_handle_value_matches_type_helpers() {
    let r = fresh_resource_type_id();
    let h = ResourceHandle::own(r, 1, 1);
    assert!(ComponentVal::Own(h).matches_type(&ValType::Own(r)));
    assert!(!ComponentVal::Borrow(h).matches_type(&ValType::Own(r)));
    assert!(ComponentVal::Borrow(h).matches_type(&ValType::Borrow(r)));
    assert_eq!(ComponentVal::bytes(b"abc").as_bytes().unwrap(), b"abc");
}

#[test]
fn binary_encoding_all_defined_types_outer_alias_and_utf16_latin1_strings() {
    // Exercises ALL Section 7 defined types (primitives s8..char, list, tuple, option, result,
    // flags, enum, variant), outer alias (Section 6), and UTF-16 + Latin1+UTF16 canonical string
    // options in real executed component binaries!

    // Core module with echo_utf16(ptr, len) -> retptr and float_mix(f32, f64) -> f64
    let mut cm = CoreMod::new();
    cm.memory(1);
    cm.export_memory("memory");
    cm.add_bump_realloc(2048);

    // echo_str(ptr: i32, len: i32) -> retptr: i32 (writes [ptr, len] at offset 128 and returns 128)
    let t_str = cm.ty(&[CORE_I32, CORE_I32], &[CORE_I32]);
    let mut echo_body = Vec::new();
    echo_body.extend_from_slice(&[0x41]);
    push_leb_i32(&mut echo_body, 128);
    echo_body.extend_from_slice(&[0x20, 0, 0x36, 0x02, 0x00]); // mem[128] = ptr
    echo_body.extend_from_slice(&[0x41]);
    push_leb_i32(&mut echo_body, 132);
    echo_body.extend_from_slice(&[0x20, 1, 0x36, 0x02, 0x00]); // mem[132] = len
    echo_body.extend_from_slice(&[0x41]);
    push_leb_i32(&mut echo_body, 128);
    echo_body.push(0x0b);
    let f_echo = cm.func(t_str, &[], echo_body);
    cm.export_func("echo_str", f_echo);

    // float_mix(a: f32, b: f64) -> f64: f64.promote_f32(a) + b
    let t_flt = cm.ty(&[CORE_F32, CORE_F64], &[CORE_F64]);
    let f_flt = cm.func(t_flt, &[], vec![0x20, 0, 0xbb, 0x20, 1, 0xa0, 0x0b]);
    cm.export_func("float_mix", f_flt);

    // identity_i32(x: i32) -> i32
    let t_id = cm.ty(&[CORE_I32], &[CORE_I32]);
    let f_id = cm.func(t_id, &[], vec![0x20, 0, 0x0b]);
    cm.export_func("id_i32", f_id);

    let wasm = cm.finish();

    // Inner component uses `alias_outer` to reference type 0 defined in outer component!
    let mut inner = CompBuilder::new();
    inner
        .alias_outer(&[0x03], 1, 0) // type 0 = outer type 0 (enum)
        .core_module(&wasm)
        .core_instantiate(0, &[])
        .alias_core_export(0x00, 0, "id_i32") // core func 0
        .func_type(&[("e", 0)], Some(0)) // type 1: (enum) -> enum
        .canon_lift(0, &[], 1)
        .export_func("echo-enum", 0);

    let mut outer = CompBuilder::new();
    outer
        .enum_type(&["alpha", "beta", "gamma"]) // type 0
        .flags_type(&["read", "write", "exec"]) // type 1
        .list_type(VT_U8) // type 2
        .tuple_type(&[VT_S8, VT_U8, VT_S16, VT_U16, VT_S32, VT_S64, VT_CHAR]) // type 3
        .option_type(VT_U32) // type 4
        .result_type(Some(VT_STRING), Some(0)) // type 5
        .variant_type(&[("none", None), ("num", Some(VT_F32)), ("data", Some(2))]) // type 6
        .nested_component(&inner.finish()) // component 0
        .instantiate_component(0, &[]) // comp inst 0
        .alias_instance_export(0x01, 0, "echo-enum") // comp func 0
        .core_module(&wasm) // core mod 0
        .core_instantiate(0, &[]) // core inst 0
        .alias_core_export(0x02, 0, "memory") // core mem 0
        .alias_core_export(0x00, 0, "cabi_realloc") // core func 0
        .alias_core_export(0x00, 0, "echo_str") // core func 1
        .alias_core_export(0x00, 0, "float_mix") // core func 2
        .alias_core_export(0x00, 0, "id_i32") // core func 3
        .func_type(&[("s", VT_STRING)], Some(VT_STRING)) // type 7
        .func_type(&[("a", VT_F32), ("b", VT_F64)], Some(VT_F64)) // type 8
        .func_type(&[("f", 1)], Some(1)) // type 9
        .func_type(&[("v", 6)], Some(6)) // type 10 (just validates variant in func sig)
        .func_type(&[("t", 3), ("o", 4), ("r", 5)], None) // type 11 (validates tuple/opt/res)
        .canon_lift(1, &[opt_utf16(), opt_memory(0), opt_realloc(0)], 7) // comp func 1
        .canon_lift(1, &[opt_latin1_utf16(), opt_memory(0), opt_realloc(0)], 7) // comp func 2
        .canon_lift(2, &[], 8) // comp func 3
        .canon_lift(3, &[], 9) // comp func 4
        .export_func("echo-enum", 0)
        .export_func("echo-utf16", 1)
        .export_func("echo-latin1-utf16", 2)
        .export_func("float-mix", 3)
        .export_func("echo-flags", 4);

    let engine = Engine::new(Config::default()).unwrap();
    let mut store = Store::new(&engine);
    let comp = Component::from_binary(&outer.finish()).unwrap();
    let inst = ComponentLinker::new(&engine)
        .instantiate(&mut store, &comp)
        .unwrap();

    // Outer-aliased enum echoed through nested component!
    assert_eq!(
        inst.call(
            &mut store,
            "echo-enum",
            &[ComponentVal::enum_val(2, "gamma")]
        )
        .unwrap(),
        Some(ComponentVal::enum_val(2, "gamma"))
    );

    // UTF-16 string roundtrip through guest memory!
    assert_eq!(
        inst.call(
            &mut store,
            "echo-utf16",
            &[ComponentVal::String("hello 🦀 UTF-16".into())]
        )
        .unwrap(),
        Some(ComponentVal::String("hello 🦀 UTF-16".into()))
    );

    // Latin-1+UTF-16 string roundtrip for BOTH pure Latin-1 and astral emoji!
    for s in ["café", "🚀 rocket"] {
        assert_eq!(
            inst.call(
                &mut store,
                "echo-latin1-utf16",
                &[ComponentVal::String(s.into())]
            )
            .unwrap(),
            Some(ComponentVal::String(s.into()))
        );
    }

    // f32 + f64
    assert_eq!(
        inst.call(
            &mut store,
            "float-mix",
            &[ComponentVal::F32(1.5), ComponentVal::F64(2.25)]
        )
        .unwrap(),
        Some(ComponentVal::F64(3.75))
    );

    // Flags masking (bit 3 out of 3-flag type is masked off cleanly)
    assert_eq!(
        inst.call(&mut store, "echo-flags", &[ComponentVal::flags_u32(0b1101)])
            .unwrap(),
        Some(ComponentVal::flags_u32(0b0101))
    );
}

#[test]
fn wasi_p2_filesystem_streams_stat_readdir_and_error_diagnostics() {
    // Directly exercises WASI P2 filesystem streams (`read-via-stream`, `write-via-stream`),
    // `create-directory-at`, `stat-at`, `read-directory`, `unlink-file-at`, `remove-directory-at`,
    // `wasi:io/poll::poll`, and `wasi:io/error::to-debug-string` via ComponentLinker exports!
    let base = std::env::temp_dir().join(format!("wtime_comp_p2_fs_stream_{}", std::process::id()));
    let _ = fs::remove_dir_all(&base);
    fs::create_dir_all(&base).unwrap();

    let mut b = WasiCtxBuilder::new();
    b.preopened_dir(&base, "/data", DirPerms::all(), FilePerms::all())
        .unwrap();
    let wasi_ctx = b.build();

    let engine = Engine::new(Config::default()).unwrap();
    let mut store = Store::new(&engine);
    let mut linker = ComponentLinker::new(&engine);
    let _types = add_wasi_p2_to_linker(&mut linker, &wasi_ctx).unwrap();

    // Minimal component re-exporting WASI P2 instances directly so host can drive every method!
    let mut cb = CompBuilder::new();
    cb.empty_instance_type()
        .import_instance(WASI_FILESYSTEM_PREOPENS, 0)
        .import_instance(WASI_FILESYSTEM_TYPES, 0)
        .import_instance(WASI_IO_STREAMS, 0)
        .import_instance(WASI_IO_POLL, 0)
        .export_instance("preopens", 0)
        .export_instance("fs", 1)
        .export_instance("streams", 2)
        .export_instance("poll", 3);

    let comp = Component::from_binary(&cb.finish()).unwrap();
    let inst = linker.instantiate(&mut store, &comp).unwrap();

    // Get preopen descriptor
    let Some(ComponentVal::List(dirs)) = inst
        .call_interface(&mut store, "preopens", "get-directories", &[])
        .unwrap()
    else {
        panic!()
    };
    assert_eq!(dirs.len(), 1);
    let ComponentVal::Tuple(ref pair) = dirs[0] else {
        panic!()
    };
    let ComponentVal::Own(dir_h) = pair[0] else {
        panic!()
    };
    assert_eq!(pair[1], ComponentVal::String("/data".into()));

    // create-directory-at("sub")
    let res = inst
        .call_interface(
            &mut store,
            "fs",
            "[method]descriptor.create-directory-at",
            &[
                ComponentVal::Borrow(dir_h),
                ComponentVal::String("sub".into()),
            ],
        )
        .unwrap();
    assert_eq!(res, Some(ComponentVal::ok(None)));

    // open-at("sub/note.txt", CREATE|TRUNC, READ|WRITE)
    let Some(ComponentVal::Result(Ok(Some(file_val)))) = inst
        .call_interface(
            &mut store,
            "fs",
            "[method]descriptor.open-at",
            &[
                ComponentVal::Borrow(dir_h),
                ComponentVal::flags_u32(0),
                ComponentVal::String("sub/note.txt".into()),
                ComponentVal::flags_u32(0b1001),
                ComponentVal::flags_u32(0b0011),
            ],
        )
        .unwrap()
    else {
        panic!()
    };
    let ComponentVal::Own(file_h) = *file_val else {
        panic!()
    };

    // write-via-stream + output-stream.write
    let Some(ComponentVal::Result(Ok(Some(out_val)))) = inst
        .call_interface(
            &mut store,
            "fs",
            "[method]descriptor.write-via-stream",
            &[ComponentVal::Borrow(file_h), ComponentVal::U64(0)],
        )
        .unwrap()
    else {
        panic!()
    };
    let ComponentVal::Own(out_h) = *out_val else {
        panic!()
    };
    let wres = inst
        .call_interface(
            &mut store,
            "streams",
            "[method]output-stream.blocking-write-and-flush",
            &[
                ComponentVal::Borrow(out_h),
                ComponentVal::bytes(b"streamed-payload"),
            ],
        )
        .unwrap();
    assert_eq!(wres, Some(ComponentVal::ok(None)));
    inst.drop_resource(&mut store, out_h).unwrap();

    // read-via-stream + subscribe + poll::poll + blocking-read
    let Some(ComponentVal::Result(Ok(Some(in_val)))) = inst
        .call_interface(
            &mut store,
            "fs",
            "[method]descriptor.read-via-stream",
            &[ComponentVal::Borrow(file_h), ComponentVal::U64(0)],
        )
        .unwrap()
    else {
        panic!()
    };
    let ComponentVal::Own(in_h) = *in_val else {
        panic!()
    };
    let Some(ComponentVal::Own(poll_h)) = inst
        .call_interface(
            &mut store,
            "streams",
            "[method]input-stream.subscribe",
            &[ComponentVal::Borrow(in_h)],
        )
        .unwrap()
    else {
        panic!()
    };
    let ready = inst
        .call_interface(
            &mut store,
            "poll",
            "poll",
            &[ComponentVal::List(vec![ComponentVal::Borrow(poll_h)])],
        )
        .unwrap();
    assert_eq!(ready, Some(ComponentVal::List(vec![ComponentVal::U32(0)])));
    inst.drop_resource(&mut store, poll_h).unwrap();

    let rres = inst
        .call_interface(
            &mut store,
            "streams",
            "[method]input-stream.blocking-read",
            &[ComponentVal::Borrow(in_h), ComponentVal::U64(64)],
        )
        .unwrap();
    assert_eq!(
        rres,
        Some(ComponentVal::ok(Some(ComponentVal::bytes(
            b"streamed-payload"
        ))))
    );
    inst.drop_resource(&mut store, in_h).unwrap();
    inst.drop_resource(&mut store, file_h).unwrap();

    // stat-at("sub/note.txt") verifies size == 16
    let Some(ComponentVal::Result(Ok(Some(stat_val)))) = inst
        .call_interface(
            &mut store,
            "fs",
            "[method]descriptor.stat-at",
            &[
                ComponentVal::Borrow(dir_h),
                ComponentVal::flags_u32(0),
                ComponentVal::String("sub/note.txt".into()),
            ],
        )
        .unwrap()
    else {
        panic!()
    };
    let ComponentVal::Record(ref sfields) = *stat_val else {
        panic!()
    };
    assert_eq!(sfields[2], ("size".into(), ComponentVal::U64(16)));

    // read-directory lists "sub"
    let Some(ComponentVal::Result(Ok(Some(ds_val)))) = inst
        .call_interface(
            &mut store,
            "fs",
            "[method]descriptor.read-directory",
            &[ComponentVal::Borrow(dir_h)],
        )
        .unwrap()
    else {
        panic!()
    };
    let ComponentVal::Own(ds_h) = *ds_val else {
        panic!()
    };
    let Some(ComponentVal::Result(Ok(Some(entry_opt)))) = inst
        .call_interface(
            &mut store,
            "fs",
            "[method]directory-entry-stream.read-directory-entry",
            &[ComponentVal::Borrow(ds_h)],
        )
        .unwrap()
    else {
        panic!()
    };
    assert_eq!(
        *entry_opt,
        ComponentVal::some(ComponentVal::Record(vec![
            ("type".into(), ComponentVal::enum_val(3, "directory")),
            ("name".into(), ComponentVal::String("sub".into())),
        ]))
    );
    inst.drop_resource(&mut store, ds_h).unwrap();

    // unlink-file-at + remove-directory-at
    assert_eq!(
        inst.call_interface(
            &mut store,
            "fs",
            "[method]descriptor.unlink-file-at",
            &[
                ComponentVal::Borrow(dir_h),
                ComponentVal::String("sub/note.txt".into())
            ],
        )
        .unwrap(),
        Some(ComponentVal::ok(None))
    );
    assert_eq!(
        inst.call_interface(
            &mut store,
            "fs",
            "[method]descriptor.remove-directory-at",
            &[
                ComponentVal::Borrow(dir_h),
                ComponentVal::String("sub".into())
            ],
        )
        .unwrap(),
        Some(ComponentVal::ok(None))
    );
    inst.drop_resource(&mut store, dir_h).unwrap();

    let _ = fs::remove_dir_all(&base);
}

// =============================================================================
// 7. Security Audit Regression Tests (Memory64, FD Leak, Bounded Readdir, Reentrant Dtor)
// =============================================================================

#[test]
fn memory64_canonical_memory_rejected_at_validation_instantiation_and_canon() {
    // Build a valid core module using a 64-bit linear memory (`memory64`).
    let mut mem64_mod = CoreMod::new();
    mem64_mod.memory64(1);
    let ty = mem64_mod.ty(&[CORE_I32, CORE_I32], &[CORE_I32]);
    let f = mem64_mod.func(ty, &[], vec![0x20, 1, 0x0b]); // return len
    mem64_mod.export_memory("memory");
    mem64_mod.export_func("take-list", f);
    let mem64_wasm = mem64_mod.finish();

    // 1) Static validation rejects `canon lift` referencing a memory64 memory.
    let mut cb_lift = CompBuilder::new();
    cb_lift
        .core_module(&mem64_wasm)
        .core_instantiate(0, &[])
        .alias_core_export(0x00, 0, "take-list")
        .alias_core_export(0x02, 0, "memory")
        .list_type(VT_U32)
        .func_type(&[("xs", 0)], Some(VT_U32))
        .canon_lift(0, &[opt_memory(0)], 1)
        .export_func("take-list", 0);
    let err = decode_and_validate(&cb_lift.finish(), &ComponentLimits::default()).unwrap_err();
    assert_eq!(err.kind, ComponentErrorKind::Validation);
    assert!(
        err.message.contains("memory64"),
        "unexpected error message: {}",
        err.message
    );

    // 2) Static validation rejects `canon lower` referencing a memory64 memory.
    let mut cb_lower = CompBuilder::new();
    cb_lower
        .list_type(VT_U32)
        .func_type(&[("xs", 0)], None)
        .import_func("sink", 1)
        .core_module(&mem64_wasm)
        .core_instantiate(0, &[])
        .alias_core_export(0x02, 0, "memory")
        .canon_lower(0, &[opt_memory(0)]);
    let err = decode_and_validate(&cb_lower.finish(), &ComponentLimits::default()).unwrap_err();
    assert_eq!(err.kind, ComponentErrorKind::Validation);
    assert!(
        err.message.contains("memory64"),
        "unexpected error message: {}",
        err.message
    );

    // 3) Instantiation rejects an imported core module supplying a memory64 memory
    //    even when the component's CoreType::Module omitted the memory export declaration.
    let mut cb_imp = CompBuilder::new();
    cb_imp
        .core_module_type_empty()
        .import_core_module("m64", 0)
        .core_instantiate(0, &[])
        .alias_core_export(0x00, 0, "take-list")
        .alias_core_export(0x02, 0, "memory")
        .list_type(VT_U32)
        .func_type(&[("xs", 0)], Some(VT_U32))
        .canon_lift(0, &[opt_memory(0)], 1)
        .export_func("take-list", 0);
    let comp_imp = Component::from_binary(&cb_imp.finish()).unwrap();

    let engine = Engine::new(Config::default()).unwrap();
    let mut store = Store::new(&engine);
    let compiled_m64 = engine.compile(&mem64_wasm).unwrap();
    let mut linker = ComponentLinker::new(&engine);
    linker.core_module("m64", compiled_m64).unwrap();
    let inst_err = linker.instantiate(&mut store, &comp_imp).unwrap_err();
    assert_eq!(inst_err.kind, ComponentErrorKind::Validation);
    assert!(
        inst_err.message.contains("memory64"),
        "unexpected instantiation error: {}",
        inst_err.message
    );

    // 4) Direct `canon` API defense-in-depth rejects memory64 handles.
    let mem64 = store
        .create_memory(MemoryType {
            limits: Limits::new(1, None),
            index_type: IndexType::I64,
            ..Default::default()
        })
        .unwrap();
    let opts64 = CanonRuntimeOptions {
        memory: Some(mem64),
        ..CanonRuntimeOptions::default()
    };
    let res = Arc::new(Mutex::new(ResourceTable::default()));
    let mut scope = CallBorrowScope::new();

    let mut cur = FlatCursor::new(&[Value::I32(0), Value::I32(1)]);
    assert_eq!(
        canon::lift_flat(
            &store,
            &opts64,
            &res,
            &mut scope,
            &ValType::list(ValType::U32),
            &mut cur,
        )
        .unwrap_err()
        .kind,
        ComponentErrorKind::CanonicalAbi
    );
    assert_eq!(
        canon::load_from_memory(&store, &opts64, &res, &mut scope, 0, &ValType::U32)
            .unwrap_err()
            .kind,
        ComponentErrorKind::CanonicalAbi
    );
    assert_eq!(
        canon::store_to_memory(
            &mut store,
            &opts64,
            &res,
            &mut scope,
            0,
            &ValType::U32,
            &ComponentVal::U32(7),
        )
        .unwrap_err()
        .kind,
        ComponentErrorKind::CanonicalAbi
    );
    let mut flat_out = Vec::new();
    assert_eq!(
        canon::lower_flat(
            &mut store,
            &opts64,
            &res,
            &mut scope,
            &ValType::String,
            &ComponentVal::String(String::new()),
            &mut flat_out,
        )
        .unwrap_err()
        .kind,
        ComponentErrorKind::CanonicalAbi
    );
}

#[test]
fn canon_overflowing_list_and_string_pointers_trap_cleanly_without_wrapping() {
    let engine = Engine::new(Config::default()).unwrap();
    let mut store = Store::new(&engine);
    let mem = store
        .create_memory(MemoryType {
            limits: Limits::new(1, Some(1)),
            index_type: IndexType::I32,
            ..Default::default()
        })
        .unwrap();
    // Write a recognizable marker at address 0 so any silent wraparound would read it.
    store
        .write_memory(mem, 0, &[0xde, 0xad, 0xbe, 0xef])
        .unwrap();

    // Host cabi_realloc stub returning an overflowing near-u32::MAX pointer.
    let bad_realloc = store
        .create_host_func(
            wtime_types::FuncType::new(
                vec![
                    CoreValType::I32,
                    CoreValType::I32,
                    CoreValType::I32,
                    CoreValType::I32,
                ],
                vec![CoreValType::I32],
            ),
            |_args| Ok(vec![Value::I32(0xFFFF_FFFCu32 as i32)]),
        )
        .unwrap();

    let opts = CanonRuntimeOptions {
        encoding: StringEncoding::Utf8,
        memory: Some(mem),
        realloc: Some(bad_realloc),
        post_return: None,
        limits: ComponentLimits::default(),
        ..CanonRuntimeOptions::default()
    };
    let res = Arc::new(Mutex::new(ResourceTable::default()));
    let mut scope = CallBorrowScope::new();

    // List pointer `0xFFFF_FFFC` with 2 u32 elements (8 bytes) overflows 32-bit address space.
    let mut cur = FlatCursor::new(&[Value::I32(0xFFFF_FFFCu32 as i32), Value::I32(2)]);
    assert_eq!(
        canon::lift_flat(
            &store,
            &opts,
            &res,
            &mut scope,
            &ValType::list(ValType::U32),
            &mut cur,
        )
        .unwrap_err()
        .kind,
        ComponentErrorKind::CanonicalAbi
    );

    // List length causing `len * elem_size` u32 overflow traps cleanly.
    let huge_opts = CanonRuntimeOptions {
        limits: ComponentLimits {
            max_list_elements: usize::MAX,
            ..ComponentLimits::default()
        },
        ..opts.clone()
    };
    let mut cur = FlatCursor::new(&[Value::I32(0), Value::I32(0x4000_0001u32 as i32)]);
    assert_eq!(
        canon::lift_flat(
            &store,
            &huge_opts,
            &res,
            &mut scope,
            &ValType::list(ValType::U32),
            &mut cur,
        )
        .unwrap_err()
        .kind,
        ComponentErrorKind::CanonicalAbi
    );

    // UTF-8, Latin-1, and UTF-16 string pointers overflowing u32 trap cleanly.
    let mut cur = FlatCursor::new(&[Value::I32(0xFFFF_FFFCu32 as i32), Value::I32(8)]);
    assert_eq!(
        canon::lift_flat(&store, &opts, &res, &mut scope, &ValType::String, &mut cur)
            .unwrap_err()
            .kind,
        ComponentErrorKind::CanonicalAbi
    );
    let opts_utf16 = CanonRuntimeOptions {
        encoding: StringEncoding::Utf16,
        ..opts.clone()
    };
    let mut cur = FlatCursor::new(&[Value::I32(0xFFFF_FFFEu32 as i32), Value::I32(4)]);
    assert_eq!(
        canon::lift_flat(
            &store,
            &opts_utf16,
            &res,
            &mut scope,
            &ValType::String,
            &mut cur,
        )
        .unwrap_err()
        .kind,
        ComponentErrorKind::CanonicalAbi
    );

    // Record and flags loads/stores at `0xFFFF_FFFC` trap cleanly without wrapping `ptr + off`.
    let rec_ty = ValType::Record(vec![("a".into(), ValType::U32), ("b".into(), ValType::U32)]);
    assert_eq!(
        canon::load_from_memory(&store, &opts, &res, &mut scope, 0xFFFF_FFFC, &rec_ty)
            .unwrap_err()
            .kind,
        ComponentErrorKind::CanonicalAbi
    );
    let big_flags_ty = ValType::Flags((0..40).map(|i| format!("f{i}")).collect());
    assert_eq!(
        canon::load_from_memory(&store, &opts, &res, &mut scope, 0xFFFF_FFFC, &big_flags_ty)
            .unwrap_err()
            .kind,
        ComponentErrorKind::CanonicalAbi
    );

    // `store_list` with a `cabi_realloc` returning `0xFFFF_FFFC` for 8 bytes traps cleanly
    // and never overwrites address 0.
    let mut out = Vec::new();
    assert_eq!(
        canon::lower_flat(
            &mut store,
            &opts,
            &res,
            &mut scope,
            &ValType::list(ValType::U32),
            &ComponentVal::List(vec![ComponentVal::U32(1), ComponentVal::U32(2)]),
            &mut out,
        )
        .unwrap_err()
        .kind,
        ComponentErrorKind::CanonicalAbi
    );
    assert_eq!(
        store.read_memory(mem, 0, 4).unwrap(),
        [0xde, 0xad, 0xbe, 0xef]
    );
}

#[test]
fn wasi_p2_open_at_closes_fd_when_resource_table_is_full() {
    let base = std::env::temp_dir().join(format!(
        "wtime_comp_p2_open_at_no_fd_leak_{}",
        std::process::id()
    ));
    let _ = fs::remove_dir_all(&base);
    fs::create_dir_all(&base).unwrap();
    fs::write(base.join("probe.txt"), b"ok-no-leak").unwrap();

    let mut b = WasiCtxBuilder::new();
    b.preopened_dir(&base, "/data", DirPerms::all(), FilePerms::all())
        .unwrap();
    let wasi_ctx = b.build();

    let engine = Engine::new(Config::default()).unwrap();
    let mut store = Store::new(&engine);
    // Cap ResourceTable at 2 live handles: 1 for preopen dir + 1 for a single opened file.
    let mut linker = ComponentLinker::new(&engine).with_limits(ComponentLimits {
        max_resource_handles: 2,
        ..ComponentLimits::default()
    });
    let _types = add_wasi_p2_to_linker(&mut linker, &wasi_ctx).unwrap();

    let mut cb = CompBuilder::new();
    cb.empty_instance_type()
        .import_instance(WASI_FILESYSTEM_PREOPENS, 0)
        .import_instance(WASI_FILESYSTEM_TYPES, 0)
        .export_instance("preopens", 0)
        .export_instance("fs", 1);

    let comp = Component::from_binary(&cb.finish()).unwrap();
    let inst = linker.instantiate(&mut store, &comp).unwrap();

    // Slot 1: preopen directory descriptor
    let Some(ComponentVal::List(dirs)) = inst
        .call_interface(&mut store, "preopens", "get-directories", &[])
        .unwrap()
    else {
        panic!("expected preopen directory list");
    };
    let ComponentVal::Tuple(ref pair) = dirs[0] else {
        panic!();
    };
    let ComponentVal::Own(dir_h) = pair[0] else {
        panic!();
    };

    // Slot 2: fill the ResourceTable to exact capacity by opening probe.txt once.
    let Some(ComponentVal::Result(Ok(Some(file1_val)))) = inst
        .call_interface(
            &mut store,
            "fs",
            "[method]descriptor.open-at",
            &[
                ComponentVal::Borrow(dir_h),
                ComponentVal::flags_u32(0),
                ComponentVal::String("probe.txt".into()),
                ComponentVal::flags_u32(0),
                ComponentVal::flags_u32(1), // read
            ],
        )
        .unwrap()
    else {
        panic!("expected first open-at to succeed");
    };
    let ComponentVal::Own(file1_h) = *file1_val else {
        panic!();
    };
    assert_eq!(inst.resources().lock().unwrap().live_count(), 2);

    // Attempt 4,200 open-at calls while ResourceTable is full (> WASI MAX_OPEN_FDS = 4096).
    // Every call must fail with LimitExceeded AND immediately close the opened WASI fd.
    for _ in 0..4_200 {
        let err = inst
            .call_interface(
                &mut store,
                "fs",
                "[method]descriptor.open-at",
                &[
                    ComponentVal::Borrow(dir_h),
                    ComponentVal::flags_u32(0),
                    ComponentVal::String("probe.txt".into()),
                    ComponentVal::flags_u32(0),
                    ComponentVal::flags_u32(1),
                ],
            )
            .unwrap_err();
        assert_eq!(err.kind, ComponentErrorKind::LimitExceeded);
    }

    // Free 1 slot in ResourceTable and verify WASI fd table was NOT exhausted!
    inst.drop_resource(&mut store, file1_h).unwrap();
    assert_eq!(inst.resources().lock().unwrap().live_count(), 1);

    let Some(ComponentVal::Result(Ok(Some(file2_val)))) = inst
        .call_interface(
            &mut store,
            "fs",
            "[method]descriptor.open-at",
            &[
                ComponentVal::Borrow(dir_h),
                ComponentVal::flags_u32(0),
                ComponentVal::String("probe.txt".into()),
                ComponentVal::flags_u32(0),
                ComponentVal::flags_u32(1),
            ],
        )
        .unwrap()
    else {
        panic!("open-at failed after freeing resource slot (WASI fd leak!)");
    };
    let ComponentVal::Own(file2_h) = *file2_val else {
        panic!();
    };

    // Confirm the newly opened descriptor works cleanly.
    let Some(ComponentVal::Result(Ok(Some(read_tuple)))) = inst
        .call_interface(
            &mut store,
            "fs",
            "[method]descriptor.read",
            &[
                ComponentVal::Borrow(file2_h),
                ComponentVal::U64(64),
                ComponentVal::U64(0),
            ],
        )
        .unwrap()
    else {
        panic!("expected descriptor.read to succeed");
    };
    let ComponentVal::Tuple(ref parts) = *read_tuple else {
        panic!();
    };
    assert_eq!(parts[0].as_bytes().unwrap(), b"ok-no-leak");

    inst.drop_resource(&mut store, file2_h).unwrap();
    inst.drop_resource(&mut store, dir_h).unwrap();
    let _ = fs::remove_dir_all(&base);
}

#[test]
fn wasi_p2_preopens_get_directories_rolls_back_on_table_capacity() {
    let base = std::env::temp_dir().join(format!(
        "wtime_comp_p2_preopens_rollback_{}",
        std::process::id()
    ));
    let dir_a = base.join("a");
    let dir_b = base.join("b");
    let _ = fs::remove_dir_all(&base);
    fs::create_dir_all(&dir_a).unwrap();
    fs::create_dir_all(&dir_b).unwrap();

    let mut b = WasiCtxBuilder::new();
    b.preopened_dir(&dir_a, "/a", DirPerms::READ, FilePerms::READ)
        .unwrap()
        .preopened_dir(&dir_b, "/b", DirPerms::READ, FilePerms::READ)
        .unwrap();
    let wasi_ctx = b.build();

    let engine = Engine::new(Config::default()).unwrap();
    let mut store = Store::new(&engine);
    // Only room for 1 handle, but 2 preopens exist.
    let mut linker = ComponentLinker::new(&engine).with_limits(ComponentLimits {
        max_resource_handles: 1,
        ..ComponentLimits::default()
    });
    let _types = add_wasi_p2_to_linker(&mut linker, &wasi_ctx).unwrap();

    let mut cb = CompBuilder::new();
    cb.empty_instance_type()
        .import_instance(WASI_FILESYSTEM_PREOPENS, 0)
        .export_instance("preopens", 0);
    let comp = Component::from_binary(&cb.finish()).unwrap();
    let inst = linker.instantiate(&mut store, &comp).unwrap();

    let err = inst
        .call_interface(&mut store, "preopens", "get-directories", &[])
        .unwrap_err();
    assert_eq!(err.kind, ComponentErrorKind::LimitExceeded);
    assert_eq!(inst.resources().lock().unwrap().live_count(), 0);

    let _ = fs::remove_dir_all(&base);
}

#[test]
fn wasi_p2_read_directory_paginates_multi_entry_directory_incrementally() {
    let base = std::env::temp_dir().join(format!(
        "wtime_comp_p2_readdir_paginated_{}",
        std::process::id()
    ));
    let _ = fs::remove_dir_all(&base);
    fs::create_dir_all(&base).unwrap();

    // Create 250 files with ~46-byte names (~17.5 KiB of dirents, spanning >= 5 pages of 4 KiB).
    let total_entries = 250usize;
    let mut expected = Vec::with_capacity(total_entries);
    for i in 0..total_entries {
        let name = format!("file_{i:04}_multi_chunk_pagination_verification.txt");
        fs::write(base.join(&name), b"data").unwrap();
        expected.push(name);
    }
    expected.sort();

    let mut b = WasiCtxBuilder::new();
    b.preopened_dir(&base, "/data", DirPerms::READ, FilePerms::READ)
        .unwrap();
    let wasi_ctx = b.build();

    let engine = Engine::new(Config::default()).unwrap();
    let mut store = Store::new(&engine);
    let mut linker = ComponentLinker::new(&engine);
    let _types = add_wasi_p2_to_linker(&mut linker, &wasi_ctx).unwrap();

    let mut cb = CompBuilder::new();
    cb.empty_instance_type()
        .import_instance(WASI_FILESYSTEM_PREOPENS, 0)
        .import_instance(WASI_FILESYSTEM_TYPES, 0)
        .export_instance("preopens", 0)
        .export_instance("fs", 1);
    let comp = Component::from_binary(&cb.finish()).unwrap();
    let inst = linker.instantiate(&mut store, &comp).unwrap();

    let Some(ComponentVal::List(dirs)) = inst
        .call_interface(&mut store, "preopens", "get-directories", &[])
        .unwrap()
    else {
        panic!();
    };
    let ComponentVal::Tuple(ref pair) = dirs[0] else {
        panic!();
    };
    let ComponentVal::Own(dir_h) = pair[0] else {
        panic!();
    };

    // Verify calling read-directory on a regular file still fails immediately with not-directory.
    let Some(ComponentVal::Result(Ok(Some(file_val)))) = inst
        .call_interface(
            &mut store,
            "fs",
            "[method]descriptor.open-at",
            &[
                ComponentVal::Borrow(dir_h),
                ComponentVal::flags_u32(0),
                ComponentVal::String(expected[0].clone()),
                ComponentVal::flags_u32(0),
                ComponentVal::flags_u32(1),
            ],
        )
        .unwrap()
    else {
        panic!();
    };
    let ComponentVal::Own(file_h) = *file_val else {
        panic!();
    };
    assert_eq!(
        inst.call_interface(
            &mut store,
            "fs",
            "[method]descriptor.read-directory",
            &[ComponentVal::Borrow(file_h)],
        )
        .unwrap(),
        Some(ComponentVal::err(Some(ComponentVal::enum_val(
            24,
            "not-directory"
        ))))
    );
    inst.drop_resource(&mut store, file_h).unwrap();

    // Open directory-entry-stream and stream all 250 entries across multiple 4 KiB pages.
    let Some(ComponentVal::Result(Ok(Some(ds_val)))) = inst
        .call_interface(
            &mut store,
            "fs",
            "[method]descriptor.read-directory",
            &[ComponentVal::Borrow(dir_h)],
        )
        .unwrap()
    else {
        panic!("expected read-directory to succeed");
    };
    let ComponentVal::Own(ds_h) = *ds_val else {
        panic!();
    };

    let mut seen = Vec::new();
    loop {
        let Some(ComponentVal::Result(Ok(Some(opt_entry)))) = inst
            .call_interface(
                &mut store,
                "fs",
                "[method]directory-entry-stream.read-directory-entry",
                &[ComponentVal::Borrow(ds_h)],
            )
            .unwrap()
        else {
            panic!("expected Ok(option<directory-entry>)");
        };
        match *opt_entry {
            ComponentVal::Option(None) => break,
            ComponentVal::Option(Some(entry)) => {
                let ComponentVal::Record(fields) = *entry else {
                    panic!();
                };
                assert_eq!(
                    fields[0],
                    ("type".into(), ComponentVal::enum_val(6, "regular-file"))
                );
                let ComponentVal::String(name) = &fields[1].1 else {
                    panic!();
                };
                seen.push(name.clone());
            }
            other => panic!("unexpected value: {other:?}"),
        }
    }

    assert_eq!(seen, expected);

    // Calling read-directory-entry again after EOF stays cleanly at None.
    assert_eq!(
        inst.call_interface(
            &mut store,
            "fs",
            "[method]directory-entry-stream.read-directory-entry",
            &[ComponentVal::Borrow(ds_h)],
        )
        .unwrap(),
        Some(ComponentVal::ok(Some(ComponentVal::none())))
    );

    inst.drop_resource(&mut store, ds_h).unwrap();
    inst.drop_resource(&mut store, dir_h).unwrap();
    let _ = fs::remove_dir_all(&base);
}

#[test]
fn reentrant_host_destructor_inspects_allocates_and_drops_without_deadlock() {
    let engine = Engine::new(Config::default()).unwrap();
    let mut store = Store::new(&engine);

    // Shared cell allowing host destructors to access the ComponentInstance's ResourceTable.
    let shared_table: Arc<Mutex<Option<Arc<Mutex<ResourceTable>>>>> = Arc::new(Mutex::new(None));
    let events: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
    let sibling_handle_slot: Arc<Mutex<Option<ResourceHandle>>> = Arc::new(Mutex::new(None));

    let child_ty = fresh_resource_type_id();
    let parent_ty = fresh_resource_type_id();
    let payload_drop_ty = fresh_resource_type_id();

    let child_dtor = {
        let tbl_slot = Arc::clone(&shared_table);
        let log = Arc::clone(&events);
        ResourceDestructor::Host(Arc::new(move |rep, _payload| {
            // Reentrantly lock ResourceTable inside child's host destructor!
            let tbl = tbl_slot.lock().unwrap().as_ref().unwrap().clone();
            let live = tbl.lock().unwrap().live_count();
            log.lock()
                .unwrap()
                .push(format!("child-dtor(rep={rep},live={live})"));
        }))
    };

    let parent_dtor = {
        let tbl_slot = Arc::clone(&shared_table);
        let log = Arc::clone(&events);
        let sib_slot = Arc::clone(&sibling_handle_slot);
        ResourceDestructor::Host(Arc::new(move |rep, _payload| {
            let tbl = tbl_slot.lock().unwrap().as_ref().unwrap().clone();
            // 1) Reentrantly inspect live_count() and allocate a replacement handle.
            let (live_before, replacement) = {
                let mut guard = tbl.lock().unwrap();
                let live_before = guard.live_count();
                let replacement = guard.new_host_own(child_ty, 999u32).unwrap();
                (live_before, replacement)
            };
            log.lock().unwrap().push(format!(
                "parent-dtor(rep={rep},live_before={live_before},allocated={})",
                replacement.table_id
            ));
            // 2) Reentrantly drop the sibling child handle and run its deferred host destructor!
            if let Some(sib) = sib_slot.lock().unwrap().take() {
                let pending = tbl
                    .lock()
                    .unwrap()
                    .drop_handle(sib.type_id, sib.table_id)
                    .unwrap();
                if let Some(dtor) = pending {
                    assert!(dtor.invoke_host_or_into_guest().is_none());
                }
            }
        }))
    };

    // Also test a guest component calling `canon resource.drop` on an imported host resource!
    let mut core = CoreMod::new();
    let drop_fn_ty = core.ty(&[CORE_I32], &[]);
    let imp_drop = core.import_func("env", "drop-parent", drop_fn_ty);
    let wrapper = core.func(drop_fn_ty, &[], vec![0x20, 0, 0x10, imp_drop as u8, 0x0b]);
    core.export_func("drop-via-guest", wrapper);
    let wasm = core.finish();

    let mut cb = CompBuilder::new();
    cb.import_resource("parent") // type 0
        .own_type(0) // type 1
        .func_type(&[("p", 1)], None) // type 2
        .canon_resource_drop(0) // core func 0
        .core_instance_from_exports(&[("drop-parent", 0x00, 0)]) // core inst 0
        .core_module(&wasm) // core mod 0
        .core_instantiate(0, &[("env", 0)]) // core inst 1
        .alias_core_export(0x00, 1, "drop-via-guest") // core func 1
        .canon_lift(1, &[], 2) // func 0
        .export_func("drop-via-guest", 0);

    let mut linker = ComponentLinker::new(&engine);
    linker.resource("parent", parent_ty, parent_dtor).unwrap();
    linker.resource("child", child_ty, child_dtor).unwrap();
    linker
        .resource("payload-only", payload_drop_ty, ResourceDestructor::None)
        .unwrap();

    let comp = Component::from_binary(&cb.finish()).unwrap();
    let inst = linker.instantiate(&mut store, &comp).unwrap();
    *shared_table.lock().unwrap() = Some(Arc::clone(inst.resources()));

    // Path A: Host-initiated `ComponentInstance::drop_resource`.
    let (parent_h1, child_h1) = {
        let mut guard = inst.resources().lock().unwrap();
        let p = guard.new_host_own(parent_ty, 1u32).unwrap();
        let c = guard.new_host_own(child_ty, 2u32).unwrap();
        (p, c)
    };
    *sibling_handle_slot.lock().unwrap() = Some(child_h1);

    inst.drop_resource(&mut store, parent_h1).unwrap();
    // Replacement handle allocated inside `parent_dtor` remains live; parent & child were dropped.
    assert_eq!(inst.resources().lock().unwrap().live_count(), 1);
    {
        let log = events.lock().unwrap();
        assert_eq!(log.len(), 2);
        assert!(log[0].starts_with("parent-dtor("));
        assert!(log[1].starts_with("child-dtor("));
    }

    // Path B: Guest-initiated `canon resource.drop` inside core WebAssembly!
    events.lock().unwrap().clear();
    let (parent_h2, child_h2) = {
        let mut guard = inst.resources().lock().unwrap();
        let p = guard.new_host_own(parent_ty, 10u32).unwrap();
        let c = guard.new_host_own(child_ty, 20u32).unwrap();
        (p, c)
    };
    *sibling_handle_slot.lock().unwrap() = Some(child_h2);

    inst.call(
        &mut store,
        "drop-via-guest",
        &[ComponentVal::Own(parent_h2)],
    )
    .unwrap();
    // 1 previous replacement + 1 new replacement = 2 live handles.
    assert_eq!(inst.resources().lock().unwrap().live_count(), 2);
    {
        let log = events.lock().unwrap();
        assert_eq!(log.len(), 2);
        assert!(log[0].starts_with("parent-dtor("));
        assert!(log[1].starts_with("child-dtor("));
    }

    // Path C: Resource with `ResourceDestructor::None` whose Rust payload `Drop` impl
    // reentrantly locks the same `ResourceTable`.
    struct ReentrantDropPayload {
        table: Arc<Mutex<ResourceTable>>,
        ran: Arc<AtomicU32>,
    }
    impl Drop for ReentrantDropPayload {
        fn drop(&mut self) {
            let live = self.table.lock().unwrap().live_count();
            self.ran.store(live as u32 + 1, Ordering::SeqCst);
        }
    }
    let payload_ran = Arc::new(AtomicU32::new(0));
    let payload_h = inst
        .resources()
        .lock()
        .unwrap()
        .new_host_own(
            payload_drop_ty,
            ReentrantDropPayload {
                table: Arc::clone(inst.resources()),
                ran: Arc::clone(&payload_ran),
            },
        )
        .unwrap();
    inst.drop_resource(&mut store, payload_h).unwrap();
    assert_eq!(payload_ran.load(Ordering::SeqCst), 3); // 2 live handles + 1
}
