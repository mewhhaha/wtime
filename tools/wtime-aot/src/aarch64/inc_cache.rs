//! Content-addressed per-function incremental compilation cache for `--backend aarch64`.
//!
//! Mirrors `x64::inc_cache` under `<cache>/a64-inc/`, storing pre-link AArch64 machine code
//! (`code`, `relocs`, unpatched `local_rodata`, resolved jump-table label offsets, and precise
//! GC `safepoints`) plus interprocedural summaries (`pre_inline_callees`, `inlined_callees`,
//! `own_effects`, `has_return_call_indirect`, `tail_callees`, `callee_effects_hash`) inside a
//! Merkle-SHA-256 verified binary base file (`<abi_hash>.bin`), compact incremental sidecars
//! (`<abi_hash>.delta`), and companion validation indices (`v.<shell_hash>.vidx`).
//!
//! Guarantees:
//! - Strictly `#![forbid(unsafe_code)]`, fallible allocations, bounded 128 MiB reads.
//! - Any missing, truncated, corrupted, or ABI-mismatched cache file silently falls back
//!   to cold compilation.
//! - Produces 100% byte-identical ELF64 `.so` (`Cdylib` / `StoreCdylib` including WasmGC)
//!   and static executable output on 1-function edits compared to a cold compile.

use std::fs;
use std::io::Write as _;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};

use crate::sha256::{Sha256, to_hex};
use crate::x64::asm::SafepointRecord;
use crate::x64::inc_cache::{
    CachedBytes, ValBodyEntry, ValIndexData, compute_abi_hash, parallel_payload_digest,
    read_private_cache_file, sweep_stale_tmp_files_with_cutoff, try_copy_slice,
    try_vec_with_capacity,
};
use crate::x64::ir::Ty;
use crate::x64::lower::TargetIsa;
use crate::x64::module::{
    GcCompositeInfo, GcStorageKind, MAX_FN_CODE_BYTES, MAX_FN_LOCAL_RODATA_BYTES, MAX_FRAME_BYTES,
    MAX_TOTAL_CODE_BYTES, MAX_TOTAL_RODATA_BYTES, X64Module,
};
use crate::x64::opt::FnOwnEffects;
use crate::x64::{CtxLayout, RodataConsts};

use super::HELPER_STORE_COLLECT_COMMON;
use super::asm::{A64Asm, A64Reloc, A64RelocKind, A64RelocTarget};

const MAGIC: &[u8; 8] = b"WTA64INC";
const FORMAT_VERSION: u32 = 35;
const DELTA_MAGIC: &[u8; 8] = b"WTA64DLT";
const DELTA_VERSION: u32 = 1;
const DELTA_HEADER_BYTES: usize = 89;
const MAX_DELTA_ENTRIES: usize = 64;
const MAX_DELTA_PAYLOAD_BYTES: usize = 256 << 10;
const MAX_DELTA_READ_BYTES: usize = 1 << 20;
const PARALLEL_INC_MIN_FUNCS: usize = 256;
const MAX_CACHE_FILE_BYTES: usize = 128 << 20;

const VIDX_MAGIC: &[u8; 8] = b"WTA64VID";
const VIDX_VERSION: u32 = 2;
const MAX_VIDX_FILE_BYTES: usize = 32 << 20;

/// Fixed wire size per `CachedA64Fn` excluding `global_words * 8` and variable vectors.
const FIXED_FN_WIRE_BASE: usize = 114;

static NEXT_A64_INC_SEQ: AtomicU64 = AtomicU64::new(0);

#[derive(Clone)]
pub struct CachedA64Fn {
    pub raw_body_hash: [u8; 32],
    pub was_inlinable: bool,
    pub has_return_call_indirect: bool,
    pub pre_inline_callees: Vec<(u32, u32)>,
    pub inlined_callees: Vec<u32>,
    pub inline_added_insts: u32,
    pub own_effects: FnOwnEffects,
    pub tail_callees: Vec<u32>,
    pub callee_effects_hash: [u8; 32],
    pub code: CachedBytes,
    pub relocs: Vec<A64Reloc>,
    pub local_rodata: CachedBytes,
    pub jump_tables: Vec<(u32, Vec<u32>)>,
    pub safepoints: Vec<SafepointRecord>,
    pub debug_info: Option<crate::x64::dwarf::FnDebugInfo>,
}

impl CachedA64Fn {
    pub fn into_asm(self, backing: Option<&[u8]>) -> A64Asm {
        let mut asm = A64Asm::from_cached_parts(
            self.code.into_vec(backing),
            self.relocs,
            self.local_rodata.into_vec(backing),
            self.jump_tables,
        );
        asm.safepoints = self.safepoints;
        asm.debug_info = self.debug_info;
        asm
    }
}

#[derive(Clone)]
pub struct A64IncCacheData {
    pub abi_hash: [u8; 32],
    pub global_words: usize,
    pub hit_inline_cap: bool,
    pub funcs: Vec<CachedA64Fn>,
    pub backing: Option<std::sync::Arc<Vec<u8>>>,
    /// Trailing 32-byte Merkle checksum of the on-disk base `<abi_hash>.bin` this cache descends from.
    pub base_checksum: Option<[u8; 32]>,
    /// Sorted, deduplicated indices modified relative to the on-disk base `<abi_hash>.bin`.
    pub delta_dirty: Vec<usize>,
}

#[inline]
fn hash_u32(h: &mut Sha256, v: u32) {
    h.update(&v.to_le_bytes());
}

#[inline]
fn hash_i32(h: &mut Sha256, v: i32) {
    h.update(&v.to_le_bytes());
}

#[inline]
fn hash_u64(h: &mut Sha256, v: u64) {
    h.update(&v.to_le_bytes());
}

fn ty_tag(ty: Ty) -> u8 {
    match ty {
        Ty::I32 => 1,
        Ty::I64 => 2,
        Ty::F32 => 3,
        Ty::F64 => 4,
        Ty::V128 => 5,
    }
}

fn gc_storage_tag(s: GcStorageKind) -> u8 {
    s as u8
}

fn hash_cross_module_inlines(h: &mut Sha256, specs: &[crate::x64::CrossModuleInline]) {
    hash_u32(h, specs.len() as u32);
    if specs.is_empty() {
        return;
    }
    let mut order: Vec<usize> = (0..specs.len()).collect();
    order.sort_unstable_by_key(|&i| (specs[i].import_idx, specs[i].export_func_idx));
    for i in order {
        let cm = &specs[i];
        hash_u32(h, cm.import_idx);
        hash_u32(h, cm.export_func_idx);
        hash_u64(h, cm.wasm_body_module_bytes.len() as u64);
        h.update(&crate::sha256::digest(&cm.wasm_body_module_bytes));
    }
}

/// Computes the AArch64-specific `.vidx` shell salt binding all options that affect validation,
/// admission, optimization mode, or cache namespace isolation.
pub fn compute_a64_shell_salt(opts: &super::A64CompileOptions) -> [u8; 32] {
    let mut h = Sha256::new();
    h.update(b"WTA64-SHELL-V1\0");
    hash_u32(&mut h, FORMAT_VERSION);
    h.update(&opts.gen_fingerprint);
    h.update(&[
        u8::from(opts.optimize_for_size),
        u8::from(opts.store_context_restore == crate::x64::StoreContextRestore::Shared),
        u8::from(opts.guard_pages),
        u8::from(opts.spectre_mitigations),
        u8::from(opts.verify),
        u8::from(opts.debug_info),
        u8::from(opts.consume_fuel && opts.target == crate::x64::module::X64Target::StoreCdylib),
    ]);
    hash_u64(&mut h, opts.gc_initial_heap_bytes);
    hash_u64(&mut h, opts.gc_max_heap_bytes);
    if let Some(pgo) = opts.effective_pgo_profile() {
        h.update(&[1u8]);
        h.update(&pgo.digest);
    } else {
        h.update(&[0u8]);
    }
    hash_cross_module_inlines(&mut h, &opts.cross_module_inlines);
    h.finish()
}

