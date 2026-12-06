//! End-to-end integration and security tests for sound precompiled `.cwasm` component bundles
//! (`WTCMP01\0`) across `wtime-aot-host` and `wtime-component-host`.

use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, OnceLock};
use std::thread;

use wtime_aot_host::{Config, Engine, Module, OptLevel, Store};
use wtime_component_host::{
    BinaryKind, COMPONENT_HEADER, CORE_WASM_HEADER, ComponentLimits, ComponentVal, NativeComponent,
    NativeComponentLinker, PRECOMPILED_COMPONENT_MAGIC, PrecompiledBundle, PrecompiledKind,
    WasiHostCtx, WasiHostCtxBuilder, add_wasi_p2_to_linker, detect_binary_kind,
    detect_precompiled_kind, run_wasi_p2_command,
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
const COMP_S32: u8 = 0x7a;

#[derive(Default)]
struct CoreMod {
    types: Vec<(Vec<u8>, Vec<u8>)>,
    imports: Vec<(String, String, u8, u32)>,
    funcs: Vec<(u32, Vec<u8>)>,
    exports: Vec<(String, u8, u32)>,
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
        let idx = self.imports.len() as u32;
        self.imports
            .push((module.to_owned(), name.to_owned(), 0x00, type_idx));
        idx
    }

    fn func(&mut self, type_idx: u32, body: Vec<u8>) -> u32 {
        let idx = self.imports.len() as u32 + self.funcs.len() as u32;
        self.funcs.push((type_idx, body));
        idx
    }

    fn export_func(&mut self, name: &str, idx: u32) {
        self.exports.push((name.to_owned(), 0x00, idx));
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
            for (ty, _) in &self.funcs {
                push_leb_u32(&mut s, *ty);
            }
            push_section(&mut out, 3, &s);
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
            for (_, body) in &self.funcs {
                let mut fn_bytes = vec![0u8]; // 0 locals
                fn_bytes.extend_from_slice(body);
                push_leb_u32(&mut s, fn_bytes.len() as u32);
                s.extend_from_slice(&fn_bytes);
            }
            push_section(&mut out, 10, &s);
        }
        out
    }
}

struct CompBuilder {
    bytes: Vec<u8>,
    core_mods: u32,
    core_insts: u32,
    core_funcs: u32,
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

    fn func_type_prim(&mut self, params: &[(&str, u8)], result: Option<u8>) -> u32 {
        let mut b = vec![0x40];
        push_leb_u32(&mut b, params.len() as u32);
        for (name, vt) in params {
            push_str(&mut b, name);
            b.push(*vt);
        }
        match result {
            Some(rt) => {
                b.push(0x00);
                b.push(rt);
            }
            None => {
                b.push(0x01);
                b.push(0x00);
            }
        }
        let mut s = Vec::new();
        push_leb_u32(&mut s, 1);
        s.extend_from_slice(&b);
        push_section(&mut self.bytes, 7, &s);
        let idx = self.types;
        self.types += 1;
        idx
    }

    fn canon_lift(&mut self, core_func: u32, type_idx: u32) -> u32 {
        let mut s = Vec::new();
        push_leb_u32(&mut s, 1);
        s.extend_from_slice(&[0x00, 0x00]);
        push_leb_u32(&mut s, core_func);
        push_leb_u32(&mut s, 0); // 0 canon options
        push_leb_u32(&mut s, type_idx);
        push_section(&mut self.bytes, 8, &s);
        let idx = self.funcs;
        self.funcs += 1;
        idx
    }

