//! Build shared read-only data, runtime helpers, and target entry points.

use super::{X64CompileError, X64CompileOptions};
use crate::x64::asm::Asm;
use crate::x64::layout::{CiTableLayout, CtxLayout, StoreContextRestore, align_up_checked};
use crate::x64::module::{
    CompileBudget, MAX_TOTAL_RODATA_BYTES, X64ConstVal, X64Module, X64Target,
};
use crate::x64::runtime::{
    RuntimeTables, TRAP_MESSAGES, emit_all_exports, emit_all_helpers, emit_import_trampoline,
    export_val_kind, global_kind_code,
};
use crate::x64::standalone_rt::{emit_standalone_entry, emit_standalone_import_trampoline};
use crate::x64::{NativeOutlinePlan, NativeStartupPlan, gc_rt, module, store_rt};
use wtime_types::ValType;
use wtime_validate::DecodedModule;

/// Shared `.rodata` scalar/vector constants.
///
/// Invariant: `f32_abs`, `f32_neg`, `f64_abs`, `f64_neg` are each 16-byte aligned and 16 bytes
/// wide because `lower.rs` emits 128-bit RIP-relative `andps`/`xorps`/`andpd`/`xorpd` operands.
#[derive(Clone, Copy, Debug, Default)]
pub struct RodataConsts {
    pub f32_abs: u32,
    pub f32_neg: u32,
    pub f64_abs: u32,
    pub f64_neg: u32,
    pub f32_qnan: u32,
    pub f64_qnan: u32,
    pub mxcsr_wasm: u32,
    // Truncation helper boundary constants:
    pub f32_neg_one: u32,
    pub f32_neg_2p31: u32,
    pub f32_2p31: u32,
    pub f32_2p32: u32,
    pub f32_neg_2p63: u32,
    pub f32_2p63: u32,
    pub f32_2p64: u32,
    pub f64_neg_one: u32,
    pub f64_neg_2p31_m1: u32,
    pub f64_2p31: u32,
    pub f64_2p32: u32,
    pub f64_neg_2p63: u32,
    pub f64_2p63: u32,
    pub f64_2p64: u32,
}

struct RodataBuilder {
    buf: Vec<u8>,
}

impl RodataBuilder {
    fn new() -> Self {
        Self {
            buf: Vec::with_capacity(4096),
        }
    }

    fn align(&mut self, align: usize) -> Result<u32, String> {
        let next = align_up_checked(self.buf.len(), align)?;
        if next > MAX_TOTAL_RODATA_BYTES {
            return Err(format!(
                "x64: .rodata ({next} B) exceeds cap {MAX_TOTAL_RODATA_BYTES} B"
            ));
        }
        self.buf.resize(next, 0);
        u32::try_from(self.buf.len()).map_err(|_| "x64: .rodata offset exceeds u32".into())
    }

    fn push_bytes(&mut self, align: usize, bytes: &[u8]) -> Result<u32, String> {
        let off = self.align(align)?;
        let end = self
            .buf
            .len()
            .checked_add(bytes.len())
            .ok_or("x64: .rodata size overflow")?;
        if end > MAX_TOTAL_RODATA_BYTES {
            return Err(format!(
                "x64: .rodata ({end} B) exceeds cap {MAX_TOTAL_RODATA_BYTES} B"
            ));
        }
        self.buf.extend_from_slice(bytes);
        Ok(off)
    }

    fn push_zeros(&mut self, align: usize, len: usize) -> Result<u32, String> {
        let off = self.align(align)?;
        let end = self
            .buf
            .len()
            .checked_add(len)
            .ok_or("x64: .rodata size overflow")?;
        if end > MAX_TOTAL_RODATA_BYTES {
            return Err(format!(
                "x64: .rodata ({end} B) exceeds cap {MAX_TOTAL_RODATA_BYTES} B"
            ));
        }
        self.buf.resize(end, 0);
        Ok(off)
    }

    fn push_u32(&mut self, v: u32) -> Result<u32, String> {
        self.push_bytes(4, &v.to_le_bytes())
    }

    fn push_u64(&mut self, v: u64) -> Result<u32, String> {
        self.push_bytes(8, &v.to_le_bytes())
    }
}

pub(super) struct CallExportPatch {
    pub(super) table_rodata_off: u32,
    pub(super) entry_fn_rel_off: u32,
    pub(super) func_idx: usize,
}

pub(in crate::x64) struct SharedRodata {
    rodata: Vec<u8>,
    pub(in crate::x64) consts: RodataConsts,
    tables: RuntimeTables,
    ci_tables: Vec<CiTableLayout>,
    call_export_patches: Vec<CallExportPatch>,
    pgo_path_ro_off: u32,
    gc_rodata: Option<gc_rt::GcRodataInfo>,
}