/// Computes the exact module-wide AArch64 ABI & layout fingerprint binding every cached function.
pub fn compute_a64_abi_hash(
    opts: &super::A64CompileOptions,
    n_defs: usize,
    module: &X64Module,
    layout: &CtxLayout,
) -> [u8; 32] {
    let mut salt_h = Sha256::new();
    salt_h.update(MAGIC);
    hash_u32(&mut salt_h, FORMAT_VERSION);
    salt_h.update(&opts.gen_fingerprint);
    salt_h.update(&[
        u8::from(opts.optimize_for_size),
        u8::from(opts.store_context_restore == crate::x64::StoreContextRestore::Shared),
        u8::from(layout.use_guard_pages),
        u8::from(opts.verify),
        u8::from(opts.debug_info),
        u8::from(layout.consume_fuel),
    ]);
    hash_u64(&mut salt_h, opts.gc_initial_heap_bytes);
    hash_u64(&mut salt_h, opts.gc_max_heap_bytes);
    if let Some(pgo) = opts.effective_pgo_profile() {
        salt_h.update(&[1u8]);
        salt_h.update(&pgo.digest);
    } else {
        salt_h.update(&[0u8]);
    }
    hash_cross_module_inlines(&mut salt_h, &opts.cross_module_inlines);
    hash_u32(&mut salt_h, layout.passive_data_table_off);
    hash_u32(&mut salt_h, module.data_seg_count as u32);
    hash_u32(&mut salt_h, module.elem_segs.len() as u32);
    hash_u32(&mut salt_h, layout.table_lens.len() as u32);
    for &tlen in &layout.table_lens {
        hash_u32(&mut salt_h, tlen);
    }
    hash_u32(&mut salt_h, layout.tag_layouts.len() as u32);
    for (fields, rec_size) in &layout.tag_layouts {
        hash_u32(&mut salt_h, *rec_size);
        hash_u32(&mut salt_h, fields.len() as u32);
        for &(ty, off) in fields {
            salt_h.update(&[ty_tag(ty)]);
            hash_i32(&mut salt_h, off);
        }
    }
    match &layout.gc {
        None => salt_h.update(&[0]),
        Some(gc) => {
            salt_h.update(&[1]);
            hash_i32(&mut salt_h, gc.gc_state_off);
            hash_u64(&mut salt_h, gc.init_heap_bytes);
            hash_u64(&mut salt_h, gc.max_heap_bytes);
            hash_u64(&mut salt_h, gc.gc_elem_buf_bytes);
            hash_u32(&mut salt_h, gc.type_desc_ro_off);
            hash_u32(&mut salt_h, gc.func_canon_ro_off);
            hash_u32(&mut salt_h, gc.gc_elem_desc_ro_off);
            hash_u32(&mut salt_h, gc.gc_root_globals_ro_off);
            hash_u32(&mut salt_h, gc.gc_root_globals_count);
            hash_u32(&mut salt_h, gc.gc_root_inline_tables_ro_off);
            hash_u32(&mut salt_h, gc.gc_root_inline_tables_count);
            hash_u32(&mut salt_h, gc.gc_root_dyn_tables_ro_off);
            hash_u32(&mut salt_h, gc.gc_root_dyn_tables_count);
            hash_u32(&mut salt_h, gc.gc_root_exn_tags_ro_off);
            salt_h.update(&[u8::from(gc.has_traced_exn_tags)]);
            hash_u32(&mut salt_h, gc.passive_gc_elem_offs.len() as u32);
            for &off in &gc.passive_gc_elem_offs {
                hash_i32(&mut salt_h, off);
            }
        }
    }
    hash_u32(&mut salt_h, module.gc_canon_types.len() as u32);
    for gt in &module.gc_canon_types {
        hash_u32(&mut salt_h, gt.canon_id);
        salt_h.update(&[u8::from(gt.is_final)]);
        match gt.supertype {
            None => salt_h.update(&[0]),
            Some(s) => {
                salt_h.update(&[1]);
                hash_u32(&mut salt_h, s);
            }
        }
        hash_u32(&mut salt_h, gt.depth);
        for &d in &gt.display {
            hash_u32(&mut salt_h, d);
        }
        hash_u32(&mut salt_h, gt.supertypes_all.len() as u32);
        for &s in &gt.supertypes_all {
            hash_u32(&mut salt_h, s);
        }
        match &gt.composite {
            GcCompositeInfo::Func => salt_h.update(&[0]),
            GcCompositeInfo::Cont(func_cid) => {
                salt_h.update(&[3]);
                hash_u32(&mut salt_h, *func_cid);
            }
            GcCompositeInfo::Struct {
                fields,
                has_descriptor,
                total_bytes,
                gc_ref_offs,
                ext_ref_offs,
            } => {
                salt_h.update(&[1, u8::from(*has_descriptor)]);
                hash_u32(&mut salt_h, *total_bytes);
                hash_u32(&mut salt_h, fields.len() as u32);
                for f in fields {
                    hash_u32(&mut salt_h, f.offset);
                    salt_h.update(&[
                        gc_storage_tag(f.storage),
                        u8::from(f.mutable),
                        u8::from(f.non_null),
                        f.ref_shape as u8,
                    ]);
                }
                hash_u32(&mut salt_h, gc_ref_offs.len() as u32);
                for &o in gc_ref_offs {
                    hash_u32(&mut salt_h, o);
                }
                hash_u32(&mut salt_h, ext_ref_offs.len() as u32);
                for &o in ext_ref_offs {
                    hash_u32(&mut salt_h, o);
                }
            }
            GcCompositeInfo::Array {
                elem,
                mutable,
                elem_non_null,
                elem_ref_shape,
            } => {
                salt_h.update(&[
                    2,
                    gc_storage_tag(*elem),
                    u8::from(*mutable),
                    u8::from(*elem_non_null),
                    *elem_ref_shape as u8,
                ]);
            }
        }
    }
    salt_h.update(&[u8::from(module.compressed_gc_refs)]);
    let salt = salt_h.finish();
    compute_abi_hash(
        &salt,
        TargetIsa::default(),
        opts.optimize,
        opts.verify,
        opts.spectre_mitigations,
        n_defs,
        module,
        layout,
        &RodataConsts::default(),
    )
}

fn cache_file_path(cache_dir: &Path, abi_hash: &[u8; 32]) -> PathBuf {
    cache_dir.join(format!("{}.bin", to_hex(abi_hash)))
}

fn delta_file_path(cache_dir: &Path, abi_hash: &[u8; 32]) -> PathBuf {
    cache_dir.join(format!("{}.delta", to_hex(abi_hash)))
}

fn vidx_file_path(cache_dir: &Path, shell_hash: &[u8; 32]) -> PathBuf {
    cache_dir.join(format!("v.{}.vidx", to_hex(shell_hash)))
}

#[cfg(unix)]
fn unix_nofollow_flag() -> i32 {
    #[cfg(all(
        target_os = "linux",
        any(target_arch = "x86_64", target_arch = "x86", target_arch = "riscv64")
    ))]
    {
        0o400_000
    }
    #[cfg(all(target_os = "linux", any(target_arch = "aarch64", target_arch = "arm")))]
    {
        0o100_000
    }
    #[cfg(target_os = "macos")]
    {
        0x0100
    }
    #[cfg(not(any(
        all(
            target_os = "linux",
            any(
                target_arch = "x86_64",
                target_arch = "x86",
                target_arch = "riscv64",
                target_arch = "aarch64",
                target_arch = "arm"
            )
        ),
        target_os = "macos"
    )))]
    {
        0
    }
}

fn validate_existing_private_dir(dir: &Path) -> Option<PathBuf> {
    let meta = fs::symlink_metadata(dir).ok()?;
    if meta.file_type().is_symlink() || !meta.file_type().is_dir() {
        return None;
    }
    crate::build::ensure_private_dir(dir).ok()
}

fn write_file_atomic(
    dir: &Path,
    final_path: &Path,
    payload: &[u8],
    trailer: Option<&[u8]>,
) -> bool {
    for _ in 0..16 {
        let seq = NEXT_A64_INC_SEQ.fetch_add(1, Ordering::Relaxed);
        let tmp_path = dir.join(format!("tmp.{}.{seq}", std::process::id()));
        let mut opts = fs::OpenOptions::new();
        opts.write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt as _;
            opts.mode(0o600);
            let nf = unix_nofollow_flag();
            if nf != 0 {
                opts.custom_flags(nf);
            }
        }
        match opts.open(&tmp_path) {
            Ok(mut file) => {
                let wr = file.write_all(payload).and_then(|()| {
                    if let Some(tr) = trailer {
                        file.write_all(tr)
                    } else {
                        Ok(())
                    }
                });
                drop(file);
                if wr.is_ok() && fs::rename(&tmp_path, final_path).is_ok() {
                    return true;
                }
                let _ = fs::remove_file(&tmp_path);
                return false;
            }
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(_) => return false,
        }
    }
    false
}