    fn canon_lower(&mut self, func_idx: u32) -> u32 {
        let mut s = Vec::new();
        push_leb_u32(&mut s, 1);
        s.extend_from_slice(&[0x01, 0x00]);
        push_leb_u32(&mut s, func_idx);
        push_leb_u32(&mut s, 0); // 0 canon options
        push_section(&mut self.bytes, 8, &s);
        let idx = self.core_funcs;
        self.core_funcs += 1;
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

    fn finish(self) -> Vec<u8> {
        self.bytes
    }
}

/// Builds a 2-module component (`mod_a::mul` wired into `mod_b::fma(a, b, c) = a * b + c`).
/// Returns `(component_bytes, mod_a_wasm, mod_b_wasm)`.
fn build_multi_module_component() -> (Vec<u8>, Vec<u8>, Vec<u8>) {
    let mut mod_a = CoreMod::new();
    let ty_mul = mod_a.ty(&[CORE_I32, CORE_I32], &[CORE_I32]);
    // local.get 0, local.get 1, i32.mul, end
    let f_mul = mod_a.func(ty_mul, vec![0x20, 0, 0x20, 1, 0x6c, 0x0b]);
    mod_a.export_func("mul", f_mul);
    let mod_a_bytes = mod_a.finish();

    let mut mod_b = CoreMod::new();
    let ty_imp = mod_b.ty(&[CORE_I32, CORE_I32], &[CORE_I32]);
    let imp_mul = mod_b.import_func("math", "mul", ty_imp);
    let ty_fma = mod_b.ty(&[CORE_I32, CORE_I32, CORE_I32], &[CORE_I32]);
    // call imp_mul(local 0, local 1); local.get 2; i32.add; end
    let f_fma = mod_b.func(
        ty_fma,
        vec![0x20, 0, 0x20, 1, 0x10, imp_mul as u8, 0x20, 2, 0x6a, 0x0b],
    );
    mod_b.export_func("fma", f_fma);
    let mod_b_bytes = mod_b.finish();

    let mut cb = CompBuilder::new();
    let ma = cb.core_module(&mod_a_bytes);
    let mb = cb.core_module(&mod_b_bytes);
    let inst_a = cb.instantiate_core(ma, &[]);
    let inst_b = cb.instantiate_core(mb, &[("math", inst_a)]);
    let core_fma = cb.alias_core_func(inst_b, "fma");
    let ty = cb.func_type_prim(
        &[("a", COMP_S32), ("b", COMP_S32), ("c", COMP_S32)],
        Some(COMP_S32),
    );
    let lifted = cb.canon_lift(core_fma, ty);
    cb.export_func("fma", lifted);
    (cb.finish(), mod_a_bytes, mod_b_bytes)
}

/// Builds a 3-level nested component exercising DFS module ordering across interleaved
/// `CoreModule` and nested `Component` sections:
/// - Root CoreModule 0 (`add10(x) = x + 10`)
/// - Nested Component 1 containing:
///   - Inner CoreModule (`double(x) = x * 2`)
///   - Deeper Nested Component containing Deep CoreModule (`sub3(x) = x - 3`)
///   - Exports `transform(x) = sub3(double(x))`
/// - Root CoreModule 1 (`combine(x) = add10(x) + transform(x)`)
fn build_nested_component() -> Vec<u8> {
    // Deepest nested component: sub3(x) = x - 3
    let mut deep_mod = CoreMod::new();
    let ty1 = deep_mod.ty(&[CORE_I32], &[CORE_I32]);
    let f_sub3 = deep_mod.func(ty1, vec![0x20, 0, 0x41, 3, 0x6b, 0x0b]);
    deep_mod.export_func("sub3", f_sub3);
    let deep_wasm = deep_mod.finish();

    let mut deep_cb = CompBuilder::new();
    let dm = deep_cb.core_module(&deep_wasm);
    let di = deep_cb.instantiate_core(dm, &[]);
    let df = deep_cb.alias_core_func(di, "sub3");
    let dty = deep_cb.func_type_prim(&[("x", COMP_S32)], Some(COMP_S32));
    let dl = deep_cb.canon_lift(df, dty);
    deep_cb.export_func("sub3", dl);
    let deep_comp = deep_cb.finish();

    // Middle nested component: double(x) = x * 2, calls deep::sub3 -> transform(x) = (x * 2) - 3
    let mut mid_mod = CoreMod::new();
    let mty1 = mid_mod.ty(&[CORE_I32], &[CORE_I32]);
    let imp_sub3 = mid_mod.import_func("deep", "sub3", mty1);
    let f_xform = mid_mod.func(
        mty1,
        vec![0x20, 0, 0x41, 2, 0x6c, 0x10, imp_sub3 as u8, 0x0b],
    );
    mid_mod.export_func("transform", f_xform);
    let mid_wasm = mid_mod.finish();

    let mut mid_cb = CompBuilder::new();
    let mm = mid_cb.core_module(&mid_wasm);
    let dc = mid_cb.nested_component(&deep_comp);
    let dinst = mid_cb.instantiate_component(dc, &[]);
    let comp_sub3 = mid_cb.alias_instance_func(dinst, "sub3");
    let lowered_sub3 = mid_cb.canon_lower(comp_sub3);
    let deep_arg = mid_cb.core_instance_from_exports(&[("sub3", 0x00, lowered_sub3)]);
    let mi = mid_cb.instantiate_core(mm, &[("deep", deep_arg)]);
    let mf = mid_cb.alias_core_func(mi, "transform");
    let mty = mid_cb.func_type_prim(&[("x", COMP_S32)], Some(COMP_S32));
    let ml = mid_cb.canon_lift(mf, mty);
    mid_cb.export_func("transform", ml);
    let mid_comp = mid_cb.finish();

    // Root CoreModule 0: add10(x) = x + 10
    let mut root_mod0 = CoreMod::new();
    let rty0 = root_mod0.ty(&[CORE_I32], &[CORE_I32]);
    let f_add10 = root_mod0.func(rty0, vec![0x20, 0, 0x41, 10, 0x6a, 0x0b]);
    root_mod0.export_func("add10", f_add10);
    let root_wasm0 = root_mod0.finish();

    // Root CoreModule 1: combine(x) = add10(x) + transform(x) = (x + 10) + (2*x - 3) = 3*x + 7
    let mut root_mod1 = CoreMod::new();
    let rty1 = root_mod1.ty(&[CORE_I32], &[CORE_I32]);
    let imp_add10 = root_mod1.import_func("a", "add10", rty1);
    let imp_xform = root_mod1.import_func("b", "transform", rty1);
    let f_combine = root_mod1.func(
        rty1,
        vec![
            0x20,
            0,
            0x10,
            imp_add10 as u8,
            0x20,
            0,
            0x10,
            imp_xform as u8,
            0x6a,
            0x0b,
        ],
    );
    root_mod1.export_func("combine", f_combine);
    let root_wasm1 = root_mod1.finish();

    let mut root_cb = CompBuilder::new();
    let rm0 = root_cb.core_module(&root_wasm0);
    let nc = root_cb.nested_component(&mid_comp);
    let rm1 = root_cb.core_module(&root_wasm1);

    let ri0 = root_cb.instantiate_core(rm0, &[]);
    let ninst = root_cb.instantiate_component(nc, &[]);
    let comp_xform = root_cb.alias_instance_func(ninst, "transform");
    let lowered_xform = root_cb.canon_lower(comp_xform);
    let b_arg = root_cb.core_instance_from_exports(&[("transform", 0x00, lowered_xform)]);
    let ri1 = root_cb.instantiate_core(rm1, &[("a", ri0), ("b", b_arg)]);

    let cf = root_cb.alias_core_func(ri1, "combine");
    let cty = root_cb.func_type_prim(&[("x", COMP_S32)], Some(COMP_S32));
    let cl = root_cb.canon_lift(cf, cty);
    root_cb.export_func("combine", cl);
    root_cb.finish()
}

// =============================================================================
// Temp Directory Helper
// =============================================================================

static NEXT_TMP_ID: AtomicU64 = AtomicU64::new(1);

struct TempDir(PathBuf);

impl TempDir {
    fn new(tag: &str) -> Self {
        use std::collections::hash_map::RandomState;
        use std::hash::{BuildHasher, Hasher};

        let base = std::env::temp_dir();
        for attempt in 0..64u64 {
            let seq = NEXT_TMP_ID.fetch_add(1, Ordering::Relaxed);
            let mut hasher = RandomState::new().build_hasher();
            hasher.write_u64(seq);
            hasher.write_u64(attempt);
            hasher.write_u32(std::process::id());
            let nonce = hasher.finish();
            let path = base.join(format!(
                "wtime_precompile_cwasm_{tag}_{}_{nonce:016x}",
                std::process::id()
            ));
            #[cfg(unix)]
            let res = {
                use std::os::unix::fs::DirBuilderExt;
                fs::DirBuilder::new().mode(0o700).create(&path)
            };
            #[cfg(not(unix))]
            let res = fs::create_dir(&path);

            match res {
                Ok(()) => return Self(path),
                Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => continue,
                Err(e) => panic!("create private temp dir '{}': {e}", path.display()),
            }
        }
        panic!("failed to create unique private temp dir after 64 attempts");
    }