pub(in crate::x64) fn build_shared_rodata(
    decoded: &DecodedModule,
    module: &X64Module,
    layout: &CtxLayout,
    pgo_gen_path_nul: Option<&[u8]>,
    budget: &CompileBudget,
) -> Result<SharedRodata, String> {
    let layout_global_offs = &layout.global_offs;
    let mut rb = RodataBuilder::new();

    // 1. Fixed vector & scalar constants (all 128-bit masks 16-byte aligned and 16 bytes wide!).
    let mut f32_abs_bytes = [0u8; 16];
    let mut f32_neg_bytes = [0u8; 16];
    for lane in 0..4 {
        f32_abs_bytes[lane * 4..lane * 4 + 4].copy_from_slice(&0x7fff_ffffu32.to_le_bytes());
        f32_neg_bytes[lane * 4..lane * 4 + 4].copy_from_slice(&0x8000_0000u32.to_le_bytes());
    }
    let mut f64_abs_bytes = [0u8; 16];
    let mut f64_neg_bytes = [0u8; 16];
    for lane in 0..2 {
        f64_abs_bytes[lane * 8..lane * 8 + 8]
            .copy_from_slice(&0x7fff_ffff_ffff_ffffu64.to_le_bytes());
        f64_neg_bytes[lane * 8..lane * 8 + 8]
            .copy_from_slice(&0x8000_0000_0000_0000u64.to_le_bytes());
    }
    let f32_abs = rb.push_bytes(16, &f32_abs_bytes)?;
    let f32_neg = rb.push_bytes(16, &f32_neg_bytes)?;
    let f64_abs = rb.push_bytes(16, &f64_abs_bytes)?;
    let f64_neg = rb.push_bytes(16, &f64_neg_bytes)?;
    let f32_qnan = rb.push_u32(0x7fc0_0000)?;
    let f64_qnan = rb.push_u64(0x7ff8_0000_0000_0000)?;
    let mxcsr_wasm = rb.push_u32(0x0000_1f80)?;

    // Exact IEEE-754 truncation boundary constants.
    let f32_neg_one = rb.push_u32((-1.0f32).to_bits())?;
    let f32_neg_2p31 = rb.push_u32((-2147483648.0f32).to_bits())?;
    let f32_2p31 = rb.push_u32((2147483648.0f32).to_bits())?;
    let f32_2p32 = rb.push_u32((4294967296.0f32).to_bits())?;
    let f32_neg_2p63 = rb.push_u32((-9223372036854775808.0f32).to_bits())?;
    let f32_2p63 = rb.push_u32((9223372036854775808.0f32).to_bits())?;
    let f32_2p64 = rb.push_u32((18446744073709551616.0f32).to_bits())?;

    let f64_neg_one = rb.push_u64((-1.0f64).to_bits())?;
    let f64_neg_2p31_m1 = rb.push_u64((-2147483649.0f64).to_bits())?;
    let f64_2p31 = rb.push_u64((2147483648.0f64).to_bits())?;
    let f64_2p32 = rb.push_u64((4294967296.0f64).to_bits())?;
    let f64_neg_2p63 = rb.push_u64((-9223372036854775808.0f64).to_bits())?;
    let f64_2p63 = rb.push_u64((9223372036854775808.0f64).to_bits())?;
    let f64_2p64 = rb.push_u64((18446744073709551616.0f64).to_bits())?;

    let ro = RodataConsts {
        f32_abs,
        f32_neg,
        f64_abs,
        f64_neg,
        f32_qnan,
        f64_qnan,
        mxcsr_wasm,
        f32_neg_one,
        f32_neg_2p31,
        f32_2p31,
        f32_2p32,
        f32_neg_2p63,
        f32_2p63,
        f32_2p64,
        f64_neg_one,
        f64_neg_2p31_m1,
        f64_2p31,
        f64_2p32,
        f64_neg_2p63,
        f64_2p63,
        f64_2p64,
    };

    // Valid non-null `.rodata` sentinel byte for empty strings (no NULL pointers ever returned).
    let empty_str_off = rb.push_bytes(1, &[0u8])?;
    let push_str = |rb: &mut RodataBuilder, s: &str| -> Result<(u32, u32), String> {
        if s.is_empty() {
            Ok((empty_str_off, 0))
        } else {
            let len = u32::try_from(s.len()).map_err(|_| "x64: string exceeds u32")?;
            let off = rb.push_bytes(1, s.as_bytes())?;
            Ok((off, len))
        }
    };

    // 2. Trap messages & 22-entry table: (rel_off: i32, len: u32).
    let mut trap_str_offs = [(0u32, 0u32); TRAP_MESSAGES.len()];
    for (i, msg) in TRAP_MESSAGES.iter().enumerate() {
        trap_str_offs[i] = push_str(&mut rb, msg)?;
    }
    let trap_table_off = rb.align(4)?;
    for &(soff, slen) in &trap_str_offs {
        let rel = i32::try_from(i64::from(soff) - i64::from(trap_table_off))
            .map_err(|_| "x64: trap string rel32 overflow")?;
        rb.push_bytes(1, &rel.to_le_bytes())?;
        rb.push_bytes(1, &slen.to_le_bytes())?;
    }

    // 3. Import strings & table: (mod_rel: i32, mod_len: u32, name_rel: i32, name_len: u32).
    let mut imp_offs = Vec::with_capacity(module.imports.len());
    for (i, (m, n)) in module.imports.iter().enumerate() {
        if (i & 4095) == 4095 {
            budget.check_deadline()?;
        }
        imp_offs.push((push_str(&mut rb, m)?, push_str(&mut rb, n)?));
    }
    let imp_table_off = rb.align(4)?;
    for &((moff, mlen), (noff, nlen)) in &imp_offs {
        let mrel = i32::try_from(i64::from(moff) - i64::from(imp_table_off))
            .map_err(|_| "x64: import mod rel32 overflow")?;
        let nrel = i32::try_from(i64::from(noff) - i64::from(imp_table_off))
            .map_err(|_| "x64: import name rel32 overflow")?;
        rb.push_bytes(1, &mrel.to_le_bytes())?;
        rb.push_bytes(1, &mlen.to_le_bytes())?;
        rb.push_bytes(1, &nrel.to_le_bytes())?;
        rb.push_bytes(1, &nlen.to_le_bytes())?;
    }
    let imp_count =
        u32::try_from(module.imports.len()).map_err(|_| "x64: import count exceeds u32")?;

    // 4. `wtime_aot_call_export` table (16 B entries, Cdylib/StandaloneExec only):
    //    +0: name_rel: i32, +4: name_len: u32, +8: fn_rel: i32 (patched), +12: arg_kind: u8, +13: ret_kind: u8
    let is_store = module.target == X64Target::StoreCdylib;
    let mut call_export_items = Vec::new();
    if !is_store {
        for (i, (name, fi)) in module.exported_funcs.iter().enumerate() {
            if (i & 4095) == 4095 {
                budget.check_deadline()?;
            }
            let Some(fty) = module.func_type(*fi) else {
                continue;
            };
            let (Some(ak), Some(rk)) =
                (export_val_kind(&fty.params), export_val_kind(&fty.results))
            else {
                continue;
            };
            let (noff, nlen) = push_str(&mut rb, name)?;
            call_export_items.push((noff, nlen, *fi, ak as u8, rk as u8));
        }
    }
    let call_export_table_off = rb.align(4)?;
    let mut call_export_patches = Vec::with_capacity(call_export_items.len());
    for &(noff, nlen, fi, ak, rk) in &call_export_items {
        let nrel = i32::try_from(i64::from(noff) - i64::from(call_export_table_off))
            .map_err(|_| "x64: export name rel32 overflow")?;
        rb.push_bytes(1, &nrel.to_le_bytes())?;
        rb.push_bytes(1, &nlen.to_le_bytes())?;
        let fn_rel_off = rb.push_bytes(1, &0i32.to_le_bytes())?;
        rb.push_bytes(1, &[ak, rk, 0, 0])?;
        call_export_patches.push(CallExportPatch {
            table_rodata_off: call_export_table_off,
            entry_fn_rel_off: fn_rel_off,
            func_idx: fi,
        });
    }
    let call_export_count =
        u32::try_from(call_export_items.len()).map_err(|_| "x64: export count exceeds u32")?;

    // 5. `wtime_aot_get_global` / `wtime_aot_active_get_global` table (24 B entries, 8-byte aligned):
    //    +0: name_rel: i32, +4: name_len: u32, +8: kind: u8, +9: is_const: u8, +10..12: pad,
    //    +12: ctx_off: i32, +16: const_bits: u64
    let mut get_global_items = Vec::new();
    let mut set_global_items = Vec::new();
    if !is_store {
        for (i, (name, gi, vt, mutable)) in module.exported_globals.iter().enumerate() {
            if (i & 4095) == 4095 {
                budget.check_deadline()?;
            }
            let Some(kind) = global_kind_code(*vt) else {
                continue; // V128 excluded from scalar/ref global API
            };
            let (noff, nlen) = push_str(&mut rb, name)?;
            match module.global_consts[*gi] {
                Some(c) => {
                    // Store I32/F32 constants 32-bit zero-extended (never sign-extended for negative I32!).
                    let bits: u64 = match c {
                        X64ConstVal::I32(v) => u64::from(v as u32),
                        X64ConstVal::I64(v) => v as u64,
                        X64ConstVal::F32(b) => u64::from(b),
                        X64ConstVal::F64(b) => b,
                        X64ConstVal::RefNull => 0,
                        X64ConstVal::FuncRef(f) => u64::from(f) + 1,
                        X64ConstVal::I31(enc) => u64::from(enc),
                        X64ConstVal::ExternI31(enc) => module::GC_EXT_I31_TAG_HI | u64::from(enc),
                        X64ConstVal::V128(_) | X64ConstVal::RuntimeGc => continue,
                    };
                    get_global_items.push((noff, nlen, kind, 1u8, 0i32, bits));
                }
                None => {
                    let ctx_off = layout_global_offs[*gi];
                    get_global_items.push((noff, nlen, kind, 0u8, ctx_off, 0u64));
                    if *mutable {
                        let is64 = u8::from(!matches!(vt, ValType::I32 | ValType::F32));
                        set_global_items.push((noff, nlen, ctx_off, is64));
                    }
                }
            }
        }
    }
    let get_global_table_off = rb.align(8)?;
    for &(noff, nlen, kind, is_const, ctx_off, const_bits) in &get_global_items {
        let nrel = i32::try_from(i64::from(noff) - i64::from(get_global_table_off))
            .map_err(|_| "x64: get_global name rel32 overflow")?;
        rb.push_bytes(1, &nrel.to_le_bytes())?;
        rb.push_bytes(1, &nlen.to_le_bytes())?;
        rb.push_bytes(1, &[kind, is_const, 0, 0])?;
        rb.push_bytes(1, &ctx_off.to_le_bytes())?;
        rb.push_bytes(1, &const_bits.to_le_bytes())?;
    }
    let get_global_count = u32::try_from(get_global_items.len())
        .map_err(|_| "x64: global export count exceeds u32")?;

    // 6. `wtime_aot_set_global` table (16 B entries):
    //    +0: name_rel: i32, +4: name_len: u32, +8: ctx_off: i32, +12: is64: u8
    let set_global_table_off = rb.align(4)?;
    for &(noff, nlen, ctx_off, is64) in &set_global_items {
        let nrel = i32::try_from(i64::from(noff) - i64::from(set_global_table_off))
            .map_err(|_| "x64: set_global name rel32 overflow")?;
        rb.push_bytes(1, &nrel.to_le_bytes())?;
        rb.push_bytes(1, &nlen.to_le_bytes())?;
        rb.push_bytes(1, &ctx_off.to_le_bytes())?;
        rb.push_bytes(1, &[is64, 0, 0, 0])?;
    }
    let set_global_count = u32::try_from(set_global_items.len())
        .map_err(|_| "x64: mutable global export count exceeds u32")?;

    // 7. Non-zero V128 global initializers (16-byte aligned).
    let mut v128_global_inits = Vec::new();
    for (k, &init) in module.global_inits.iter().enumerate() {
        if module.global_consts[k].is_none()
            && let X64ConstVal::V128(bytes) = init
            && bytes != [0u8; 16]
        {
            let off = rb.push_bytes(16, &bytes)?;
            v128_global_inits.push((k, off));
        }
    }

    // 8. `call_indirect` dispatch tables (placed BEFORE data segments so edits to data segment
    //    lengths do not shift `ci_tables` offsets or invalidate incremental function caches).
    let mut ci_tables = Vec::with_capacity(module.ci_sigs.len());
    for ci in &module.ci_sigs {
        let bytes = if ci.is_dynamic || ci.is_call_ref {
            0
        } else {
            (ci.span as usize)
                .checked_mul(4)
                .ok_or("x64: call_indirect table size overflow")?
        };
        let ro_off = if bytes == 0 {
            0
        } else {
            rb.push_zeros(4, bytes)?
        };
        let pgo_func_id_ro_off =
            if pgo_gen_path_nul.is_some() && !ci.is_dynamic && !ci.is_call_ref && ci.span > 0 {
                let mut ids = vec![0u32; ci.span as usize];
                for &(slot, fidx) in &ci.targets {
                    ids[(slot - ci.min_slot) as usize] = fidx + 1;
                }
                let off = rb.align(4)?;
                for id in ids {
                    rb.push_u32(id)?;
                }
                off
            } else {
                0
            };
        ci_tables.push(CiTableLayout {
            table_len: ci.table_len,
            min_slot: ci.min_slot,
            span: ci.span,
            rodata_off: ro_off,
            pgo_func_id_ro_off,
            dyn_table_desc_off: -1,
            canon_sig: ci.canon_sig,
            is_call_ref: ci.is_call_ref,
            table_is64: ci.table_is64,
        });
    }

    // 8b. Dynamic funcref `call_indirect` signature table & `call_indirect`/`call_ref` function
    //     address dispatch table (zero overhead when neither feature is used).
    let n_funcs = module.func_canon_sig.len();
    let is_store = module.target == X64Target::StoreCdylib;
    let func_sig_ro_off = if !is_store && module.uses_dyn_ci {
        let sig_off = rb.align(4)?;
        for &cs in &module.func_canon_sig {
            rb.push_u32(cs)?;
        }
        sig_off
    } else {
        0
    };
    let func_addr_ro_off = if !is_store && (module.uses_dyn_ci || module.uses_call_ref) {
        rb.push_zeros(4, n_funcs * 4)?
    } else {
        0
    };

    // 9. Active & passive data segment payloads (`WT_DATA`), counted in `MAX_TOTAL_RODATA_BYTES`.
    let mut data_segs = Vec::with_capacity(module.active_data_segs.len());
    for (i, &(mem_idx, mem_off, di)) in module.active_data_segs.iter().enumerate() {
        if (i & 1023) == 1023 {
            budget.check_deadline()?;
        }
        let seg = &decoded.data[di];
        let payload = &decoded.bytes[seg.bytes.start..seg.bytes.end];
        let len = u32::try_from(payload.len()).map_err(|_| "x64: data segment exceeds u32")?;
        let ro_off = if payload.is_empty() {
            empty_str_off
        } else {
            rb.push_bytes(1, payload)?
        };
        data_segs.push((mem_idx, mem_off, ro_off, len));
    }

    // 9b. Passive data descriptor table (8 bytes per data segment: `i32 rel_off, u32 byte_len`).
    let passive_data_table_off = if module.uses_bulk_data && module.data_seg_count > 0 {
        let mut passive_entries: Vec<(u32, u32)> = vec![(empty_str_off, 0); module.data_seg_count];
        for (i, &di) in module.passive_data_segs.iter().enumerate() {
            if (i & 1023) == 1023 {
                budget.check_deadline()?;
            }
            let seg = &decoded.data[di];
            let payload = &decoded.bytes[seg.bytes.start..seg.bytes.end];
            let len = u32::try_from(payload.len()).map_err(|_| "x64: data segment exceeds u32")?;
            let ro_off = if payload.is_empty() {
                empty_str_off
            } else {
                rb.push_bytes(1, payload)?
            };
            passive_entries[di] = (ro_off, len);
        }
        let tbl_off = rb.align(8)?;
        for &(ro_off, len) in &passive_entries {
            let rel = (ro_off as i64 - tbl_off as i64) as i32;
            rb.push_u32(rel as u32)?;
            rb.push_u32(len)?;
        }
        tbl_off
    } else {
        0
    };

    // 9c. Active dynamic-table element initializers & passive element descriptor table
    //     (8 bytes per element segment: `i32 rel_off, u32 elem_len`, payloads stored as `u32`).
    let mut active_dyn_elem_inits = Vec::new();
    let mut passive_elem_entries: Vec<(u32, u32)> = if module.uses_bulk_elem {
        vec![(empty_str_off, 0); module.elem_segs.len()]
    } else {
        Vec::new()
    };
    for (ei, seg) in module.elem_segs.iter().enumerate() {
        let need_active_dyn = seg.gc_entries.is_none()
            && seg
                .active_target
                .is_some_and(|(tbl, _)| module.dyn_tables.contains_key(&tbl));
        let need_passive = module.uses_bulk_elem && seg.is_passive;
        if !need_active_dyn && !need_passive {
            continue;
        }
        let len = u32::try_from(seg.entries.len()).map_err(|_| "x64: elem segment exceeds u32")?;
        let ro_off = if seg.entries.is_empty() {
            empty_str_off
        } else {
            let off = rb.align(4)?;
            for &enc in &seg.entries {
                rb.push_u32(enc)?;
            }
            off
        };
        if let Some((tbl, dst_off)) = seg.active_target
            && need_active_dyn
        {
            active_dyn_elem_inits.push((tbl, dst_off, ro_off, len));
        }
        if need_passive {
            passive_elem_entries[ei] = (ro_off, len);
        }
    }
    let elem_seg_table_off = if module.uses_bulk_elem && !module.elem_segs.is_empty() {
        let tbl_off = rb.align(8)?;
        for &(ro_off, len) in &passive_elem_entries {
            let rel = (ro_off as i64 - tbl_off as i64) as i32;
            rb.push_u32(rel as u32)?;
            rb.push_u32(len)?;
        }
        tbl_off
    } else {
        0
    };

    let pgo_path_ro_off = if let Some(path_nul) = pgo_gen_path_nul {
        rb.push_bytes(1, path_nul)?
    } else {
        0
    };

    let gc_rodata = if module.uses_gc {
        Some(gc_rt::build_gc_rodata(
            &mut rb.buf,
            module,
            layout,
            &passive_elem_entries,
        )?)
    } else {
        None
    };

    budget.charge_rodata(rb.buf.len())?;

    let tables = RuntimeTables {
        trap_table_off,
        imp_table_off,
        imp_count,
        call_export_table_off,
        call_export_count,
        get_global_table_off,
        get_global_count,
        set_global_table_off,
        set_global_count,
        data_segs,
        v128_global_inits,
        passive_data_table_off,
        elem_seg_table_off,
        active_dyn_elem_inits,
        func_sig_ro_off,
        func_addr_ro_off,
    };

    Ok(SharedRodata {
        rodata: rb.buf,
        consts: ro,
        tables,
        ci_tables,
        call_export_patches,
        pgo_path_ro_off,
        gc_rodata,
    })
}