struct SliceWriter<'a> {
    buf: &'a mut [u8],
    pos: usize,
}

impl<'a> SliceWriter<'a> {
    #[inline]
    fn bytes(&mut self, b: &[u8]) {
        let end = self.pos + b.len();
        self.buf[self.pos..end].copy_from_slice(b);
        self.pos = end;
    }

    #[inline]
    fn u8(&mut self, v: u8) {
        self.buf[self.pos] = v;
        self.pos += 1;
    }

    #[inline]
    fn u32(&mut self, v: u32) {
        self.bytes(&v.to_le_bytes());
    }

    #[inline]
    fn i32(&mut self, v: i32) {
        self.bytes(&v.to_le_bytes());
    }

    #[inline]
    fn u64(&mut self, v: u64) {
        self.bytes(&v.to_le_bytes());
    }
}

struct BinReader<'a> {
    buf: &'a [u8],
    pos: usize,
}

impl<'a> BinReader<'a> {
    fn new(buf: &'a [u8]) -> Self {
        Self { buf, pos: 0 }
    }

    #[inline]
    fn check_remaining(&self, count: usize, item_bytes: usize) -> Option<()> {
        let need = count.checked_mul(item_bytes)?;
        if need > self.buf.len().saturating_sub(self.pos) {
            return None;
        }
        Some(())
    }

    #[inline]
    fn take(&mut self, n: usize) -> Option<&'a [u8]> {
        let end = self.pos.checked_add(n)?;
        if end > self.buf.len() {
            return None;
        }
        let s = &self.buf[self.pos..end];
        self.pos = end;
        Some(s)
    }

    #[inline]
    fn u8(&mut self) -> Option<u8> {
        Some(self.take(1)?[0])
    }

    #[inline]
    fn u32(&mut self) -> Option<u32> {
        Some(u32::from_le_bytes(self.take(4)?.try_into().ok()?))
    }

    #[inline]
    fn i32(&mut self) -> Option<i32> {
        Some(i32::from_le_bytes(self.take(4)?.try_into().ok()?))
    }

    #[inline]
    fn u64(&mut self) -> Option<u64> {
        Some(u64::from_le_bytes(self.take(8)?.try_into().ok()?))
    }

    #[inline]
    fn hash32(&mut self) -> Option<[u8; 32]> {
        self.take(32)?.try_into().ok()
    }
}

fn fn_wire_len(f: &CachedA64Fn, fixed_fn: usize) -> Option<usize> {
    let mut len = fixed_fn
        .checked_add(f.pre_inline_callees.len().checked_mul(8)?)?
        .checked_add(f.inlined_callees.len().checked_mul(4)?)?
        .checked_add(f.own_effects.direct_callees.len().checked_mul(4)?)?
        .checked_add(f.tail_callees.len().checked_mul(4)?)?
        .checked_add(f.code.len())?
        .checked_add(f.local_rodata.len())?
        .checked_add(f.relocs.len().checked_mul(10)?)?;
    for (_, targets) in &f.jump_tables {
        len = len
            .checked_add(8)?
            .checked_add(targets.len().checked_mul(4)?)?;
    }
    for sp in &f.safepoints {
        len = len
            .checked_add(18)?
            .checked_add(sp.gc_slots.len().checked_mul(4)?)?
            .checked_add(sp.ext_slots.len().checked_mul(4)?)?;
    }
    if let Some(ref di) = f.debug_info {
        len = len
            .checked_add(8)?
            .checked_add(di.unwind_actions.len().checked_mul(10)?)?;
    }
    Some(len)
}

fn write_cached_a64_fn(
    w: &mut SliceWriter<'_>,
    f: &CachedA64Fn,
    global_words: usize,
    backing: Option<&[u8]>,
) {
    w.bytes(&f.raw_body_hash);
    let flags = u8::from(f.was_inlinable)
        | (u8::from(f.own_effects.writes_mem) << 1)
        | (u8::from(f.own_effects.grows_mem) << 2)
        | (u8::from(f.own_effects.writes_all_globals) << 3)
        | (u8::from(f.own_effects.writes_all_tables) << 4)
        | (u8::from(f.has_return_call_indirect) << 5)
        | (u8::from(f.own_effects.writes_gc) << 6)
        | (u8::from(f.own_effects.allocs_gc) << 7);
    w.u8(flags);

    w.u32(f.pre_inline_callees.len() as u32);
    for &(c, cnt) in &f.pre_inline_callees {
        w.u32(c);
        w.u32(cnt);
    }
    w.u32(f.inlined_callees.len() as u32);
    for &c in &f.inlined_callees {
        w.u32(c);
    }
    w.u32(f.inline_added_insts);

    for wi in 0..global_words {
        w.u64(f.own_effects.written_globals.get(wi).copied().unwrap_or(0));
    }
    w.u64(f.own_effects.written_tables);
    w.u32(f.own_effects.direct_callees.len() as u32);
    for &c in &f.own_effects.direct_callees {
        w.u32(c);
    }
    w.u32(f.tail_callees.len() as u32);
    for &c in &f.tail_callees {
        w.u32(c);
    }
    w.bytes(&f.callee_effects_hash);

    let code_slice = f.code.as_slice(backing);
    w.u32(code_slice.len() as u32);
    w.bytes(code_slice);

    let lro_slice = f.local_rodata.as_slice(backing);
    w.u32(lro_slice.len() as u32);
    w.bytes(lro_slice);

    w.u32(f.relocs.len() as u32);
    for rel in &f.relocs {
        w.u32(rel.patch_off as u32);
        w.u8(match rel.kind {
            A64RelocKind::Branch26 => 0,
            A64RelocKind::AdrpAdd => 1,
        });
        let (ttag, tval) = match rel.target {
            A64RelocTarget::Func(v) => (0u8, v),
            A64RelocTarget::Helper(v) => (1u8, v),
            A64RelocTarget::Rodata(v) => (2u8, v),
            A64RelocTarget::LocalRodata(v) => (3u8, v),
            A64RelocTarget::GuestCodeStart => (4u8, 0),
            A64RelocTarget::GuestCodeEnd => (5u8, 0),
            A64RelocTarget::GuardState => (6u8, 0),
            A64RelocTarget::GcSafepointHeader => (7u8, 0),
        };
        w.u8(ttag);
        w.u32(tval);
    }

    w.u32(f.jump_tables.len() as u32);
    for (roff, targets) in &f.jump_tables {
        w.u32(*roff);
        w.u32(targets.len() as u32);
        for &toff in targets {
            w.u32(toff);
        }
    }

    w.u32(f.safepoints.len() as u32);
    for sp in &f.safepoints {
        w.u32(sp.code_off);
        w.u32(sp.frame_caller_ret_off);
        w.u8(sp.live_callee_mask);
        w.u8(sp.pushed_callee_mask);
        w.u32(sp.gc_slots.len() as u32);
        for &slot in &sp.gc_slots {
            w.i32(slot);
        }
        w.u32(sp.ext_slots.len() as u32);
        for &slot in &sp.ext_slots {
            w.i32(slot);
        }
    }
    if let Some(ref di) = f.debug_info {
        w.u8(1);
        w.u32(di.prologue_end_off);
        w.u32(di.unwind_actions.len() as u32);
        for &act in &di.unwind_actions {
            let (tag, reg, code_off, val) = match act {
                crate::x64::dwarf::UnwindAction::DefCfaOffset {
                    code_off,
                    cfa_offset,
                } => (0u8, 0u8, code_off, cfa_offset),
                crate::x64::dwarf::UnwindAction::DefCfa {
                    code_off,
                    dwarf_reg,
                    cfa_offset,
                } => (1u8, dwarf_reg, code_off, cfa_offset),
                crate::x64::dwarf::UnwindAction::SaveReg {
                    code_off,
                    dwarf_reg,
                    neg_offset,
                } => (2u8, dwarf_reg, code_off, neg_offset),
            };
            w.u8(tag);
            w.u8(reg);
            w.u32(code_off);
            w.u32(val);
        }
    } else {
        w.u8(0);
    }
}