    fn path(&self) -> &Path {
        &self.0
    }

    fn write_new(&self, name: &str, bytes: &[u8]) -> PathBuf {
        use std::io::Write;
        let path = self.0.join(name);
        let mut f = fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&path)
            .expect("create_new file in private temp dir");
        f.write_all(bytes).expect("write file bytes");
        f.sync_all().expect("sync file");
        path
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

// =============================================================================
// Core Integration & Security Tests
// =============================================================================

#[test]
fn multi_module_component_serialize_deserialize_file_and_execute_without_compiler() {
    let (comp_bytes, _, _) = build_multi_module_component();
    assert_eq!(detect_binary_kind(&comp_bytes), Some(BinaryKind::Component));
    assert_eq!(detect_precompiled_kind(&comp_bytes), None);

    // 1. Compile and serialize to `.cwasm` on a compiler-enabled Engine.
    let compile_engine = Engine::default();
    let compiled = NativeComponent::from_binary(&compile_engine, &comp_bytes).unwrap();
    let cwasm = compiled.serialize().unwrap();
    assert!(cwasm.starts_with(&PRECOMPILED_COMPONENT_MAGIC));
    assert_eq!(
        detect_precompiled_kind(&cwasm),
        Some(PrecompiledKind::Component)
    );

    // 2. Construct a runtime-only Engine with AOT compilation disabled!
    let mut run_cfg = Config::new();
    run_cfg.enable_compiler(false);
    let run_engine = Engine::new(&run_cfg).unwrap();

    // Confirm compiling raw bytes fails when compiler is disabled.
    assert!(
        NativeComponent::from_binary(&run_engine, &comp_bytes).is_err(),
        "raw compilation must fail when compiler is disabled"
    );

    // 3. Deserialize from memory and from disk, then safely construct NativeComponent with ZERO
    //    AOT compilation.
    let tmp = TempDir::new("multi-mod");
    let cwasm_path = tmp.write_new("multi.cwasm", &cwasm);

    // SAFETY: `cwasm` was just produced by `NativeComponent::serialize` in this process.
    let bundle_mem = unsafe { PrecompiledBundle::deserialize(&run_engine, &cwasm) }.unwrap();
    assert_eq!(bundle_mem.modules().len(), 2);
    let comp_from_mem = NativeComponent::from_precompiled_bundle(&run_engine, bundle_mem).unwrap();

    // SAFETY: `cwasm_path` holds the exact trusted bytes just written above.
    let bundle_file =
        unsafe { PrecompiledBundle::deserialize_file(&run_engine, &cwasm_path) }.unwrap();
    let comp_from_file =
        NativeComponent::from_precompiled_bundle(&run_engine, bundle_file).unwrap();

    for comp in [&comp_from_mem, &comp_from_file] {
        let linker = NativeComponentLinker::<()>::new(&run_engine);
        let mut store = Store::new(&run_engine, ());
        let inst = linker.instantiate(&mut store, comp).unwrap();
        let res = inst
            .call(
                &mut store,
                "fma",
                &[
                    ComponentVal::S32(6),
                    ComponentVal::S32(7),
                    ComponentVal::S32(10),
                ],
            )
            .unwrap();
        assert_eq!(res, Some(ComponentVal::S32(52)));
    }

    // 4. Re-serializing a component loaded from a PrecompiledBundle must also round-trip cleanly!
    let reserialized = comp_from_mem.serialize().unwrap();
    assert_eq!(
        detect_precompiled_kind(&reserialized),
        Some(PrecompiledKind::Component)
    );
    // SAFETY: `reserialized` was just produced by `NativeComponent::serialize`.
    let bundle2 = unsafe { PrecompiledBundle::deserialize(&run_engine, &reserialized) }.unwrap();
    let comp2 = NativeComponent::from_precompiled_bundle(&run_engine, bundle2).unwrap();
    let linker = NativeComponentLinker::<()>::new(&run_engine);
    let mut store = Store::new(&run_engine, ());
    let inst = linker.instantiate(&mut store, &comp2).unwrap();
    assert_eq!(
        inst.call(
            &mut store,
            "fma",
            &[
                ComponentVal::S32(-3),
                ComponentVal::S32(4),
                ComponentVal::S32(20),
            ],
        )
        .unwrap(),
        Some(ComponentVal::S32(8))
    );
}

#[test]
fn nested_component_dfs_round_trip_and_instance_pre_multithreaded_reuse() {
    let nested_bytes = build_nested_component();
    let compile_engine = Engine::default();
    let compiled = NativeComponent::from_binary(&compile_engine, &nested_bytes).unwrap();
    let cwasm = compiled.serialize().unwrap();

    let mut run_cfg = Config::new();
    run_cfg.enable_compiler(false);
    let run_engine = Engine::new(&run_cfg).unwrap();

    // SAFETY: `cwasm` was just produced by `NativeComponent::serialize`.
    let bundle = unsafe { PrecompiledBundle::deserialize(&run_engine, &cwasm) }.unwrap();
    // 4 embedded core modules total across 3 component nesting levels!
    assert_eq!(bundle.modules().len(), 4);
    let precompiled = NativeComponent::from_precompiled_bundle(&run_engine, bundle).unwrap();

    let linker = NativeComponentLinker::<()>::new(&run_engine);
    let pre = Arc::new(linker.instantiate_pre(&precompiled).unwrap());

    let mut handles = Vec::new();
    for tid in 0..6i32 {
        let eng = run_engine.clone();
        let pre_clone = Arc::clone(&pre);
        handles.push(thread::spawn(move || {
            for i in 0..4i32 {
                let x = tid * 10 + i;
                let mut store = Store::new(&eng, ());
                let inst = pre_clone.instantiate(&mut store).unwrap();
                let out = inst
                    .call(&mut store, "combine", &[ComponentVal::S32(x)])
                    .unwrap();
                // combine(x) = (x + 10) + (2*x - 3) = 3*x + 7
                assert_eq!(out, Some(ComponentVal::S32(3 * x + 7)));
            }
        }));
    }
    for h in handles {
        h.join().unwrap();
    }
}

#[test]
fn precompiled_bundle_rejects_mismatched_engine_corruption_truncation_and_swapped_modules() {
    let (comp_bytes, mod_a_wasm, mod_b_wasm) = build_multi_module_component();
    let engine = Engine::default();
    let compiled = NativeComponent::from_binary(&engine, &comp_bytes).unwrap();
    let cwasm = compiled.serialize().unwrap();

    // 1. Mismatched Engine configurations (fuel, spectre, opt_level).
    for (label, mut cfg) in [
        ("consume_fuel", {
            let mut c = Config::new();
            c.consume_fuel(true);
            c
        }),
        ("spectre_mitigations", {
            let mut c = Config::new();
            c.spectre_mitigations(true);
            c
        }),
        ("opt_level", {
            let mut c = Config::new();
            c.opt_level(OptLevel::None);
            c
        }),
    ] {
        cfg.enable_compiler(false);
        let mismatched = Engine::new(&cfg).unwrap();
        let err = unsafe { PrecompiledBundle::deserialize(&mismatched, &cwasm) }.unwrap_err();
        assert!(
            err.to_string().contains("compatibility hash")
                || err.to_string().contains("fingerprint"),
            "expected config mismatch for {label}, got: {err}"
        );
    }

    // 2. Bit-flip corruption in body and in header.
    let mut flipped_body = cwasm.clone();
    let body_idx = flipped_body.len() - 17;
    flipped_body[body_idx] ^= 0x80;
    let err = unsafe { PrecompiledBundle::deserialize(&engine, &flipped_body) }.unwrap_err();
    assert!(
        err.to_string().contains("SHA-256"),
        "expected SHA-256 mismatch on body flip, got: {err}"
    );

    let mut flipped_fp = cwasm.clone();
    flipped_fp[24] ^= 0x01;
    let err = unsafe { PrecompiledBundle::deserialize(&engine, &flipped_fp) }.unwrap_err();
    assert!(
        err.to_string().contains("fingerprint"),
        "expected fingerprint mismatch on header flip, got: {err}"
    );

    // 3. Truncation at header and mid-body.
    assert!(unsafe { PrecompiledBundle::deserialize(&engine, &cwasm[..32]) }.is_err());
    assert!(unsafe { PrecompiledBundle::deserialize(&engine, &cwasm[..cwasm.len() - 1]) }.is_err());

    // 4. Bundle deserialized for Engine A rejected by Engine B in from_precompiled_bundle.
    let other_engine = Engine::default();
    let bundle_a = unsafe { PrecompiledBundle::deserialize(&engine, &cwasm) }.unwrap();
    let err = NativeComponent::from_precompiled_bundle(&other_engine, bundle_a).unwrap_err();
    assert!(
        err.to_string().contains("different Engine"),
        "expected Engine identity mismatch error, got: {err}"
    );

    // 5. Swapped module order / SHA-256 identity mismatch caught safely by from_precompiled_bundle!
    let mod_a = Module::new(&engine, &mod_a_wasm).unwrap();
    let mod_b = Module::new(&engine, &mod_b_wasm).unwrap();
    let sha_a = wtime_aot_host::bundle::sha256_digest(&mod_a_wasm);
    let sha_b = wtime_aot_host::bundle::sha256_digest(&mod_b_wasm);

    let swapped_bytes =
        PrecompiledBundle::serialize(&engine, &comp_bytes, &[(sha_b, &mod_b), (sha_a, &mod_a)])
            .unwrap();
    let swapped_bundle =
        unsafe { PrecompiledBundle::deserialize(&engine, &swapped_bytes) }.unwrap();
    let err = NativeComponent::from_precompiled_bundle(&engine, swapped_bundle).unwrap_err();
    assert!(
        err.to_string().contains("SHA-256 mismatch"),
        "expected swapped module SHA-256 rejection, got: {err}"
    );

    // 6. Too few modules rejected.
    let short_bytes =
        PrecompiledBundle::serialize(&engine, &comp_bytes, &[(sha_a, &mod_a)]).unwrap();
    let short_bundle = unsafe { PrecompiledBundle::deserialize(&engine, &short_bytes) }.unwrap();
    let err = NativeComponent::from_precompiled_bundle(&engine, short_bundle).unwrap_err();
    assert!(
        err.to_string().contains("fewer core modules"),
        "expected missing module rejection, got: {err}"
    );

    // 7. Extra unused modules rejected.
    let extra_bytes = PrecompiledBundle::serialize(
        &engine,
        &comp_bytes,
        &[(sha_a, &mod_a), (sha_b, &mod_b), (sha_a, &mod_a)],
    )
    .unwrap();
    let extra_bundle = unsafe { PrecompiledBundle::deserialize(&engine, &extra_bytes) }.unwrap();
    let err = NativeComponent::from_precompiled_bundle(&engine, extra_bundle).unwrap_err();
    assert!(
        err.to_string().contains("extra unused core modules"),
        "expected extra module rejection, got: {err}"
    );

    // 8. Explicit ComponentLimits enforced by from_precompiled_bundle_with_limits.
    let valid_bundle = unsafe { PrecompiledBundle::deserialize(&engine, &cwasm) }.unwrap();
    let tiny_limits = ComponentLimits {
        max_component_bytes: 16,
        ..ComponentLimits::default()
    };
    assert!(
        NativeComponent::from_precompiled_bundle_with_limits(&engine, valid_bundle, tiny_limits)
            .is_err(),
        "stricter ComponentLimits must reject oversized component binary"
    );
}

// =============================================================================
// Real `rustc --target wasm32-wasip2` End-to-End `.cwasm` Test
// =============================================================================

fn probe_wasip2_toolchain() -> std::result::Result<(), String> {
    static PROBE: OnceLock<std::result::Result<(), String>> = OnceLock::new();
    PROBE
        .get_or_init(|| {
            let tmp = TempDir::new("probe-wasip2");
            let src = tmp.path().join("probe.rs");
            let out = tmp.path().join("probe.wasm");
            fs::write(&src, "fn main() {}\n")
                .map_err(|e| format!("failed to write probe source: {e}"))?;
            let output = Command::new("rustc")
                .arg("--edition=2024")
                .arg("--target")
                .arg("wasm32-wasip2")
                .arg("-O")
                .arg(&src)
                .arg("-o")
                .arg(&out)
                .output()
                .map_err(|e| format!("failed to invoke rustc: {e}"))?;
            if !output.status.success() {
                return Err(format!(
                    "rustc --target wasm32-wasip2 failed ({}): {}",
                    output.status,
                    String::from_utf8_lossy(&output.stderr).trim()
                ));
            }
            let bytes = fs::read(&out).map_err(|e| format!("read probe wasm: {e}"))?;
            if !bytes.starts_with(&COMPONENT_HEADER) {
                return Err("rustc --target wasm32-wasip2 did not emit a Component".to_owned());
            }
            Ok(())
        })
        .clone()
}

#[test]
fn real_wasip2_component_precompiled_cwasm_round_trip_and_execution() {
    if let Err(reason) = probe_wasip2_toolchain() {
        if std::env::var("WTIME_REQUIRE_WASIP2_TESTS")
            .map(|v| v == "1" || v.eq_ignore_ascii_case("true"))
            .unwrap_or(false)
        {
            panic!("WTIME_REQUIRE_WASIP2_TESTS=1 but wasm32-wasip2 unavailable: {reason}");
        }
        eprintln!("skipping real wasm32-wasip2 .cwasm test: {reason}");
        return;
    }

    let tmp = TempDir::new("real-wasip2");
    let src = tmp.path().join("hello_cwasm.rs");
    let wasm_path = tmp.path().join("hello_cwasm.wasm");

    fs::write(
        &src,
        r#"
fn main() {
    let who = std::env::var("CWASM_WHO").unwrap_or_else(|_| "unknown".to_string());
    let sum: u64 = (1..=100).sum();
    println!("hello-from-cwasm:{who}:{sum}");
}
"#,
    )
    .unwrap();

    let status = Command::new("rustc")
        .arg("--edition=2024")
        .arg("--target")
        .arg("wasm32-wasip2")
        .arg("-O")
        .arg(&src)
        .arg("-o")
        .arg(&wasm_path)
        .status()
        .expect("run rustc --target wasm32-wasip2");
    assert!(status.success(), "rustc failed compiling hello_cwasm.rs");
    let wasm_bytes = fs::read(&wasm_path).unwrap();
    assert_eq!(detect_binary_kind(&wasm_bytes), Some(BinaryKind::Component));

    // Precompile to `.cwasm` on a compiler-enabled Engine.
    let compile_engine = Engine::default();
    let compiled = NativeComponent::from_binary(&compile_engine, &wasm_bytes).unwrap();
    let cwasm_bytes = compiled.serialize().unwrap();
    assert_eq!(
        detect_precompiled_kind(&cwasm_bytes),
        Some(PrecompiledKind::Component)
    );
    let cwasm_path = tmp.write_new("hello_cwasm.cwasm", &cwasm_bytes);

    // Load `.cwasm` into a fresh Engine with the AOT compiler completely disabled!
    let mut run_cfg = Config::new();
    run_cfg.enable_compiler(false);
    let run_engine = Engine::new(&run_cfg).unwrap();

    // SAFETY: `cwasm_path` was just produced by `NativeComponent::serialize` in this test.
    let bundle = unsafe { PrecompiledBundle::deserialize_file(&run_engine, &cwasm_path) }.unwrap();
    assert!(!bundle.modules().is_empty());
    let precompiled = NativeComponent::from_precompiled_bundle(&run_engine, bundle).unwrap();

    let mut linker = NativeComponentLinker::<WasiHostCtx>::new(&run_engine);
    add_wasi_p2_to_linker(&mut linker, |ctx| ctx).unwrap();

    let mut builder = WasiHostCtxBuilder::new();
    builder.arg("hello_cwasm.cwasm").env("CWASM_WHO", "track3");
    let mut store = Store::new(&run_engine, builder.build());
    let inst = linker.instantiate(&mut store, &precompiled).unwrap();
    let exit_code = run_wasi_p2_command(&mut store, &inst, |ctx| ctx).unwrap();
    assert_eq!(exit_code, 0);

    let stdout = store.data().stdout_string();
    assert_eq!(stdout.trim(), "hello-from-cwasm:track3:5050");
}

// =============================================================================
// Cross-Binary Interop, Source-Wasm Identity, & Adversarial Raw-Wasm Detection
// =============================================================================

#[test]
fn cross_binary_wtime_run_compile_loads_in_separate_consumer_executable() {
    let (comp_bytes, _, _) = build_multi_module_component();
    let tmp = TempDir::new("cross-bin");
    let wasm_path = tmp.write_new("multi.wasm", &comp_bytes);
    let cwasm_path = tmp.path().join("multi.cwasm");

    // Producer executable: standalone `wtime-run compile` CLI binary (distinct executable &
    // distinct GNU build ID from this test binary!).
    let wtime_run = env!("CARGO_BIN_EXE_wtime-run");
    let out = Command::new(wtime_run)
        .arg("compile")
        .arg(&wasm_path)
        .arg("-o")
        .arg(&cwasm_path)
        .output()
        .expect("spawn wtime-run compile");
    assert!(
        out.status.success(),
        "wtime-run compile failed ({}):\nstdout: {}\nstderr: {}",
        out.status,
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );

    // Consumer executable: THIS test binary with compiler disabled!
    let mut run_cfg = Config::new();
    run_cfg.enable_compiler(false);
    let run_engine = Engine::new(&run_cfg).unwrap();

    // SAFETY: `cwasm_path` was just produced by our trusted `wtime-run compile` binary inside a
    // private temporary directory.
    let bundle = unsafe { PrecompiledBundle::deserialize_file(&run_engine, &cwasm_path) }.expect(
        "bundle produced by wtime-run compile must load cleanly in separate consumer binary",
    );
    let precompiled = NativeComponent::from_precompiled_bundle(&run_engine, bundle).unwrap();
    let linker = NativeComponentLinker::<()>::new(&run_engine);
    let mut store = Store::new(&run_engine, ());
    let inst = linker.instantiate(&mut store, &precompiled).unwrap();
    let res = inst
        .call(
            &mut store,
            "fma",
            &[
                ComponentVal::S32(5),
                ComponentVal::S32(8),
                ComponentVal::S32(2),
            ],
        )
        .unwrap();
    assert_eq!(res, Some(ComponentVal::S32(42)));
}

#[test]
fn mispaired_type_compatible_core_module_rejected_end_to_end() {
    // Component embeds `mod_a::mul(a, b) = a * b`. Build an identically-typed decoy module
    // `mod_decoy::mul(a, b) = a + b` and ensure pairing `sha256(mod_a)` with `mod_decoy` fails!
    let (comp_bytes, mod_a_wasm, mod_b_wasm) = build_multi_module_component();
    let mut decoy = CoreMod::new();
    let ty = decoy.ty(&[CORE_I32, CORE_I32], &[CORE_I32]);
    let f = decoy.func(ty, vec![0x20, 0, 0x20, 1, 0x6a, 0x0b]); // i32.add instead of i32.mul
    decoy.export_func("mul", f);
    let decoy_wasm = decoy.finish();

    let engine = Engine::default();
    let mod_decoy = Module::new(&engine, &decoy_wasm).unwrap();
    let mod_b = Module::new(&engine, &mod_b_wasm).unwrap();
    let sha_a = wtime_aot_host::bundle::sha256_digest(&mod_a_wasm);
    let sha_b = wtime_aot_host::bundle::sha256_digest(&mod_b_wasm);

    let err = PrecompiledBundle::serialize(
        &engine,
        &comp_bytes,
        &[(sha_a, &mod_decoy), (sha_b, &mod_b)],
    )
    .unwrap_err();
    assert!(
        err.to_string().contains("source Wasm SHA-256"),
        "mispaired type-compatible module must be rejected by PrecompiledBundle::serialize, got: {err}"
    );
}

#[test]
fn wtime_run_compile_accepts_raw_component_with_custom_section_mimicking_wtms0002() {
    let (mut comp_bytes, _, _) = build_multi_module_component();
    // Append a valid custom section (section id 0) whose trailing 20 bytes satisfy the exact
    // `WTMS0002` trailer length math!
    // Let `base_len = comp_bytes.len()`. Append section id (1 byte) + payload len (1 byte, <128)
    // + name (2 bytes: len=1, "t") + 20-byte WTMS0002 trailer => total_len = base_len + 24.
    // Choose `ver_len = 4`, `so_len = base_len` => so_len + ver_len + 20 == base_len + 24!
    let so_len = comp_bytes.len() as u64;
    let ver_len = 4u32;
    let mut custom = Vec::with_capacity(22);
    custom.push(1);
    custom.push(b't');
    custom.extend_from_slice(&ver_len.to_le_bytes());
    custom.extend_from_slice(&so_len.to_le_bytes());
    custom.extend_from_slice(b"WTMS0002");
    push_section(&mut comp_bytes, 0, &custom);
    assert_eq!(
        comp_bytes.len(),
        (so_len as usize) + (ver_len as usize) + 20
    );
    assert!(comp_bytes.ends_with(b"WTMS0002"));

    assert_eq!(detect_precompiled_kind(&comp_bytes), None);
    assert_eq!(detect_binary_kind(&comp_bytes), Some(BinaryKind::Component));

    let tmp = TempDir::new("custom-wtms");
    let wasm_path = tmp.write_new("mimic.wasm", &comp_bytes);
    let cwasm_path = tmp.path().join("mimic.cwasm");

    let wtime_run = env!("CARGO_BIN_EXE_wtime-run");
    let out = Command::new(wtime_run)
        .arg("compile")
        .arg(&wasm_path)
        .arg("-o")
        .arg(&cwasm_path)
        .output()
        .expect("spawn wtime-run compile on raw component mimicking WTMS0002");
    assert!(
        out.status.success(),
        "wtime-run compile must not misclassify raw component ending in WTMS0002 custom section:\nstderr: {}",
        String::from_utf8_lossy(&out.stderr)
    );

    let mut run_cfg = Config::new();
    run_cfg.enable_compiler(false);
    let run_engine = Engine::new(&run_cfg).unwrap();
    let bundle = unsafe { PrecompiledBundle::deserialize_file(&run_engine, &cwasm_path) }.unwrap();
    let pre = NativeComponent::from_precompiled_bundle(&run_engine, bundle).unwrap();
    let linker = NativeComponentLinker::<()>::new(&run_engine);
    let mut store = Store::new(&run_engine, ());
    let inst = linker.instantiate(&mut store, &pre).unwrap();
    assert_eq!(
        inst.call(
            &mut store,
            "fma",
            &[
                ComponentVal::S32(3),
                ComponentVal::S32(9),
                ComponentVal::S32(15),
            ],
        )
        .unwrap(),
        Some(ComponentVal::S32(42))
    );
}