pub(super) struct ImageSections {
    pub(super) rodata: Vec<u8>,
    pub(super) data_order: Vec<usize>,
    pub(super) call_export_patches: Vec<CallExportPatch>,
    pub(super) store_ro_info: Option<store_rt::StoreRodataInfo>,
    pub(super) late_store_metadata: Option<Vec<u8>>,
    pub(super) export_asms: Vec<Asm>,
    pub(super) helper_asms: Vec<Asm>,
    pub(super) import_asms: Vec<Asm>,
    pub(super) store_host_tramp_asms: Vec<Asm>,
    pub(super) store_export_tramp_asms: Vec<Asm>,
}

pub(super) struct PreparedModule {
    pub(super) layout: CtxLayout,
    pub(super) ro: RodataConsts,
    pub(super) pgo_n_ci_sites: u32,
    pub(super) first_outline_helper: u32,
    /// Preserved only for `--pgo-gen` so `pipeline.rs` can re-emit `export_asms` after
    /// post-Stage-2 `WTPGO2` edge counter assignment finalizes `layout.pgo_gen`.
    pub(super) pgo_tables: Option<RuntimeTables>,
    pub(super) image: ImageSections,
}

#[allow(clippy::too_many_arguments)]
pub(super) fn prepare_module(
    wasm: &[u8],
    decoded: &DecodedModule,
    module: &X64Module,
    opts: &X64CompileOptions,
    defined_order: &[u32],
    outline: &NativeOutlinePlan,
    plan: Option<&NativeStartupPlan>,
    budget: &CompileBudget,
    optimize_for_size: bool,
    tiering: bool,
) -> Result<PreparedModule, X64CompileError> {
    if opts.pgo_use.is_some() && opts.pgo_profile.is_some() {
        return Err(X64CompileError::Failed(
            "x64: pgo_use and pgo_profile cannot both be set".into(),
        ));
    }
    let active_pgo = opts.effective_pgo_profile();
    if opts.pgo_gen_path.is_some() && active_pgo.is_some() {
        return Err(X64CompileError::Failed(
            "x64: --pgo-gen and --pgo-use cannot be used together".into(),
        ));
    }
    let pgo_gen_path_nul = match opts.pgo_gen_path.as_deref() {
        Some(p) => Some(crate::pgo::validate_pgo_gen_path(p).map_err(X64CompileError::Failed)?),
        None => None,
    };
    let pgo_n_ci_sites = if pgo_gen_path_nul.is_some() || active_pgo.is_some() {
        crate::pgo::count_wasm_ci_sites(decoded).map_err(X64CompileError::Failed)?
    } else {
        0
    };
    let pgo_mod_hash_lo = if pgo_gen_path_nul.is_some() || active_pgo.is_some() {
        crate::pgo::module_hash_lo(wasm)
    } else {
        0
    };
    if let Some(prof) = active_pgo {
        let n_defs_u32 = u32::try_from(decoded.code.len()).map_err(|_| {
            X64CompileError::Failed("x64: defined function count exceeds u32".into())
        })?;
        prof.verify_matches_module(n_defs_u32, pgo_n_ci_sites, pgo_mod_hash_lo)
            .map_err(X64CompileError::Failed)?;
    }

    // 3. Compute Ctx global/extern-table offsets first, then build shared `.rodata` + `ci_tables`,
    //    then finalize `CtxLayout` with `ci_tables`.
    let preliminary_layout = CtxLayout::compute(module, Vec::new())
        .map_err(X64CompileError::AdmissionRejected)?
        .with_spectre_mitigations(opts.spectre_mitigations)
        .with_guard_pages(opts.guard_pages, module.memory.is_some());
    let SharedRodata {
        mut rodata,
        consts: ro,
        tables,
        ci_tables,
        call_export_patches,
        pgo_path_ro_off,
        gc_rodata,
    } = build_shared_rodata(
        decoded,
        module,
        &preliminary_layout,
        pgo_gen_path_nul.as_deref(),
        budget,
    )
    .map_err(|e| {
        if budget.check_deadline().is_err() {
            X64CompileError::Failed(e)
        } else {
            X64CompileError::AdmissionRejected(e)
        }
    })?;
    let mut ci_tables = ci_tables;
    for (ci_sig, ci_lay) in module.ci_sigs.iter().zip(&mut ci_tables) {
        if ci_sig.is_dynamic {
            ci_lay.dyn_table_desc_off = preliminary_layout.dyn_tables[&ci_sig.table].0;
            ci_lay.canon_sig = ci_sig.canon_sig;
        }
    }
    let mut layout = CtxLayout {
        store_context_restore: if preliminary_layout.is_store {
            opts.store_context_restore
        } else {
            StoreContextRestore::Inline
        },
        debug_info: opts.debug_info,
        consume_fuel: opts.consume_fuel && preliminary_layout.is_store,
        ci_tables,
        func_sig_ro_off: tables.func_sig_ro_off,
        func_addr_ro_off: tables.func_addr_ro_off,
        passive_data_table_off: tables.passive_data_table_off,
        ..preliminary_layout
    };
    if let (Some(ref mut gc_lay), Some(gc_ro)) = (layout.gc.as_mut(), gc_rodata) {
        let raw_max = if opts.gc_max_heap_bytes == 0 {
            module::DEFAULT_GC_MAX_HEAP_BYTES
        } else {
            opts.gc_max_heap_bytes
        };
        let raw_init = if opts.gc_initial_heap_bytes == 0 {
            module::DEFAULT_GC_INIT_HEAP_BYTES
        } else {
            opts.gc_initial_heap_bytes
        };
        let max_heap = raw_max.max(4096).saturating_add(4095) & !4095;
        let init_heap = raw_init.max(4096).saturating_add(4095) & !4095;
        gc_lay.max_heap_bytes = max_heap;
        gc_lay.init_heap_bytes = init_heap.min(max_heap);
        gc_lay.gc_elem_buf_bytes = gc_ro.gc_elem_buf_bytes;
        gc_lay.type_desc_ro_off = gc_ro.type_desc_ro_off;
        gc_lay.func_canon_ro_off = gc_ro.func_canon_ro_off;
        gc_lay.gc_elem_desc_ro_off = gc_ro.gc_elem_desc_ro_off;
        gc_lay.gc_root_globals_ro_off = gc_ro.gc_root_globals_ro_off;
        gc_lay.gc_root_globals_count = gc_ro.gc_root_globals_count;
        gc_lay.gc_root_inline_tables_ro_off = gc_ro.gc_root_inline_tables_ro_off;
        gc_lay.gc_root_inline_tables_count = gc_ro.gc_root_inline_tables_count;
        gc_lay.gc_root_dyn_tables_ro_off = gc_ro.gc_root_dyn_tables_ro_off;
        gc_lay.gc_root_dyn_tables_count = gc_ro.gc_root_dyn_tables_count;
        gc_lay.gc_root_exn_tags_ro_off = gc_ro.gc_root_exn_tags_ro_off;
        gc_lay.has_traced_exn_tags = gc_ro.has_traced_exn_tags;
        gc_lay.passive_gc_elem_offs = gc_ro.passive_gc_elem_offs;
    }
    if pgo_gen_path_nul.is_some() {
        let n_defs_u32 = u32::try_from(decoded.code.len()).map_err(|_| {
            X64CompileError::Failed("x64: defined function count exceeds u32".into())
        })?;
        let (payload_bytes, alloc_bytes) =
            crate::pgo::compute_pgo_v2_buffer_sizes(n_defs_u32, pgo_n_ci_sites, 0)
                .map_err(X64CompileError::AdmissionRejected)?;
        layout = layout
            .with_pgo_gen(
                payload_bytes,
                alloc_bytes,
                n_defs_u32,
                pgo_n_ci_sites,
                pgo_mod_hash_lo,
                pgo_path_ro_off,
            )
            .map_err(X64CompileError::AdmissionRejected)?;
    }

    if tiering {
        super::tiering::reserve_slots(module, opts, &mut layout, decoded.code.len())?;
    }

    // 4. Emit shared runtime helpers, import trampolines, and target entry points / exports.
    let n_imports = module.imports.len();
    let n_defs = decoded.code.len();
    if let Some(plan) = plan {
        plan.check_definitions(n_defs)
            .map_err(X64CompileError::Failed)?;
    }
    outline
        .check_definitions(n_defs)
        .map_err(X64CompileError::Failed)?;
    let mut seen = vec![false; n_defs];
    for &ordinal in defined_order {
        let Some(slot) = seen.get_mut(ordinal as usize) else {
            return Err(X64CompileError::Failed(format!(
                "layout ordinal {ordinal} exceeds defined function count {n_defs}"
            )));
        };
        if std::mem::replace(slot, true) {
            return Err(X64CompileError::Failed(format!(
                "duplicate layout ordinal {ordinal}"
            )));
        }
    }
    let data_order: Vec<usize> = defined_order
        .iter()
        .map(|&id| id as usize)
        .chain((0..n_defs).filter(|&id| !seen[id]))
        .collect();

    let store_ro_info = if opts.target == X64Target::StoreCdylib {
        Some(
            store_rt::build_store_rodata(&mut rodata, module, &layout, n_defs)
                .map_err(X64CompileError::Failed)?,
        )
    } else {
        None
    };
    // Keep the exact Store metadata blob next to the beginning of executable
    // text, after per-function lookup data. No Store descriptor schema changes.
    let late_store_metadata = if plan.is_some_and(|p| p.metadata_adjacent) {
        store_ro_info.as_ref().map(|info| {
            let offset = info.meta_ro_off as usize;
            debug_assert_eq!(rodata.len() - offset, info.meta_len as usize);
            rodata.split_off(offset)
        })
    } else {
        None
    };
    let export_asms = match opts.target {
        X64Target::Cdylib => emit_all_exports(module, &layout, &ro, &tables, opts.isa, opts.hooks)
            .map_err(X64CompileError::Failed)?,
        X64Target::StandaloneExec => vec![
            emit_standalone_entry(module, &layout, &ro, &tables, opts.isa, opts.hooks)
                .map_err(X64CompileError::Failed)?,
        ],
        X64Target::StoreCdylib => vec![
            store_rt::emit_store_get_desc(module, &layout, store_ro_info.as_ref().unwrap())
                .map_err(X64CompileError::Failed)?,
        ],
    };
    let mut helper_asms = match opts.target {
        X64Target::StoreCdylib => {
            store_rt::emit_store_helpers(module, &layout, &ro, &tables, opts.isa.has_avx512)
                .map_err(X64CompileError::Failed)?
        }
        X64Target::Cdylib | X64Target::StandaloneExec => {
            emit_all_helpers(module, &layout, &ro, &tables, opts.hooks)
                .map_err(X64CompileError::Failed)?
        }
    };
    if optimize_for_size && layout.is_store && module.uses_gc {
        helper_asms.push(
            store_rt::emit_store_gc_try_bump(opts.isa.has_avx2).map_err(X64CompileError::Failed)?,
        );
    }
    let first_outline_helper = helper_asms.len() as u32;
    let mut import_asms = Vec::new();
    let mut store_host_tramp_asms = Vec::new();
    let mut store_export_tramp_asms = Vec::new();
    match opts.target {
        X64Target::Cdylib | X64Target::StandaloneExec => {
            import_asms.reserve(module.imports.len());
            for k in 0..module.imports.len() {
                let imp = match opts.target {
                    X64Target::Cdylib => emit_import_trampoline(module, &layout, k),
                    X64Target::StandaloneExec => emit_standalone_import_trampoline(module, k),
                    X64Target::StoreCdylib => unreachable!(),
                }
                .map_err(X64CompileError::Failed)?;
                import_asms.push(imp);
            }
        }
        X64Target::StoreCdylib => {
            import_asms.reserve(n_imports);
            for index in 0..n_imports {
                import_asms.push(store_rt::emit_store_import_trampoline(index as u32));
            }
            let sro = store_ro_info.as_ref().unwrap();
            store_host_tramp_asms.reserve(sro.host_tramp_sigs.len());
            for (ps, rs) in &sro.host_tramp_sigs {
                store_host_tramp_asms.push(
                    store_rt::emit_store_host_trampoline(ps, rs)
                        .map_err(X64CompileError::Failed)?,
                );
            }
            store_export_tramp_asms.reserve(sro.export_tramp_sigs.len());
            for (ps, rs) in &sro.export_tramp_sigs {
                store_export_tramp_asms.push(
                    store_rt::emit_store_export_entry(ps, rs, &ro)
                        .map_err(X64CompileError::Failed)?,
                );
            }
        }
    }
    let runtime_code_bytes: usize = export_asms
        .iter()
        .chain(&helper_asms)
        .chain(&import_asms)
        .chain(&store_host_tramp_asms)
        .chain(&store_export_tramp_asms)
        .map(|a| a.code.len())
        .sum();
    budget
        .charge_code(runtime_code_bytes)
        .map_err(X64CompileError::Failed)?;
    budget.check_deadline().map_err(X64CompileError::Failed)?;
    let pgo_tables = layout.pgo_gen.is_some().then_some(tables);
    Ok(PreparedModule {
        layout,
        ro,
        pgo_n_ci_sites,
        first_outline_helper,
        pgo_tables,
        image: ImageSections {
            rodata,
            data_order,
            call_export_patches,
            store_ro_info,
            late_store_metadata,
            export_asms,
            helper_asms,
            import_asms,
            store_host_tramp_asms,
            store_export_tramp_asms,
        },
    })
}