#[allow(clippy::too_many_arguments)]
fn decode_cached_a64_fn(
    slice: &[u8],
    entry_abs_base: Option<usize>,
    expected_bh: Option<&[u8; 32]>,
    expected_n_defs: usize,
    expected_n_total: usize,
    global_words: usize,
    expected_rodata_len: usize,
) -> Option<(CachedA64Fn, usize, usize)> {
    let mut r = BinReader::new(slice);
    let raw_body_hash = r.hash32()?;
    let is_changed = expected_bh.is_some_and(|ebh| &raw_body_hash != ebh);
    let flags = r.u8()?;
    let was_inlinable = (flags & 1) != 0;
    let writes_mem = (flags & 2) != 0;
    let grows_mem = (flags & 4) != 0;
    let writes_all_globals = (flags & 8) != 0;
    let writes_all_tables = (flags & 16) != 0;
    let has_return_call_indirect = (flags & 32) != 0;
    let writes_gc = (flags & 64) != 0;
    let allocs_gc = (flags & 128) != 0;

    let n_pre = r.u32()? as usize;
    if n_pre > expected_n_defs {
        return None;
    }
    r.check_remaining(n_pre, 8)?;
    let mut pre_inline_callees = try_vec_with_capacity(n_pre)?;
    for _ in 0..n_pre {
        let c = r.u32()?;
        let cnt = r.u32()?;
        if (c as usize) >= expected_n_defs || cnt == 0 {
            return None;
        }
        pre_inline_callees.push((c, cnt));
    }

    let n_inl = r.u32()? as usize;
    if n_inl > expected_n_defs {
        return None;
    }
    r.check_remaining(n_inl, 4)?;
    let mut inlined_callees = try_vec_with_capacity(n_inl)?;
    for _ in 0..n_inl {
        let c = r.u32()?;
        if (c as usize) >= expected_n_defs {
            return None;
        }
        inlined_callees.push(c);
    }
    let inline_added_insts = r.u32()?;

    r.check_remaining(global_words, 8)?;
    let mut written_globals = try_vec_with_capacity(global_words)?;
    for _ in 0..global_words {
        written_globals.push(r.u64()?);
    }
    let written_tables = r.u64()?;

    let n_dc = r.u32()? as usize;
    if n_dc > expected_n_total {
        return None;
    }
    r.check_remaining(n_dc, 4)?;
    let mut direct_callees = try_vec_with_capacity(n_dc)?;
    for _ in 0..n_dc {
        let c = r.u32()?;
        if (c as usize) >= expected_n_total {
            return None;
        }
        direct_callees.push(c);
    }

    let n_tail = r.u32()? as usize;
    if n_tail > expected_n_total {
        return None;
    }
    r.check_remaining(n_tail, 4)?;
    let mut tail_callees = try_vec_with_capacity(n_tail)?;
    for _ in 0..n_tail {
        let c = r.u32()?;
        if (c as usize) >= expected_n_total {
            return None;
        }
        tail_callees.push(c);
    }

    let own_effects = FnOwnEffects {
        writes_mem,
        grows_mem,
        writes_all_globals,
        written_globals,
        writes_all_tables,
        written_tables,
        writes_gc,
        allocs_gc,
        direct_callees,
    };
    let callee_effects_hash = r.hash32()?;

    let code_len = r.u32()? as usize;
    if code_len > MAX_FN_CODE_BYTES || (code_len & 3) != 0 {
        return None;
    }
    let code_rel_pos = r.pos;
    let code_slice = r.take(code_len)?;
    let code = if is_changed || code_len == 0 {
        CachedBytes::Owned(Vec::new())
    } else if let Some(abs_base) = entry_abs_base {
        CachedBytes::Slice {
            start: u32::try_from(abs_base.checked_add(code_rel_pos)?).ok()?,
            len: u32::try_from(code_len).ok()?,
        }
    } else {
        CachedBytes::Owned(try_copy_slice(code_slice)?)
    };

    let lro_len = r.u32()? as usize;
    if lro_len > MAX_FN_LOCAL_RODATA_BYTES {
        return None;
    }
    let lro_rel_pos = r.pos;
    let lro_slice = r.take(lro_len)?;
    let local_rodata = if is_changed || lro_len == 0 {
        CachedBytes::Owned(Vec::new())
    } else if let Some(abs_base) = entry_abs_base {
        CachedBytes::Slice {
            start: u32::try_from(abs_base.checked_add(lro_rel_pos)?).ok()?,
            len: u32::try_from(lro_len).ok()?,
        }
    } else {
        CachedBytes::Owned(try_copy_slice(lro_slice)?)
    };

    let n_relocs = r.u32()? as usize;
    if n_relocs > code_len / 4 + 1 {
        return None;
    }
    r.check_remaining(n_relocs, 10)?;
    let mut relocs = if is_changed {
        Vec::new()
    } else {
        try_vec_with_capacity(n_relocs)?
    };
    for _ in 0..n_relocs {
        let patch_off = r.u32()? as usize;
        let kind = match r.u8()? {
            0 => A64RelocKind::Branch26,
            1 => A64RelocKind::AdrpAdd,
            _ => return None,
        };
        let min_bytes = if kind == A64RelocKind::AdrpAdd { 8 } else { 4 };
        if (patch_off & 3) != 0 || patch_off.checked_add(min_bytes)? > code_len {
            return None;
        }
        let ttag = r.u8()?;
        let tval = r.u32()?;
        let target = match ttag {
            0 => {
                if (tval as usize) >= expected_n_total {
                    return None;
                }
                A64RelocTarget::Func(tval)
            }
            1 => {
                if tval > HELPER_STORE_COLLECT_COMMON {
                    return None;
                }
                A64RelocTarget::Helper(tval)
            }
            2 => {
                if expected_rodata_len != usize::MAX
                    && (expected_rodata_len == 0 || (tval as usize) >= expected_rodata_len)
                {
                    return None;
                }
                A64RelocTarget::Rodata(tval)
            }
            3 => {
                if (tval as usize) > lro_len {
                    return None;
                }
                A64RelocTarget::LocalRodata(tval)
            }
            4 if tval == 0 => A64RelocTarget::GuestCodeStart,
            5 if tval == 0 => A64RelocTarget::GuestCodeEnd,
            6 if tval == 0 => A64RelocTarget::GuardState,
            7 if tval == 0 => A64RelocTarget::GcSafepointHeader,
            _ => return None,
        };
        if !is_changed {
            relocs.push(A64Reloc {
                patch_off,
                kind,
                target,
            });
        }
    }

    let n_jt = r.u32()? as usize;
    if n_jt > lro_len / 4 + 1 {
        return None;
    }
    r.check_remaining(n_jt, 8)?;
    let mut jump_tables = if is_changed {
        Vec::new()
    } else {
        try_vec_with_capacity(n_jt)?
    };
    for _ in 0..n_jt {
        let rodata_off = r.u32()?;
        let n_t = r.u32()? as usize;
        let jt_end = (rodata_off as usize).checked_add(n_t.checked_mul(4)?)?;
        if jt_end > lro_len {
            return None;
        }
        r.check_remaining(n_t, 4)?;
        let mut targets = if is_changed {
            Vec::new()
        } else {
            try_vec_with_capacity(n_t)?
        };
        for _ in 0..n_t {
            let toff = r.u32()?;
            if (toff as usize) > code_len || (toff & 3) != 0 {
                return None;
            }
            if !is_changed {
                targets.push(toff);
            }
        }
        if !is_changed {
            jump_tables.push((rodata_off, targets));
        }
    }

    let n_sp = r.u32()? as usize;
    if n_sp > code_len / 4 + 1 {
        return None;
    }
    r.check_remaining(n_sp, 18)?;
    let mut safepoints = if is_changed {
        Vec::new()
    } else {
        try_vec_with_capacity(n_sp)?
    };
    let max_frame = MAX_FRAME_BYTES as usize;
    let max_slots = max_frame / 8;
    for _ in 0..n_sp {
        let code_off = r.u32()?;
        if (code_off as usize) > code_len || (code_off & 3) != 0 {
            return None;
        }
        let frame_caller_ret_off = r.u32()?;
        if (frame_caller_ret_off as usize) > max_frame || (frame_caller_ret_off & 7) != 0 {
            return None;
        }
        let live_callee_mask = r.u8()?;
        let pushed_callee_mask = r.u8()?;
        if live_callee_mask > 0x1f
            || pushed_callee_mask > 0x1f
            || (live_callee_mask & !pushed_callee_mask) != 0
        {
            return None;
        }
        let n_gc = r.u32()? as usize;
        if n_gc > max_slots {
            return None;
        }
        r.check_remaining(n_gc, 4)?;
        let mut gc_slots = if is_changed {
            Vec::new()
        } else {
            try_vec_with_capacity(n_gc)?
        };
        for _ in 0..n_gc {
            let slot = r.i32()?;
            if slot < 0 || (slot as usize) >= max_frame || (slot & 7) != 0 {
                return None;
            }
            if !is_changed {
                gc_slots.push(slot);
            }
        }
        let n_ext = r.u32()? as usize;
        if n_ext > max_slots {
            return None;
        }
        r.check_remaining(n_ext, 4)?;
        let mut ext_slots = if is_changed {
            Vec::new()
        } else {
            try_vec_with_capacity(n_ext)?
        };
        for _ in 0..n_ext {
            let slot = r.i32()?;
            if slot < 0 || (slot as usize) >= max_frame || (slot & 7) != 0 {
                return None;
            }
            if !is_changed {
                ext_slots.push(slot);
            }
        }
        if !is_changed {
            safepoints.push(SafepointRecord {
                code_off,
                frame_caller_ret_off,
                gc_slots,
                ext_slots,
                live_callee_mask,
                pushed_callee_mask,
            });
        }
    }

    let has_debug = r.u8()?;
    let debug_info = match has_debug {
        0 => None,
        1 => {
            let prologue_end_off = r.u32()?;
            if (prologue_end_off as usize) > code_len || (prologue_end_off & 3) != 0 {
                return None;
            }
            let n_act = r.u32()? as usize;
            if n_act > 512 {
                return None;
            }
            r.check_remaining(n_act, 10)?;
            let mut actions = if is_changed {
                Vec::new()
            } else {
                try_vec_with_capacity(n_act)?
            };
            let max_cfa = (MAX_FRAME_BYTES as u32).saturating_add(512);
            for _ in 0..n_act {
                let tag = r.u8()?;
                let dwarf_reg = r.u8()?;
                let code_off = r.u32()?;
                let val = r.u32()?;
                if (code_off as usize) > code_len || (code_off & 3) != 0 {
                    return None;
                }
                let act = match tag {
                    0 => {
                        if dwarf_reg != 0 || val > max_cfa {
                            return None;
                        }
                        crate::x64::dwarf::UnwindAction::DefCfaOffset {
                            code_off,
                            cfa_offset: val,
                        }
                    }
                    1 => {
                        if val > max_cfa {
                            return None;
                        }
                        crate::x64::dwarf::UnwindAction::DefCfa {
                            code_off,
                            dwarf_reg,
                            cfa_offset: val,
                        }
                    }
                    2 => {
                        if val == 0 || !val.is_multiple_of(8) || val > max_cfa {
                            return None;
                        }
                        crate::x64::dwarf::UnwindAction::SaveReg {
                            code_off,
                            dwarf_reg,
                            neg_offset: val,
                        }
                    }
                    _ => return None,
                };
                if !is_changed {
                    actions.push(act);
                }
            }
            if is_changed {
                None
            } else {
                Some(crate::x64::dwarf::FnDebugInfo {
                    unwind_actions: actions,
                    prologue_end_off,
                })
            }
        }
        _ => return None,
    };

    if r.pos != slice.len() {
        return None;
    }

    Some((
        CachedA64Fn {
            raw_body_hash,
            was_inlinable,
            has_return_call_indirect,
            pre_inline_callees,
            inlined_callees,
            inline_added_insts,
            own_effects,
            tail_callees,
            callee_effects_hash,
            code,
            relocs,
            local_rodata,
            jump_tables,
            safepoints,
            debug_info,
        },
        code_len,
        lro_len,
    ))
}

fn parse_verified_delta<'a>(
    delta_bytes: &'a [u8],
    expected_abi_hash: &[u8; 32],
    expected_base_checksum: &[u8; 32],
    expected_n_defs: usize,
    expected_global_words: usize,
    min_fn_wire: usize,
) -> Option<Vec<(usize, &'a [u8])>> {
    if delta_bytes.len() < DELTA_HEADER_BYTES + 32 || delta_bytes.len() > MAX_DELTA_READ_BYTES {
        return None;
    }
    let (payload, _trailer) = delta_bytes.split_at(delta_bytes.len() - 32);
    let mut r = BinReader::new(payload);
    if r.take(8)? != DELTA_MAGIC {
        return None;
    }
    if r.u32()? != DELTA_VERSION {
        return None;
    }
    if &r.hash32()? != expected_abi_hash {
        return None;
    }
    if &r.hash32()? != expected_base_checksum {
        return None;
    }
    if (r.u32()? as usize) != expected_n_defs {
        return None;
    }
    if (r.u32()? as usize) != expected_global_words {
        return None;
    }
    if r.u8()? != 0 {
        return None;
    }
    let n_entries = r.u32()? as usize;
    if n_entries == 0 || n_entries > MAX_DELTA_ENTRIES {
        return None;
    }
    let mut out = try_vec_with_capacity::<(usize, &'a [u8])>(n_entries)?;
    let mut prev_bi: Option<usize> = None;
    for _ in 0..n_entries {
        let bi = r.u32()? as usize;
        let rec_len = r.u32()? as usize;
        if bi >= expected_n_defs || rec_len < min_fn_wire {
            return None;
        }
        if prev_bi.is_some_and(|p| bi <= p) {
            return None;
        }
        let rec = r.take(rec_len)?;
        out.push((bi, rec));
        prev_bi = Some(bi);
    }
    if r.pos != payload.len() {
        return None;
    }
    Some(out)
}

/// Reads and verifies the AArch64 incremental cache file on disk, returning `None` on any mismatch or I/O error.
pub fn load_a64_inc_cache(
    cache_dir: &Path,
    expected_abi_hash: &[u8; 32],
    expected_n_defs: usize,
    expected_n_total: usize,
    expected_global_words: usize,
) -> Option<A64IncCacheData> {
    load_a64_inc_cache_checked(
        cache_dir,
        expected_abi_hash,
        expected_n_defs,
        expected_n_total,
        expected_global_words,
        usize::MAX,
        None,
    )
}

/// Reads, Merkle-verifies, overlays any matching `.delta` sidecar, and validates the AArch64
/// incremental cache file against `expected_rodata_len` and optional `expected_body_hashes`.
pub fn load_a64_inc_cache_checked(
    cache_dir: &Path,
    expected_abi_hash: &[u8; 32],
    expected_n_defs: usize,
    expected_n_total: usize,
    expected_global_words: usize,
    expected_rodata_len: usize,
    expected_body_hashes: Option<&[[u8; 32]]>,
) -> Option<A64IncCacheData> {
    if expected_n_defs == 0 {
        return None;
    }
    if let Some(bhs) = expected_body_hashes
        && bhs.len() != expected_n_defs
    {
        return None;
    }
    let canon_dir = validate_existing_private_dir(cache_dir)?;
    let path = cache_file_path(&canon_dir, expected_abi_hash);
    let raw = read_private_cache_file(&path)?;
    if raw.len() < 80 {
        return None;
    }
    let payload_len = raw.len() - 32;
    let payload = &raw[..payload_len];
    let stored_digest = &raw[payload_len..];
    let base_checksum = parallel_payload_digest(payload)?;
    if base_checksum.as_slice() != stored_digest {
        return None;
    }

    // Opportunistically load and cryptographically verify `<abi_hash>.delta` bound to `base_checksum`.
    let delta_path = delta_file_path(&canon_dir, expected_abi_hash);
    let delta_raw = read_private_cache_file(&delta_path).and_then(|dbytes| {
        if dbytes.len() < DELTA_HEADER_BYTES + 32 || dbytes.len() > MAX_DELTA_READ_BYTES {
            return None;
        }
        let (d_payload, d_trailer) = dbytes.split_at(dbytes.len() - 32);
        if &d_payload[..8] != DELTA_MAGIC
            || u32::from_le_bytes(d_payload[8..12].try_into().ok()?) != DELTA_VERSION
            || &d_payload[12..44] != expected_abi_hash
            || &d_payload[44..76] != base_checksum.as_slice()
        {
            return None;
        }
        let actual = crate::sha256::digest(d_payload);
        (d_trailer == actual.as_slice()).then_some(dbytes)
    });

    let mut r = BinReader::new(payload);
    if r.take(8)? != MAGIC {
        return None;
    }
    if r.u32()? != FORMAT_VERSION {
        return None;
    }
    let abi_hash = r.hash32()?;
    if &abi_hash != expected_abi_hash {
        return None;
    }
    let n_funcs = r.u32()? as usize;
    if n_funcs != expected_n_defs {
        return None;
    }
    let global_words = r.u32()? as usize;
    if global_words != expected_global_words {
        return None;
    }
    let hit_inline_cap = match r.u8()? {
        0 => false,
        1 => true,
        _ => return None,
    };
    if hit_inline_cap {
        return None;
    }

    let min_fn_wire = FIXED_FN_WIRE_BASE.checked_add(global_words.checked_mul(8)?)?;
    let n_offs = n_funcs.checked_add(1)?;
    let off_raw = r.take(n_offs.checked_mul(4)?)?;
    let entries_abs_base = r.pos;
    let entries = &payload[entries_abs_base..];
    if entries.len() < n_funcs.checked_mul(min_fn_wire)? {
        return None;
    }
    let mut offsets = try_vec_with_capacity::<u32>(n_offs)?;
    for &chunk in off_raw.as_chunks::<4>().0 {
        offsets.push(u32::from_le_bytes(chunk));
    }
    if offsets[0] != 0 || (offsets[n_funcs] as usize) != entries.len() {
        return None;
    }
    for i in 0..n_funcs {
        let start = offsets[i] as usize;
        let end = offsets[i + 1] as usize;
        if end < start || end - start < min_fn_wire {
            return None;
        }
    }

    let delta_overrides: Vec<(usize, &[u8])> = delta_raw
        .as_deref()
        .and_then(|db| {
            parse_verified_delta(
                db,
                expected_abi_hash,
                &base_checksum,
                n_funcs,
                global_words,
                min_fn_wire,
            )
        })
        .unwrap_or_default();
    let delta_lookup = |bi: usize| -> Option<&[u8]> {
        if delta_overrides.is_empty() {
            return None;
        }
        delta_overrides
            .binary_search_by_key(&bi, |&(idx, _)| idx)
            .ok()
            .map(|pos| delta_overrides[pos].1)
    };

    // Fast O(n_funcs) early-bail check using the 32-byte `raw_body_hash` prefix of each entry.
    if let Some(bhs) = expected_body_hashes {
        let mut changed_count = 0usize;
        for (i, expected_bh) in bhs.iter().enumerate() {
            let bh_slice = if let Some(ds) = delta_lookup(i) {
                &ds[..32]
            } else {
                let start = offsets[i] as usize;
                &entries[start..start + 32]
            };
            if bh_slice != expected_bh {
                changed_count += 1;
                if changed_count > n_funcs / 2 && (n_funcs > 8 || changed_count == n_funcs) {
                    return None;
                }
            }
        }
    }

    let mut funcs = try_vec_with_capacity::<CachedA64Fn>(n_funcs)?;
    let mut total_code = 0usize;
    let mut total_ro = 0usize;

    if n_funcs < PARALLEL_INC_MIN_FUNCS {
        for i in 0..n_funcs {
            let (slice, abs_base) = if let Some(ds) = delta_lookup(i) {
                (ds, None)
            } else {
                let off_i = offsets[i] as usize;
                (
                    &entries[off_i..offsets[i + 1] as usize],
                    Some(entries_abs_base + off_i),
                )
            };
            let expected_bh = expected_body_hashes.map(|bhs| &bhs[i]);
            let (cfn, code_len, ro_len) = decode_cached_a64_fn(
                slice,
                abs_base,
                expected_bh,
                n_funcs,
                expected_n_total,
                global_words,
                expected_rodata_len,
            )?;
            total_code = total_code.checked_add(code_len)?;
            total_ro = total_ro.checked_add(ro_len)?;
            if total_code > MAX_TOTAL_CODE_BYTES || total_ro > MAX_TOTAL_RODATA_BYTES {
                return None;
            }
            funcs.push(cfn);
        }
    } else {
        type DecodedSlot = Option<(CachedA64Fn, usize, usize)>;
        let mut decoded_slots = try_vec_with_capacity::<DecodedSlot>(n_funcs)?;
        for _ in 0..n_funcs {
            decoded_slots.push(None);
        }
        let n_threads = std::thread::available_parallelism()
            .map_or(1, |n| n.get())
            .min(16)
            .min(n_funcs);
        let per_worker = n_funcs.div_ceil(n_threads);
        let failed = AtomicBool::new(false);
        let offsets_ref = &offsets;
        let delta_ref = delta_overrides.as_slice();
        let decode_range = |start_idx: usize, slots: &mut [DecodedSlot]| {
            for (j, slot) in slots.iter_mut().enumerate() {
                if failed.load(Ordering::Acquire) {
                    return;
                }
                let i = start_idx + j;
                let (slice, abs_base) = if !delta_ref.is_empty()
                    && let Ok(pos) = delta_ref.binary_search_by_key(&i, |&(idx, _)| idx)
                {
                    (delta_ref[pos].1, None)
                } else {
                    let off_i = offsets_ref[i] as usize;
                    (
                        &entries[off_i..offsets_ref[i + 1] as usize],
                        Some(entries_abs_base + off_i),
                    )
                };
                let expected_bh = expected_body_hashes.map(|bhs| &bhs[i]);
                match decode_cached_a64_fn(
                    slice,
                    abs_base,
                    expected_bh,
                    n_funcs,
                    expected_n_total,
                    global_words,
                    expected_rodata_len,
                ) {
                    Some(v) => *slot = Some(v),
                    None => {
                        failed.store(true, Ordering::Release);
                        return;
                    }
                }
            }
        };
        let mut unspawned: [Option<(usize, usize)>; 16] = [None; 16];
        let mut n_unspawned = 0usize;
        std::thread::scope(|s| {
            let mut rem = decoded_slots.as_mut_slice();
            let mut idx = 0usize;
            while !rem.is_empty() {
                let take = per_worker.min(rem.len());
                let (chunk, rest) = rem.split_at_mut(take);
                let start_idx = idx;
                rem = rest;
                idx += take;
                if rem.is_empty() {
                    decode_range(start_idx, chunk);
                } else if std::thread::Builder::new()
                    .spawn_scoped(s, move || decode_range(start_idx, chunk))
                    .is_err()
                {
                    unspawned[n_unspawned] = Some((start_idx, take));
                    n_unspawned += 1;
                }
            }
        });
        for &(start_idx, take) in unspawned[..n_unspawned].iter().flatten() {
            decode_range(start_idx, &mut decoded_slots[start_idx..start_idx + take]);
        }
        if failed.load(Ordering::Acquire) {
            return None;
        }
        for slot in decoded_slots {
            let (cfn, code_len, ro_len) = slot?;
            total_code = total_code.checked_add(code_len)?;
            total_ro = total_ro.checked_add(ro_len)?;
            if total_code > MAX_TOTAL_CODE_BYTES || total_ro > MAX_TOTAL_RODATA_BYTES {
                return None;
            }
            funcs.push(cfn);
        }
    }

    let delta_dirty: Vec<usize> = delta_overrides.iter().map(|&(bi, _)| bi).collect();
    Some(A64IncCacheData {
        abi_hash,
        global_words,
        hit_inline_cap,
        funcs,
        backing: Some(std::sync::Arc::new(raw)),
        base_checksum: Some(base_checksum),
        delta_dirty,
    })
}

/// Atomically writes the AArch64 incremental cache file to `<cache_dir>/<abi_hash>.bin`
/// (or a compact `<abi_hash>.delta` sidecar when `<= 64` functions changed relative to an
/// intact base `.bin`, avoiding multi-MiB rewrites on small edits).
pub fn save_a64_inc_cache(cache_dir: &Path, data: &A64IncCacheData) {
    let _ = save_a64_inc_cache_inner(cache_dir, data);
}

fn save_a64_inc_cache_inner(cache_dir: &Path, data: &A64IncCacheData) -> Option<()> {
    let dir = crate::build::ensure_private_dir(cache_dir).ok()?;
    sweep_stale_tmp_files_with_cutoff(&dir, std::time::Duration::from_secs(60));

    let n_defs = data.funcs.len();
    let fixed_fn = FIXED_FN_WIRE_BASE.checked_add(data.global_words.checked_mul(8)?)?;
    let target = cache_file_path(&dir, &data.abi_hash);
    let delta_target = delta_file_path(&dir, &data.abi_hash);
    let backing = data.backing.as_deref().map(Vec::as_slice);

    // Fast path: small incremental update against an intact base `.bin` -> write compact `.delta`!
    if let Some(base_ck) = data.base_checksum
        && !data.hit_inline_cap
        && data.delta_dirty.len() <= MAX_DELTA_ENTRIES
        && fs::symlink_metadata(&target).is_ok_and(|m| m.file_type().is_file())
    {
        if data.delta_dirty.is_empty() {
            return Some(());
        }
        let mut delta_total = DELTA_HEADER_BYTES;
        let mut delta_ok = true;
        let mut prev_bi: Option<usize> = None;
        for &bi in &data.delta_dirty {
            if bi >= n_defs || prev_bi.is_some_and(|p| bi <= p) {
                delta_ok = false;
                break;
            }
            prev_bi = Some(bi);
            let Some(sz) = fn_wire_len(&data.funcs[bi], fixed_fn) else {
                delta_ok = false;
                break;
            };
            let Some(next) = delta_total.checked_add(8).and_then(|n| n.checked_add(sz)) else {
                delta_ok = false;
                break;
            };
            if next > MAX_DELTA_PAYLOAD_BYTES {
                delta_ok = false;
                break;
            }
            delta_total = next;
        }
        if delta_ok && let Some(mut dout) = try_vec_with_capacity::<u8>(delta_total + 32) {
            dout.extend_from_slice(DELTA_MAGIC);
            dout.extend_from_slice(&DELTA_VERSION.to_le_bytes());
            dout.extend_from_slice(&data.abi_hash);
            dout.extend_from_slice(&base_ck);
            dout.extend_from_slice(&(n_defs as u32).to_le_bytes());
            dout.extend_from_slice(&(data.global_words as u32).to_le_bytes());
            dout.push(u8::from(data.hit_inline_cap));
            dout.extend_from_slice(&(data.delta_dirty.len() as u32).to_le_bytes());
            debug_assert_eq!(dout.len(), DELTA_HEADER_BYTES);
            for &bi in &data.delta_dirty {
                let f = &data.funcs[bi];
                let sz = fn_wire_len(f, fixed_fn)?;
                dout.extend_from_slice(&(bi as u32).to_le_bytes());
                dout.extend_from_slice(&(sz as u32).to_le_bytes());
                let start = dout.len();
                dout.resize(start + sz, 0);
                let mut w = SliceWriter {
                    buf: &mut dout[start..start + sz],
                    pos: 0,
                };
                write_cached_a64_fn(&mut w, f, data.global_words, backing);
                debug_assert_eq!(w.pos, sz);
            }
            debug_assert_eq!(dout.len(), delta_total);
            let ck = crate::sha256::digest(&dout);
            dout.extend_from_slice(&ck);
            let _ = write_file_atomic(&dir, &delta_target, &dout, None);
            return Some(());
        }
    }

    let off_table_bytes = n_defs.checked_add(1)?.checked_mul(4)?;
    let entries_base = 53usize.checked_add(off_table_bytes)?;
    let mut offsets = try_vec_with_capacity::<u32>(n_defs + 1)?;
    let mut cur_entry_off = 0usize;
    offsets.push(0u32);
    for f in &data.funcs {
        let sz = fn_wire_len(f, fixed_fn)?;
        let next = cur_entry_off.checked_add(sz)?;
        if entries_base.checked_add(next)?.checked_add(32)? > MAX_CACHE_FILE_BYTES {
            return None;
        }
        cur_entry_off = next;
        offsets.push(u32::try_from(next).ok()?);
    }

    let payload_len = entries_base + cur_entry_off;
    let mut out = try_vec_with_capacity::<u8>(payload_len + 32)?;
    out.extend_from_slice(MAGIC);
    out.extend_from_slice(&FORMAT_VERSION.to_le_bytes());
    out.extend_from_slice(&data.abi_hash);
    out.extend_from_slice(&(n_defs as u32).to_le_bytes());
    out.extend_from_slice(&(data.global_words as u32).to_le_bytes());
    out.push(u8::from(data.hit_inline_cap));
    for &off in &offsets {
        out.extend_from_slice(&off.to_le_bytes());
    }
    debug_assert_eq!(out.len(), entries_base);
    out.resize(payload_len, 0);

    let global_words = data.global_words;
    let funcs = &data.funcs;
    let entries_buf = &mut out[entries_base..payload_len];
    if n_defs < PARALLEL_INC_MIN_FUNCS {
        let mut w = SliceWriter {
            buf: entries_buf,
            pos: 0,
        };
        for f in funcs {
            write_cached_a64_fn(&mut w, f, global_words, backing);
        }
        debug_assert_eq!(w.pos, entries_buf.len());
    } else {
        let n_threads = std::thread::available_parallelism()
            .map_or(1, |n| n.get())
            .min(16)
            .min(n_defs);
        let per_worker = n_defs.div_ceil(n_threads);
        let write_range = |start_idx: usize, end_idx: usize, slice: &mut [u8]| {
            let mut w = SliceWriter { buf: slice, pos: 0 };
            for f in &funcs[start_idx..end_idx] {
                write_cached_a64_fn(&mut w, f, global_words, backing);
            }
            debug_assert_eq!(w.pos, slice.len());
        };
        let mut unspawned: [Option<(usize, usize)>; 16] = [None; 16];
        let mut n_unspawned = 0usize;
        std::thread::scope(|s| {
            let mut rem_buf = entries_buf;
            let mut idx = 0usize;
            while idx < n_defs {
                let end_idx = (idx + per_worker).min(n_defs);
                let byte_len = (offsets[end_idx] - offsets[idx]) as usize;
                let (chunk_buf, rest_buf) = rem_buf.split_at_mut(byte_len);
                let start_idx = idx;
                rem_buf = rest_buf;
                idx = end_idx;
                if idx == n_defs {
                    write_range(start_idx, end_idx, chunk_buf);
                } else if std::thread::Builder::new()
                    .spawn_scoped(s, move || write_range(start_idx, end_idx, chunk_buf))
                    .is_err()
                {
                    unspawned[n_unspawned] = Some((start_idx, end_idx));
                    n_unspawned += 1;
                }
            }
        });
        for &(start_idx, end_idx) in unspawned[..n_unspawned].iter().flatten() {
            let b0 = offsets[start_idx] as usize;
            let b1 = offsets[end_idx] as usize;
            write_range(
                start_idx,
                end_idx,
                &mut out[entries_base + b0..entries_base + b1],
            );
        }
    }

    let digest = parallel_payload_digest(&out)?;
    if write_file_atomic(&dir, &target, &out, Some(&digest)) {
        let _ = fs::remove_file(&delta_target);
    }
    Some(())
}

/// Fast O(1) existence check for `<cache_dir>/v.<shell_hash>.vidx`.
pub fn has_a64_val_index(cache_dir: &Path, shell_hash: &[u8; 32]) -> bool {
    let path = vidx_file_path(cache_dir, shell_hash);
    fs::symlink_metadata(&path).is_ok_and(|m| m.file_type().is_file())
}

/// Loads and Merkle-verifies `<cache_dir>/v.<shell_hash>.vidx`.
pub fn load_a64_val_index(
    cache_dir: &Path,
    expected_shell_hash: &[u8; 32],
    expected_n_defs: usize,
) -> Option<ValIndexData> {
    let canon_dir = validate_existing_private_dir(cache_dir)?;
    let path = vidx_file_path(&canon_dir, expected_shell_hash);
    let bytes = read_private_cache_file(&path)?;
    if bytes.len() > MAX_VIDX_FILE_BYTES || bytes.len() < 113 {
        return None;
    }
    let (payload, trailer) = bytes.split_at(bytes.len() - 32);
    if parallel_payload_digest(payload)? != trailer {
        return None;
    }
    let mut r = BinReader::new(payload);
    if r.take(8)? != VIDX_MAGIC || r.u32()? != VIDX_VERSION {
        return None;
    }
    let shell_hash = r.hash32()?;
    if &shell_hash != expected_shell_hash {
        return None;
    }
    let abi_hash = r.hash32()?;
    let n_defs = r.u32()? as usize;
    if n_defs != expected_n_defs {
        return None;
    }
    let has_topo = r.u8()? != 0;
    let (topo_bottom_up, in_cycle) = if has_topo {
        r.check_remaining(n_defs, 4)?;
        let mut topo = try_vec_with_capacity::<usize>(n_defs)?;
        let raw_topo = r.take(n_defs.checked_mul(4)?)?;
        for &ch in raw_topo.as_chunks::<4>().0 {
            let idx = u32::from_le_bytes(ch) as usize;
            if idx >= n_defs {
                return None;
            }
            topo.push(idx);
        }
        let cyc_bytes = r.take(n_defs.div_ceil(8))?;
        let mut cyc = try_vec_with_capacity::<bool>(n_defs)?;
        for i in 0..n_defs {
            cyc.push((cyc_bytes[i >> 3] & (1u8 << (i & 7))) != 0);
        }
        (topo, cyc)
    } else {
        (Vec::new(), Vec::new())
    };

    let mut bodies = try_vec_with_capacity::<ValBodyEntry>(n_defs)?;
    for _ in 0..n_defs {
        let raw_body_hash = r.hash32()?;
        let total_locals = r.u32()?;
        let insn_count = r.u32()?;
        let imm_elems = r.u32()?;
        let saw_data_count_op = r.u8()? != 0;
        let uses_exceptions = r.u8()? != 0;
        let uses_bulk_data = r.u8()? != 0;
        let uses_bulk_elem = r.u8()? != 0;
        let uses_gc = r.u8()? != 0;
        let uses_threads = r.u8()? != 0;
        let uses_continuations = r.u8()? != 0;
        let written_extra_mems = r.u64()?;
        let n_dyn = r.u32()? as usize;
        if n_dyn > 65_536 {
            return None;
        }
        r.check_remaining(n_dyn, 4)?;
        let mut dyn_table_ops = try_vec_with_capacity(n_dyn)?;
        for _ in 0..n_dyn {
            dyn_table_ops.push(r.u32()?);
        }
        let sig_arity = r.u32()?;
        let br_table_entries = r.u32()?;
        let read_pairs = |r: &mut BinReader<'_>| -> Option<Vec<(u32, u32)>> {
            let n = r.u32()? as usize;
            if n > 65_536 {
                return None;
            }
            r.check_remaining(n, 8)?;
            let mut out = try_vec_with_capacity(n)?;
            for _ in 0..n {
                out.push((r.u32()?, r.u32()?));
            }
            Some(out)
        };
        let g_reads = read_pairs(&mut r)?;
        let g_writes = read_pairs(&mut r)?;
        let ci_pairs = read_pairs(&mut r)?;
        bodies.push(ValBodyEntry {
            raw_body_hash,
            total_locals,
            insn_count,
            imm_elems,
            saw_data_count_op,
            uses_exceptions,
            uses_bulk_data,
            uses_bulk_elem,
            uses_gc,
            uses_threads,
            uses_continuations,
            written_extra_mems,
            dyn_table_ops,
            sig_arity,
            br_table_entries,
            g_reads,
            g_writes,
            ci_pairs,
        });
    }
    if r.pos != payload.len() {
        return None;
    }
    Some(ValIndexData {
        shell_hash,
        abi_hash,
        topo_bottom_up,
        in_cycle,
        bodies,
    })
}

/// Atomically saves `ValIndexData` to `<cache_dir>/v.<shell_hash>.vidx`. Best-effort.
pub fn save_a64_val_index(cache_dir: &Path, data: &ValIndexData) {
    let Ok(dir) = crate::build::ensure_private_dir(cache_dir) else {
        return;
    };
    let n_defs = data.bodies.len();
    let has_topo = data.topo_bottom_up.len() == n_defs && data.in_cycle.len() == n_defs;
    let est =
        85 + if has_topo {
            n_defs * 4 + n_defs.div_ceil(8)
        } else {
            0
        } + n_defs * 68
            + 32;
    let Some(mut out) = try_vec_with_capacity::<u8>(est.min(MAX_VIDX_FILE_BYTES)) else {
        return;
    };
    out.extend_from_slice(VIDX_MAGIC);
    out.extend_from_slice(&VIDX_VERSION.to_le_bytes());
    out.extend_from_slice(&data.shell_hash);
    out.extend_from_slice(&data.abi_hash);
    out.extend_from_slice(&(n_defs as u32).to_le_bytes());
    out.push(u8::from(has_topo));
    if has_topo {
        for &idx in &data.topo_bottom_up {
            out.extend_from_slice(&(idx as u32).to_le_bytes());
        }
        let mut cyc_bytes = vec![0u8; n_defs.div_ceil(8)];
        for (i, &c) in data.in_cycle.iter().enumerate() {
            if c {
                cyc_bytes[i >> 3] |= 1u8 << (i & 7);
            }
        }
        out.extend_from_slice(&cyc_bytes);
    }
    for b in &data.bodies {
        out.extend_from_slice(&b.raw_body_hash);
        out.extend_from_slice(&b.total_locals.to_le_bytes());
        out.extend_from_slice(&b.insn_count.to_le_bytes());
        out.extend_from_slice(&b.imm_elems.to_le_bytes());
        out.push(u8::from(b.saw_data_count_op));
        out.push(u8::from(b.uses_exceptions));
        out.push(u8::from(b.uses_bulk_data));
        out.push(u8::from(b.uses_bulk_elem));
        out.push(u8::from(b.uses_gc));
        out.push(u8::from(b.uses_threads));
        out.push(u8::from(b.uses_continuations));
        out.extend_from_slice(&b.written_extra_mems.to_le_bytes());
        out.extend_from_slice(&(b.dyn_table_ops.len() as u32).to_le_bytes());
        for &t in &b.dyn_table_ops {
            out.extend_from_slice(&t.to_le_bytes());
        }
        out.extend_from_slice(&b.sig_arity.to_le_bytes());
        out.extend_from_slice(&b.br_table_entries.to_le_bytes());
        for pairs in [&b.g_reads, &b.g_writes, &b.ci_pairs] {
            out.extend_from_slice(&(pairs.len() as u32).to_le_bytes());
            for &(k, v) in pairs {
                out.extend_from_slice(&k.to_le_bytes());
                out.extend_from_slice(&v.to_le_bytes());
            }
        }
        if out.len() + 32 > MAX_VIDX_FILE_BYTES {
            return;
        }
    }
    let Some(checksum) = parallel_payload_digest(&out) else {
        return;
    };
    let target = vidx_file_path(&dir, &data.shell_hash);
    let _ = write_file_atomic(&dir, &target, &out, Some(&checksum));
}

/// Builds a `CachedA64Fn` snapshot from a freshly compiled `A64Asm` using fallible allocations.
#[allow(clippy::too_many_arguments)]
pub fn try_build_cached_a64_fn(
    raw_body_hash: [u8; 32],
    was_inlinable: bool,
    has_return_call_indirect: bool,
    pre_inline_callees: Vec<(u32, u32)>,
    inlined_callees: Vec<u32>,
    inline_added_insts: u32,
    own_effects: FnOwnEffects,
    tail_callees: Vec<u32>,
    callee_effects_hash: [u8; 32],
    asm: &A64Asm,
) -> Option<CachedA64Fn> {
    let code = try_copy_slice(&asm.code)?;
    let local_rodata = try_copy_slice(&asm.local_rodata)?;
    let relocs = try_copy_slice(&asm.relocs)?;
    let jump_tables = asm.resolved_jump_tables().ok()?;
    let mut safepoints = try_vec_with_capacity(asm.safepoints.len())?;
    for sp in &asm.safepoints {
        safepoints.push(SafepointRecord {
            code_off: sp.code_off,
            frame_caller_ret_off: sp.frame_caller_ret_off,
            gc_slots: try_copy_slice(&sp.gc_slots)?,
            ext_slots: try_copy_slice(&sp.ext_slots)?,
            live_callee_mask: sp.live_callee_mask,
            pushed_callee_mask: sp.pushed_callee_mask,
        });
    }
    Some(CachedA64Fn {
        raw_body_hash,
        was_inlinable,
        has_return_call_indirect,
        pre_inline_callees,
        inlined_callees,
        inline_added_insts,
        own_effects,
        tail_callees,
        callee_effects_hash,
        code: CachedBytes::Owned(code),
        relocs,
        local_rodata: CachedBytes::Owned(local_rodata),
        jump_tables,
        safepoints,
        debug_info: asm.debug_info.clone(),
    })
}
