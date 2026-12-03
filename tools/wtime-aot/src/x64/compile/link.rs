//! Lay out code and data, resolve relocations, and emit the ELF image.

use super::prepare::ImageSections;
use super::{StartupBuild, X64CompileError, X64CompileOptions};
use crate::x64::asm::{Asm, Reloc, RelocTarget};
use crate::x64::dwarf::{DebugFnInput, DwarfArch, build_debug_line, plan_eh_frame};
use crate::x64::elf::{DebugSections, ElfExecLayout, ElfLayout, ExportDef};
use crate::x64::layout::{CtxLayout, align_up_checked};
use crate::x64::module::{
    CompileBudget, MAX_TOTAL_CODE_BYTES, MAX_TOTAL_RODATA_BYTES, X64Module, X64Target,
};
use crate::x64::object::{self, Relocation, Target};
use crate::x64::runtime::EXPORT_NAMES;
use crate::x64::{NativeOutlinePlan, NativeStartupFunctionRange, asm, gc_rt, inc_cache, store_rt};
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, Ordering};

struct LinkContext<'a> {
    tx_vaddr: u64,
    ro_vaddr: u64,
    guest_code_start_vaddr: u64,
    guest_code_end_vaddr: u64,
    guard_state_vaddr: Option<u64>,
    gc_safepoint_vaddr: Option<u64>,
    func_text_offs: &'a [u64],
    helper_text_offs: &'a [u64],
    store_metadata_vaddr: Option<u64>,
    object_relocs: Option<&'a Mutex<Vec<Relocation>>>,
}

fn patch_relocs_in_slice(
    slice: &mut [u8],
    slice_base_off: u64,
    item_text_off: u64,
    relocs: &[Reloc],
    local_rodata_off: Option<u64>,
    ctx: &LinkContext<'_>,
) -> Result<(), String> {
    let item_vaddr = ctx
        .tx_vaddr
        .checked_add(item_text_off)
        .ok_or("x64: item vaddr overflow")?;
    let rel_base = item_text_off
        .checked_sub(slice_base_off)
        .ok_or("x64: item offset precedes slice base")? as usize;
    let mut object_relocs = ctx
        .object_relocs
        .filter(|_| !relocs.is_empty())
        .map(|r| r.lock().unwrap_or_else(|e| e.into_inner()));
    for r in relocs {
        let target_vaddr: u64 = match r.target {
            RelocTarget::Func(fi) => {
                let off = *ctx
                    .func_text_offs
                    .get(fi as usize)
                    .ok_or_else(|| format!("x64: reloc Func({fi}) out of range"))?;
                ctx.tx_vaddr
                    .checked_add(off)
                    .ok_or("x64: Func target vaddr overflow")?
            }
            RelocTarget::Helper(hi) => {
                let off = *ctx
                    .helper_text_offs
                    .get(hi as usize)
                    .ok_or_else(|| format!("x64: reloc Helper({hi}) out of range"))?;
                ctx.tx_vaddr
                    .checked_add(off)
                    .ok_or("x64: Helper target vaddr overflow")?
            }
            RelocTarget::Rodata(off) => ctx
                .ro_vaddr
                .checked_add(u64::from(off))
                .ok_or("x64: Rodata target vaddr overflow")?,
            RelocTarget::LocalRodata(off) => {
                let base =
                    local_rodata_off.ok_or("x64: LocalRodata reloc without local rodata base")?;
                ctx.ro_vaddr
                    .checked_add(base)
                    .and_then(|v| v.checked_add(u64::from(off)))
                    .ok_or("x64: LocalRodata target vaddr overflow")?
            }
            RelocTarget::GuestCodeStart => ctx.guest_code_start_vaddr,
            RelocTarget::GuestCodeEnd => ctx.guest_code_end_vaddr,
            RelocTarget::StoreMetadata => ctx
                .store_metadata_vaddr
                .ok_or("Store metadata relocation outside Store module")?,
            RelocTarget::GuardState => ctx
                .guard_state_vaddr
                .ok_or("x64: GuardState reloc without guard-pages ET_DYN layout")?,
            RelocTarget::GcSafepointHeader => ctx
                .gc_safepoint_vaddr
                .ok_or("x64: GcSafepointHeader reloc without GC safepoint table")?,
        };
        let next_ip_vaddr = item_vaddr
            .checked_add(u64::from(r.next_ip_off))
            .ok_or("x64: reloc next_ip vaddr overflow")?;
        let rel = i128::from(target_vaddr) - i128::from(next_ip_vaddr);
        let rel32 = i32::try_from(rel)
            .map_err(|_| "x64: rel32 relocation out of 2 GiB range".to_string())?;
        let p = rel_base
            .checked_add(r.patch_off as usize)
            .ok_or("x64: reloc patch offset overflow")?;
        let end = p.checked_add(4).ok_or("x64: reloc patch end overflow")?;
        if end > slice.len() {
            return Err(format!(
                "x64: reloc patch extent {p}..{end} exceeds .text chunk len {}",
                slice.len()
            ));
        }
        if let Some(relocs) = &mut object_relocs {
            let target = match r.target {
                RelocTarget::Rodata(_)
                | RelocTarget::LocalRodata(_)
                | RelocTarget::GcSafepointHeader
                | RelocTarget::StoreMetadata => Some((Target::Rodata, ctx.ro_vaddr)),
                RelocTarget::GuardState => {
                    Some((Target::Guard, ctx.guard_state_vaddr.expect("guard state")))
                }
                RelocTarget::Func(_)
                | RelocTarget::Helper(_)
                | RelocTarget::GuestCodeStart
                | RelocTarget::GuestCodeEnd => None,
            };
            if let Some((target, base)) = target {
                // ELF adds S + A - P. The machine subtracts the next IP, which can
                // extend past the displacement when an immediate follows it.
                let offset = item_text_off + u64::from(r.patch_off);
                let addend = (target_vaddr - base) as i64 + i64::from(r.patch_off)
                    - i64::from(r.next_ip_off);
                relocs.push(Relocation {
                    offset,
                    target,
                    addend,
                });
            }
        }
        slice[p..end].copy_from_slice(&rel32.to_le_bytes());
    }
    Ok(())
}

fn patch_relocs(
    text: &mut [u8],
    item_text_off: u64,
    relocs: &[Reloc],
    local_rodata_off: Option<u64>,
    ctx: &LinkContext<'_>,
) -> Result<(), String> {
    patch_relocs_in_slice(text, 0, item_text_off, relocs, local_rodata_off, ctx)
}

// Jump and dispatch tables interpret their entries relative to the table start.
// Translate the already checked displacement to an ELF section-relative addend.
struct ObjectRodataReferences {
    relocations: Vec<Relocation>,
    ro_vaddr: u64,
    tx_vaddr: u64,
}

impl ObjectRodataReferences {
    fn add(&mut self, entry: usize, table: u64, displacement: i32) {
        let target = table as i64 + i64::from(displacement) - self.tx_vaddr as i64;
        let entry_va = self.ro_vaddr as i64 + entry as i64;
        self.relocations.push(Relocation {
            offset: entry as u64,
            target: Target::Text,
            addend: target + entry_va - table as i64,
        });
    }

    fn add_jump(&mut self, base: usize, local: &[u8], entry: u32, table: u32) {
        let entry = entry as usize;
        let displacement = i32::from_le_bytes(local[entry..entry + 4].try_into().unwrap());
        self.add(
            base + entry,
            self.ro_vaddr + base as u64 + u64::from(table),
            displacement,
        );
    }
}

impl ImageSections {
    #[allow(clippy::too_many_arguments)]
    pub(super) fn link(
        self,
        compiled: Vec<Option<Asm>>,
        link_cache: Option<std::sync::Arc<inc_cache::IncCacheData>>,
        layout: &CtxLayout,
        module: &X64Module,
        opts: &X64CompileOptions,
        defined_order: &[u32],
        outline: &NativeOutlinePlan,
        startup: Option<StartupBuild<'_>>,
        fn_wasm_body_offs: &[u32],
        budget: &CompileBudget,
        n_workers: usize,
        optimize_for_size: bool,
    ) -> Result<(Vec<u8>, usize, usize, usize), X64CompileError> {
        let Self {
            mut rodata,
            data_order,
            call_export_patches,
            store_ro_info,
            late_store_metadata,
            mut export_asms,
            helper_asms,
            mut import_asms,
            store_host_tramp_asms,
            store_export_tramp_asms,
        } = self;
        let n_defs = data_order.len();
        let n_imports = module.imports.len();
        let plan = startup.as_ref().and_then(|(plan, _)| *plan);
        let check_dl = || budget.check_deadline().map_err(X64CompileError::Failed);
        let mut def_asms: Vec<Asm> = if link_cache.is_some() {
            Vec::new()
        } else {
            let mut out = Vec::with_capacity(n_defs);
            for (bi, item) in compiled.into_iter().enumerate() {
                let asm = item.ok_or_else(|| {
                    X64CompileError::Failed(format!("x64: missing compiled body {bi}"))
                })?;
                out.push(asm);
            }
            out
        };

        // 6a. Precompute exact merged `.rodata` offsets for exports, imports, and every function's `local_rodata` (16-byte aligned).
        let mut planned_rodata_len = rodata.len();
        let mut reserve_local_ro_len = |len: usize| -> Result<u64, X64CompileError> {
            if len == 0 {
                return Ok(0);
            }
            let aligned =
                align_up_checked(planned_rodata_len, 16).map_err(X64CompileError::Failed)?;
            let next = aligned.checked_add(len).ok_or_else(|| {
                X64CompileError::Failed("x64: merged .rodata size overflow".into())
            })?;
            if next > MAX_TOTAL_RODATA_BYTES {
                return Err(X64CompileError::Failed(format!(
                    "x64: complete merged .rodata ({next} B) exceeds cap {MAX_TOTAL_RODATA_BYTES} B"
                )));
            }
            planned_rodata_len = next;
            Ok(aligned as u64)
        };
        let mut exp_local_rodata_offs: Vec<u64> = Vec::with_capacity(export_asms.len());
        for asm in &export_asms {
            exp_local_rodata_offs.push(reserve_local_ro_len(asm.local_rodata.len())?);
        }
        let mut helper_local_rodata_offs: Vec<u64> = Vec::with_capacity(helper_asms.len());
        for asm in &helper_asms {
            helper_local_rodata_offs.push(reserve_local_ro_len(asm.local_rodata.len())?);
        }
        let mut imp_local_rodata_offs: Vec<u64> = Vec::with_capacity(import_asms.len());
        for asm in &import_asms {
            imp_local_rodata_offs.push(reserve_local_ro_len(asm.local_rodata.len())?);
        }
        let mut store_host_local_rodata_offs: Vec<u64> =
            Vec::with_capacity(store_host_tramp_asms.len());
        for asm in &store_host_tramp_asms {
            store_host_local_rodata_offs.push(reserve_local_ro_len(asm.local_rodata.len())?);
        }
        let mut store_export_local_rodata_offs: Vec<u64> =
            Vec::with_capacity(store_export_tramp_asms.len());
        for asm in &store_export_tramp_asms {
            store_export_local_rodata_offs.push(reserve_local_ro_len(asm.local_rodata.len())?);
        }
        let mut fn_local_rodata_offs = vec![0u64; n_defs];
        for (pos, &bi) in data_order.iter().enumerate() {
            if (pos & 1023) == 1023 {
                check_dl()?;
            }
            let len = match &link_cache {
                Some(cache) => cache.funcs[bi].local_rodata.len(),
                None => def_asms[bi].local_rodata.len(),
            };
            fn_local_rodata_offs[bi] = reserve_local_ro_len(len)?;
        }
        // 6b. Precompute exact merged `.text` offsets (16-byte aligned per item) without copying
        //     bytes yet, in deterministic order: 1. exports / `_start`, 2. shared helpers,
        //     3. import trampolines, 4. defined functions.
        let mut planned_text_len = 0usize;
        let reserve_text_off =
            |planned: &mut usize, len: usize, compact: bool| -> Result<u64, X64CompileError> {
                let fn_align = if compact {
                    1
                } else if len >= 256 {
                    32
                } else {
                    16
                };
                let aligned =
                    align_up_checked(*planned, fn_align).map_err(X64CompileError::Failed)?;
                let next = aligned.checked_add(len).ok_or_else(|| {
                    X64CompileError::Failed("x64: merged .text size overflow".into())
                })?;
                if next > MAX_TOTAL_CODE_BYTES {
                    return Err(X64CompileError::Failed(format!(
                        "x64: complete merged .text ({next} B) exceeds cap {MAX_TOTAL_CODE_BYTES} B"
                    )));
                }
                *planned = next;
                Ok(aligned as u64)
            };

        let mut export_defs: Vec<ExportDef<'_>> = Vec::with_capacity(export_asms.len());
        let mut export_text_offs: Vec<u64> = Vec::with_capacity(export_asms.len());
        for (i, asm) in export_asms.iter().enumerate() {
            let off = reserve_text_off(&mut planned_text_len, asm.code.len(), optimize_for_size)?;
            export_text_offs.push(off);
            match opts.target {
                X64Target::Cdylib => {
                    export_defs.push(ExportDef {
                        name: EXPORT_NAMES[i],
                        text_off: off,
                        size: asm.code.len() as u64,
                    });
                }
                X64Target::StoreCdylib => {
                    export_defs.push(ExportDef {
                        name: store_rt::STORE_EXPORT_NAMES[i],
                        text_off: off,
                        size: asm.code.len() as u64,
                    });
                }
                X64Target::StandaloneExec => {}
            }
        }

        let mut helper_text_offs: Vec<u64> = Vec::with_capacity(helper_asms.len());
        for asm in &helper_asms {
            helper_text_offs.push(reserve_text_off(
                &mut planned_text_len,
                asm.code.len(),
                optimize_for_size,
            )?);
        }

        let mut func_text_offs: Vec<u64> = Vec::with_capacity(n_imports + n_defs);
        for asm in &import_asms {
            func_text_offs.push(reserve_text_off(
                &mut planned_text_len,
                asm.code.len(),
                optimize_for_size,
            )?);
        }
        let mut store_host_tramp_offs: Vec<u64> = Vec::with_capacity(store_host_tramp_asms.len());
        for asm in &store_host_tramp_asms {
            store_host_tramp_offs.push(reserve_text_off(
                &mut planned_text_len,
                asm.code.len(),
                optimize_for_size,
            )?);
        }
        let mut store_export_tramp_offs: Vec<u64> =
            Vec::with_capacity(store_export_tramp_asms.len());
        for asm in &store_export_tramp_asms {
            store_export_tramp_offs.push(reserve_text_off(
                &mut planned_text_len,
                asm.code.len(),
                optimize_for_size,
            )?);
        }
        let pgo_order = opts
            .effective_pgo_profile()
            .filter(|_| defined_order.is_empty())
            .map(|profile| profile.text_layout_order());
        let cold_tail_order: Option<Vec<usize>> = if pgo_order.is_none()
            && defined_order.is_empty()
            && !module.squid_cold_funcs.is_empty()
        {
            let mut ord = Vec::with_capacity(data_order.len());
            ord.extend(
                data_order
                    .iter()
                    .copied()
                    .filter(|&bi| !module.is_squid_cold(bi)),
            );
            ord.extend(
                data_order
                    .iter()
                    .copied()
                    .filter(|&bi| module.is_squid_cold(bi)),
            );
            Some(ord)
        } else {
            None
        };
        let text_order = pgo_order
            .as_deref()
            .or(cold_tail_order.as_deref())
            .unwrap_or(&data_order);
        let split_layout =
            plan.is_some() && def_asms.iter().any(|asm| asm.fragment_split().is_some());
        let promote = plan.is_some_and(|_| def_asms.iter().any(|asm| asm.layout_profiled));
        let promoted: Vec<usize> = if promote {
            text_order
                .iter()
                .copied()
                .filter(|&bi| def_asms[bi].layout_profiled)
                .chain(
                    text_order
                        .iter()
                        .copied()
                        .filter(|&bi| !def_asms[bi].layout_profiled),
                )
                .collect()
        } else {
            Vec::new()
        };
        let text_order = if promote {
            promoted.as_slice()
        } else {
            text_order
        };
        let prefix_end_len = planned_text_len;
        func_text_offs.resize(n_imports + n_defs, 0);
        let mut cold_offsets = if split_layout {
            vec![None; n_defs]
        } else {
            Vec::new()
        };
        for (pos, &bi) in text_order.iter().enumerate() {
            if (pos & 1023) == 1023 {
                check_dl()?;
            }
            let len = match &link_cache {
                Some(cache) => cache.funcs[bi].code.len(),
                None => def_asms[bi]
                    .fragment_split()
                    .map_or(def_asms[bi].code.len(), |split| split as usize),
            };
            if split_layout {
                planned_text_len =
                    align_up_checked(planned_text_len, 32).map_err(X64CompileError::Failed)?;
            }
            func_text_offs[n_imports + bi] = reserve_text_off(
                &mut planned_text_len,
                len,
                optimize_for_size
                    && !split_layout
                    && !opts
                        .effective_pgo_profile()
                        .is_some_and(|p| p.is_hot_func(bi)),
            )?;
        }
        if split_layout {
            for &bi in text_order {
                let asm = &mut def_asms[bi];
                let Some(split) = asm.fragment_split() else {
                    continue;
                };
                planned_text_len =
                    align_up_checked(planned_text_len, 32).map_err(X64CompileError::Failed)?;
                let cold = reserve_text_off(
                    &mut planned_text_len,
                    asm.code.len() - split as usize,
                    false,
                )?;
                cold_offsets[bi] = Some(cold);
                let advance = cold - func_text_offs[n_imports + bi];
                for sp in &mut asm.safepoints {
                    // A return PC exactly at the cut belongs to the preceding hot CALL.
                    if sp.code_off > split {
                        sp.code_off = u32::try_from(advance + u64::from(sp.code_off - split))
                            .map_err(|_| {
                                X64CompileError::Failed(
                                    "cold safepoint outside native image".into(),
                                )
                            })?;
                    }
                }
            }
        }
        let outlines_start = planned_text_len;
        let outline_text = if outline.is_empty() {
            Vec::new()
        } else {
            asm::outline::link_leaves(&mut def_asms, &mut helper_text_offs, planned_text_len)
                .map_err(X64CompileError::Failed)?
        };
        budget
            .charge_code(outline_text.len())
            .map_err(X64CompileError::Failed)?;
        planned_text_len += outline_text.len();

        let defs_start_off: usize = if n_defs > 0 {
            func_text_offs[n_imports + text_order[0]] as usize
        } else {
            planned_text_len
        };

        let safepoint_table = if module.uses_gc {
            let table = if let Some(ref cache_arc) = link_cache {
                let pools = &cache_arc.pools;
                gc_rt::build_safepoint_table_from_views(
                    n_defs,
                    |bi, out| {
                        for sp in cache_arc.funcs[bi].safepoints.as_slice(&pools.safepoints) {
                            out(gc_rt::SafepointView {
                                code_off: sp.code_off,
                                frame_caller_ret_off: sp.frame_caller_ret_off,
                                gc_slots: sp.gc_slots.as_slice(&pools.sp_slots),
                                ext_slots: sp.ext_slots.as_slice(&pools.sp_slots),
                                live_callee_mask: sp.live_callee_mask,
                                pushed_callee_mask: sp.pushed_callee_mask,
                            });
                        }
                    },
                    &func_text_offs,
                    n_imports,
                    defs_start_off,
                    opts.target == X64Target::StoreCdylib,
                )
            } else {
                gc_rt::build_safepoint_table(
                    &def_asms,
                    &func_text_offs,
                    n_imports,
                    defs_start_off,
                    opts.target == X64Target::StoreCdylib,
                )
            }
            .map_err(X64CompileError::Failed)?;
            Some(table)
        } else {
            None
        };
        let gc_safepoint_ro_off = safepoint_table
            .as_ref()
            .map(|table| reserve_local_ro_len(table.len()))
            .transpose()?;
        let late_store_meta_off = late_store_metadata
            .as_ref()
            .map(|bytes| reserve_local_ro_len(bytes.len()))
            .transpose()?;
        let store_metadata_offset = store_ro_info
            .as_ref()
            .map(|info| late_store_meta_off.unwrap_or(u64::from(info.meta_ro_off)));
        // 6b2. Plan optional DWARF `.eh_frame` (size must be known before ELF layout planning).
        let debug_fn_inputs: Vec<DebugFnInput<'_>> = if opts.debug_info {
            let mut inputs = Vec::with_capacity(n_defs);
            for bi in 0..n_defs {
                let (code_len, info) = match &link_cache {
                    Some(cache) => (
                        cache.funcs[bi].code.len() as u32,
                        cache.funcs[bi].debug_info.as_ref(),
                    ),
                    None => {
                        let a = &def_asms[bi];
                        let len = a.fragment_split().unwrap_or(a.code.len() as u32);
                        (len, a.debug_info.as_ref())
                    }
                };
                inputs.push(DebugFnInput {
                    wasm_func_idx: (n_imports + bi) as u32,
                    wasm_body_off: fn_wasm_body_offs.get(bi).copied().unwrap_or(1),
                    text_off: func_text_offs[n_imports + bi],
                    code_len,
                    info,
                });
            }
            inputs
        } else {
            Vec::new()
        };
        let planned_eh = if opts.debug_info {
            Some(
                plan_eh_frame(DwarfArch::X86_64, &debug_fn_inputs)
                    .map_err(X64CompileError::Failed)?,
            )
        } else {
            None
        };
        let planned_eh_len = planned_eh.as_ref().map_or(0, |p| p.len());

        // 6c. Plan ELF64 layout (shared object or static executable).
        enum PlannedElf {
            So(ElfLayout),
            Exec(ElfExecLayout),
        }
        let (planned_elf, ro_vaddr, tx_vaddr, eh_vaddr) = match opts.target {
            X64Target::Cdylib => {
                let lay = ElfLayout::plan_with_eh_frame(
                    &EXPORT_NAMES,
                    planned_rodata_len,
                    planned_eh_len,
                )
                .map_err(X64CompileError::Failed)?;
                let (rv, tv, ev) = (
                    lay.rodata_vaddr as u64,
                    lay.text_vaddr as u64,
                    lay.eh_frame_vaddr as u64,
                );
                (PlannedElf::So(lay), rv, tv, ev)
            }
            X64Target::StoreCdylib => {
                let lay = ElfLayout::plan_with_eh_frame(
                    &store_rt::STORE_EXPORT_NAMES,
                    planned_rodata_len,
                    planned_eh_len,
                )
                .map_err(X64CompileError::Failed)?;
                let (rv, tv, ev) = (
                    lay.rodata_vaddr as u64,
                    lay.text_vaddr as u64,
                    lay.eh_frame_vaddr as u64,
                );
                (PlannedElf::So(lay), rv, tv, ev)
            }
            X64Target::StandaloneExec => {
                let lay = ElfExecLayout::plan_with_eh_frame(planned_rodata_len, planned_eh_len)
                    .map_err(X64CompileError::Failed)?;
                let (rv, tv, ev) = (
                    lay.rodata_vaddr as u64,
                    lay.text_vaddr as u64,
                    lay.eh_frame_vaddr as u64,
                );
                (PlannedElf::Exec(lay), rv, tv, ev)
            }
        };
        let finalized_debug: Option<(Vec<u8>, Vec<u8>)> = if let Some(peh) = planned_eh {
            let eh = peh
                .finalize(eh_vaddr, tx_vaddr)
                .map_err(X64CompileError::Failed)?;
            let dl = build_debug_line(DwarfArch::X86_64, tx_vaddr, &debug_fn_inputs)
                .map_err(X64CompileError::Failed)?;
            Some((eh, dl))
        } else {
            None
        };
        drop(debug_fn_inputs);
        let mut object_ro_refs = opts.object_prefix.as_ref().map(|_| ObjectRodataReferences {
            relocations: Vec::new(),
            ro_vaddr,
            tx_vaddr,
        });
        let object_text_refs = opts.object_prefix.as_ref().map(|_| Mutex::new(Vec::new()));

        // 6d. Append `local_rodata` for exports, imports, and defined functions (patching jump tables).
        rodata.reserve_exact(planned_rodata_len.saturating_sub(rodata.len()));
        for (i, asm) in export_asms.iter_mut().enumerate() {
            if !asm.local_rodata.is_empty() {
                let target_off = exp_local_rodata_offs[i] as usize;
                rodata.resize(target_off, 0);
                rodata.extend_from_slice(&asm.local_rodata);
            }
        }
        for (i, asm) in helper_asms.iter().enumerate() {
            if !asm.local_rodata.is_empty() {
                let target_off = helper_local_rodata_offs[i] as usize;
                rodata.resize(target_off, 0);
                rodata.extend_from_slice(&asm.local_rodata);
            }
        }
        for (k, asm) in import_asms.iter_mut().enumerate() {
            if !asm.local_rodata.is_empty() {
                let target_off = imp_local_rodata_offs[k] as usize;
                rodata.resize(target_off, 0);
                rodata.extend_from_slice(&asm.local_rodata);
            }
        }
        for (k, asm) in store_host_tramp_asms.iter().enumerate() {
            if !asm.local_rodata.is_empty() {
                let target_off = store_host_local_rodata_offs[k] as usize;
                rodata.resize(target_off, 0);
                rodata.extend_from_slice(&asm.local_rodata);
            }
        }
        for (k, asm) in store_export_tramp_asms.iter().enumerate() {
            if !asm.local_rodata.is_empty() {
                let target_off = store_export_local_rodata_offs[k] as usize;
                rodata.resize(target_off, 0);
                rodata.extend_from_slice(&asm.local_rodata);
            }
        }
        if let Some(ref cache_arc) = link_cache {
            let backing = cache_arc.backing.as_deref().map(Vec::as_slice);
            let jt_pool = &cache_arc.pools.jt_entries;
            for (pos, &bi) in data_order.iter().enumerate() {
                let cf = &cache_arc.funcs[bi];
                if (pos & 1023) == 1023 {
                    check_dl()?;
                }
                if !cf.local_rodata.is_empty() {
                    let target_off = fn_local_rodata_offs[bi] as usize;
                    debug_assert!(target_off >= rodata.len());
                    rodata.resize(target_off, 0);
                    rodata.extend_from_slice(cf.local_rodata.as_slice(backing));
                    let jts = cf.jt_entries.as_slice(jt_pool);
                    if !jts.is_empty() {
                        let fn_vaddr = tx_vaddr
                            .checked_add(func_text_offs[n_imports + bi])
                            .ok_or_else(|| {
                                X64CompileError::Failed("x64: fn_vaddr overflow".into())
                            })?;
                        let lro_vaddr =
                            ro_vaddr
                                .checked_add(fn_local_rodata_offs[bi])
                                .ok_or_else(|| {
                                    X64CompileError::Failed(
                                        "x64: local_rodata vaddr overflow".into(),
                                    )
                                })?;
                        Asm::patch_cached_jump_tables_in_slice(
                            &mut rodata[target_off..],
                            jts,
                            fn_vaddr,
                            lro_vaddr,
                        )
                        .map_err(X64CompileError::Failed)?;
                        if let Some(refs) = &mut object_ro_refs {
                            for &(entry, table, _) in jts {
                                refs.add_jump(target_off, &rodata[target_off..], entry, table);
                            }
                        }
                    }
                }
            }
        } else {
            for (pos, &bi) in data_order.iter().enumerate() {
                let asm = &mut def_asms[bi];
                if (pos & 1023) == 1023 {
                    check_dl()?;
                }
                if !asm.local_rodata.is_empty() {
                    let fn_vaddr = tx_vaddr
                        .checked_add(func_text_offs[n_imports + bi])
                        .ok_or_else(|| X64CompileError::Failed("x64: fn_vaddr overflow".into()))?;
                    let lro_vaddr =
                        ro_vaddr
                            .checked_add(fn_local_rodata_offs[bi])
                            .ok_or_else(|| {
                                X64CompileError::Failed("x64: local_rodata vaddr overflow".into())
                            })?;
                    asm.patch_jump_tables(
                        fn_vaddr,
                        lro_vaddr,
                        cold_offsets
                            .get(bi)
                            .copied()
                            .flatten()
                            .map(|off| tx_vaddr + off),
                    )
                    .map_err(X64CompileError::Failed)?;
                    let target_off = fn_local_rodata_offs[bi] as usize;
                    if let Some(refs) = &mut object_ro_refs {
                        for jump in &asm.jt_patches {
                            refs.add_jump(
                                target_off,
                                &asm.local_rodata,
                                jump.rodata_off,
                                jump.table_rodata_off,
                            );
                        }
                    }
                    debug_assert!(target_off >= rodata.len());
                    rodata.resize(target_off, 0);
                    rodata.extend_from_slice(&asm.local_rodata);
                }
            }
        }
        if let (Some(sp_off), Some(table)) = (gc_safepoint_ro_off, safepoint_table) {
            rodata.resize(sp_off as usize, 0);
            rodata.extend_from_slice(&table);
        }
        if let (Some(metadata), Some(offset)) = (late_store_metadata, late_store_meta_off) {
            rodata.resize(offset as usize, 0);
            rodata.extend_from_slice(&metadata);
        }
        debug_assert_eq!(rodata.len(), planned_rodata_len);

        // 6e. Patch `call_indirect` dispatch tables (`target_vaddr - table_base_vaddr`).
        for (ci_sig, ci_lay) in module.ci_sigs.iter().zip(&layout.ci_tables) {
            if ci_lay.dyn_table_desc_off >= 0 || ci_lay.span == 0 {
                continue;
            }
            let table_base_vaddr = ro_vaddr
                .checked_add(u64::from(ci_lay.rodata_off))
                .ok_or_else(|| X64CompileError::Failed("x64: ci table vaddr overflow".into()))?;
            for &(slot, fi) in &ci_sig.targets {
                let rel_slot = slot
                    .checked_sub(ci_lay.min_slot)
                    .ok_or_else(|| X64CompileError::Failed("x64: ci slot underflow".into()))?;
                let entry_off = (ci_lay.rodata_off as usize)
                    .checked_add((rel_slot as usize) * 4)
                    .ok_or_else(|| {
                        X64CompileError::Failed("x64: ci entry offset overflow".into())
                    })?;
                let target_off = *func_text_offs.get(fi as usize).ok_or_else(|| {
                    X64CompileError::Failed(format!("x64: ci target func {fi} out of range"))
                })?;
                let target_vaddr = tx_vaddr.checked_add(target_off).ok_or_else(|| {
                    X64CompileError::Failed("x64: ci target vaddr overflow".into())
                })?;
                let disp = i32::try_from(i128::from(target_vaddr) - i128::from(table_base_vaddr))
                    .map_err(|_| {
                    X64CompileError::Failed("x64: ci target rel32 overflow".into())
                })?;
                debug_assert_ne!(
                    disp, 0,
                    "call_indirect target disp cannot collide with 0 sentinel"
                );
                rodata[entry_off..entry_off + 4].copy_from_slice(&disp.to_le_bytes());
                if let Some(refs) = &mut object_ro_refs {
                    refs.add(entry_off, table_base_vaddr, disp);
                }
            }
        }
        // 6e2. Patch dynamic `call_indirect` / `call_ref` function address table (`target_vaddr - func_addr_base_vaddr`).
        if !layout.is_store && (module.uses_dyn_ci || module.uses_call_ref) {
            let base_va = ro_vaddr
                .checked_add(u64::from(layout.func_addr_ro_off))
                .ok_or_else(|| X64CompileError::Failed("x64: func_addr vaddr overflow".into()))?;
            for (fi, &target_off) in func_text_offs.iter().enumerate() {
                let target_va = tx_vaddr.checked_add(target_off).ok_or_else(|| {
                    X64CompileError::Failed("x64: func_addr target vaddr overflow".into())
                })?;
                let disp = i32::try_from(i128::from(target_va) - i128::from(base_va))
                    .map_err(|_| X64CompileError::Failed("x64: func_addr rel32 overflow".into()))?;
                let pos = (layout.func_addr_ro_off as usize) + fi * 4;
                rodata[pos..pos + 4].copy_from_slice(&disp.to_le_bytes());
                if let Some(refs) = &mut object_ro_refs {
                    refs.add(pos, base_va, disp);
                }
            }
        }
        // 6e3. Patch `StoreCdylib` defined-function, host-trampoline, and export-trampoline rel32 tables.
        if let Some(ref sro) = store_ro_info {
            let mut patch_rel32_table = |ro_off: u32,
                                         text_offs: &[u64]|
             -> Result<(), X64CompileError> {
                let base_va = ro_vaddr.checked_add(u64::from(ro_off)).ok_or_else(|| {
                    X64CompileError::Failed("x64: store table vaddr overflow".into())
                })?;
                for (i, &t_off) in text_offs.iter().enumerate() {
                    let target_va = tx_vaddr.checked_add(t_off).ok_or_else(|| {
                        X64CompileError::Failed("x64: store target vaddr overflow".into())
                    })?;
                    let disp = i32::try_from(i128::from(target_va) - i128::from(base_va)).map_err(
                        |_| X64CompileError::Failed("x64: store table rel32 overflow".into()),
                    )?;
                    let pos = (ro_off as usize) + i * 4;
                    rodata[pos..pos + 4].copy_from_slice(&disp.to_le_bytes());
                }
                Ok(())
            };
            patch_rel32_table(sro.def_fn_rel_ro_off, &func_text_offs[n_imports..])?;
            patch_rel32_table(sro.host_tramp_rel_ro_off, &store_host_tramp_offs)?;
            patch_rel32_table(sro.export_tramp_rel_ro_off, &store_export_tramp_offs)?;
        }

        // 6f. Patch `call_export_table` function displacements (`target_vaddr - table_base_vaddr`).
        for p in &call_export_patches {
            let table_base_vaddr = ro_vaddr
                .checked_add(u64::from(p.table_rodata_off))
                .ok_or_else(|| {
                    X64CompileError::Failed("x64: export table vaddr overflow".into())
                })?;
            let target_off = *func_text_offs.get(p.func_idx).ok_or_else(|| {
                X64CompileError::Failed(format!(
                    "x64: export target func {} out of range",
                    p.func_idx
                ))
            })?;
            let target_vaddr = tx_vaddr.checked_add(target_off).ok_or_else(|| {
                X64CompileError::Failed("x64: export target vaddr overflow".into())
            })?;
            let disp = i32::try_from(i128::from(target_vaddr) - i128::from(table_base_vaddr))
                .map_err(|_| X64CompileError::Failed("x64: export target rel32 overflow".into()))?;
            let off = p.entry_fn_rel_off as usize;
            rodata[off..off + 4].copy_from_slice(&disp.to_le_bytes());
            if let Some(refs) = &mut object_ro_refs {
                refs.add(off, table_base_vaddr, disp);
            }
        }

        // 6g. Allocate the final ELF64 image up front (writing all headers, `.rodata`, and section
        //     tables once) and fused single-pass emit `.text` + INT3 (0xcc) padding + relocations
        //     directly into `&mut img[text_off..text_off + planned_text_len]` (zero extra `.text`
        //     allocation or full-section copy!).
        let guest_code_start_vaddr = tx_vaddr
            .checked_add(defs_start_off as u64)
            .ok_or_else(|| X64CompileError::Failed("x64: guest_code_start overflow".into()))?;
        let guest_code_end_vaddr = tx_vaddr
            .checked_add(planned_text_len as u64)
            .ok_or_else(|| X64CompileError::Failed("x64: guest_code_end overflow".into()))?;
        let guard_state_vaddr = match &planned_elf {
            PlannedElf::So(lay) if layout.use_guard_pages => Some(
                lay.guard_state_vaddr_for(planned_text_len)
                    .map_err(X64CompileError::Failed)? as u64,
            ),
            _ => None,
        };
        let rodata_len = rodata.len();
        let text_len = planned_text_len;
        let debug_sections = finalized_debug.as_ref().map(|(eh, dl)| DebugSections {
            eh_frame: eh.as_slice(),
            debug_line: dl.as_slice(),
        });
        let (mut img, text_off) = if opts.object_prefix.is_some() {
            (vec![0; text_len], 0)
        } else {
            match planned_elf {
                PlannedElf::So(lay) => lay.prepare_image_with_guard_pages_and_debug(
                    &rodata,
                    planned_text_len,
                    &export_defs,
                    layout.use_guard_pages,
                    debug_sections,
                ),
                PlannedElf::Exec(lay) => lay.prepare_image_with_debug(
                    &rodata,
                    planned_text_len,
                    export_text_offs[0],
                    debug_sections,
                ),
            }
            .map_err(X64CompileError::Failed)?
        };
        let object_rodata = object_ro_refs.is_some().then_some(rodata);
        let text: &mut [u8] = &mut img[text_off..text_off + planned_text_len];
        let gc_safepoint_vaddr = gc_safepoint_ro_off
            .map(|off| {
                ro_vaddr.checked_add(off).ok_or_else(|| {
                    X64CompileError::Failed("x64: gc_safepoint vaddr overflow".into())
                })
            })
            .transpose()?;
        let link_ctx = LinkContext {
            tx_vaddr,
            ro_vaddr,
            guest_code_start_vaddr,
            guest_code_end_vaddr,
            guard_state_vaddr,
            gc_safepoint_vaddr,
            func_text_offs: &func_text_offs,
            helper_text_offs: &helper_text_offs,
            store_metadata_vaddr: store_metadata_offset.map(|off| ro_vaddr + off),
            object_relocs: object_text_refs.as_ref(),
        };
        let (prefix_slice, defs_slice) = text.split_at_mut(defs_start_off);
        {
            let mut cursor = 0usize;
            for (i, asm) in export_asms.iter().enumerate() {
                let off = export_text_offs[i] as usize;
                prefix_slice[cursor..off].fill(0xcc);
                prefix_slice[off..off + asm.code.len()].copy_from_slice(&asm.code);
                cursor = off + asm.code.len();
                let lro = (!asm.local_rodata.is_empty()).then_some(exp_local_rodata_offs[i]);
                patch_relocs(
                    prefix_slice,
                    export_text_offs[i],
                    &asm.relocs,
                    lro,
                    &link_ctx,
                )
                .map_err(X64CompileError::Failed)?;
            }
            for (i, asm) in helper_asms.iter().enumerate() {
                let off = helper_text_offs[i] as usize;
                prefix_slice[cursor..off].fill(0xcc);
                prefix_slice[off..off + asm.code.len()].copy_from_slice(&asm.code);
                cursor = off + asm.code.len();
                let lro = (!asm.local_rodata.is_empty()).then_some(helper_local_rodata_offs[i]);
                patch_relocs(
                    prefix_slice,
                    helper_text_offs[i],
                    &asm.relocs,
                    lro,
                    &link_ctx,
                )
                .map_err(X64CompileError::Failed)?;
            }
            for (k, asm) in import_asms.iter().enumerate() {
                let off = func_text_offs[k] as usize;
                prefix_slice[cursor..off].fill(0xcc);
                prefix_slice[off..off + asm.code.len()].copy_from_slice(&asm.code);
                cursor = off + asm.code.len();
                let lro = (!asm.local_rodata.is_empty()).then_some(imp_local_rodata_offs[k]);
                patch_relocs(prefix_slice, func_text_offs[k], &asm.relocs, lro, &link_ctx)
                    .map_err(X64CompileError::Failed)?;
            }
            for (k, asm) in store_host_tramp_asms.iter().enumerate() {
                let off = store_host_tramp_offs[k] as usize;
                prefix_slice[cursor..off].fill(0xcc);
                prefix_slice[off..off + asm.code.len()].copy_from_slice(&asm.code);
                cursor = off + asm.code.len();
                let lro = (!asm.local_rodata.is_empty()).then_some(store_host_local_rodata_offs[k]);
                patch_relocs(
                    prefix_slice,
                    store_host_tramp_offs[k],
                    &asm.relocs,
                    lro,
                    &link_ctx,
                )
                .map_err(X64CompileError::Failed)?;
            }
            for (k, asm) in store_export_tramp_asms.iter().enumerate() {
                let off = store_export_tramp_offs[k] as usize;
                prefix_slice[cursor..off].fill(0xcc);
                prefix_slice[off..off + asm.code.len()].copy_from_slice(&asm.code);
                cursor = off + asm.code.len();
                let lro =
                    (!asm.local_rodata.is_empty()).then_some(store_export_local_rodata_offs[k]);
                patch_relocs(
                    prefix_slice,
                    store_export_tramp_offs[k],
                    &asm.relocs,
                    lro,
                    &link_ctx,
                )
                .map_err(X64CompileError::Failed)?;
            }
            debug_assert_eq!(cursor, prefix_end_len);
            prefix_slice[cursor..defs_start_off].fill(0xcc);
        }

        if split_layout {
            defs_slice.fill(0xcc);
            // Place and relocate each fragment with the same typed relocation path used by
            // unsplit functions. Every original function still has one callable entry.
            let defs_base = defs_start_off as u64;

            for (bi, asm) in def_asms.iter().enumerate() {
                let hot_base = func_text_offs[n_imports + bi];
                let lro = (!asm.local_rodata.is_empty()).then_some(fn_local_rodata_offs[bi]);
                let split = asm.fragment_split().unwrap_or(asm.pos());
                let cold_base = cold_offsets[bi];
                let place = |off: u32| -> u64 {
                    if let Some(cold) = cold_base
                        && off >= split
                    {
                        cold + u64::from(off - split)
                    } else {
                        hot_base + u64::from(off)
                    }
                };
                let mut write_fragment = |origin: u32, end: u32, base: u64| -> Result<(), String> {
                    let out = (base - defs_base) as usize;
                    let len = (end - origin) as usize;
                    defs_slice[out..out + len]
                        .copy_from_slice(&asm.code[origin as usize..end as usize]);
                    for r in asm
                        .relocs
                        .iter()
                        .filter(|r| (origin..end).contains(&r.patch_off))
                    {
                        let shifted = Reloc {
                            patch_off: r.patch_off - origin,
                            next_ip_off: r.next_ip_off - origin,
                            target: r.target,
                        };
                        patch_relocs_in_slice(
                            defs_slice,
                            defs_base,
                            base,
                            &[shifted],
                            lro,
                            &link_ctx,
                        )?;
                    }
                    Ok(())
                };
                write_fragment(0, split, hot_base).map_err(X64CompileError::Failed)?;
                if let Some(cold) = cold_base {
                    write_fragment(split, asm.pos(), cold).map_err(X64CompileError::Failed)?;
                }
                for patch in &asm.fragment_patches {
                    let start = place(patch.patch_off);
                    // The next IP shares the source fragment even when it is exactly the cut.
                    let next = start + u64::from(patch.next_ip_off - patch.patch_off);
                    let target = place(patch.target_off);
                    let delta =
                        i32::try_from(i128::from(target) - i128::from(next)).map_err(|_| {
                            X64CompileError::Failed("cross-fragment branch out of range".into())
                        })?;
                    let out = (start - defs_base) as usize;
                    defs_slice[out..out + 4].copy_from_slice(&delta.to_le_bytes());
                }
            }
        } else if n_defs > 0 {
            let link_cache_ref = link_cache.as_deref();
            let def_asms_ref = def_asms.as_slice();
            let fn_local_rodata_ref = fn_local_rodata_offs.as_slice();
            let text_order_ref = text_order;
            let link_ctx_ref = &link_ctx;
            let budget_ref = budget;
            let write_and_patch_range = |start_pos: usize,
                                         end_pos: usize,
                                         chunk_base_off: u64,
                                         chunk: &mut [u8]|
             -> Result<(), String> {
                if let Some(cache_arc) = link_cache_ref {
                    let backing = cache_arc.backing.as_deref().map(Vec::as_slice);
                    let relocs_pool = &cache_arc.pools.relocs;
                    for pos in start_pos..end_pos {
                        let bi = text_order_ref[pos];
                        let lro_off = fn_local_rodata_ref[bi];
                        if (pos & 1023) == 1023 {
                            budget_ref.check_deadline()?;
                        }
                        let cf = &cache_arc.funcs[bi];
                        let fn_off = link_ctx_ref.func_text_offs[n_imports + bi];
                        let local_off = (fn_off - chunk_base_off) as usize;
                        let code = cf.code.as_slice(backing);
                        let code_end = local_off + code.len();
                        chunk[local_off..code_end].copy_from_slice(code);
                        let next_off = if pos + 1 < end_pos {
                            let next_bi = text_order_ref[pos + 1];
                            (link_ctx_ref.func_text_offs[n_imports + next_bi] - chunk_base_off)
                                as usize
                        } else {
                            chunk.len()
                        };
                        if next_off > code_end {
                            chunk[code_end..next_off].fill(0xcc);
                        }
                        let lro = (!cf.local_rodata.is_empty()).then_some(lro_off);
                        patch_relocs_in_slice(
                            chunk,
                            chunk_base_off,
                            fn_off,
                            cf.relocs.as_slice(relocs_pool),
                            lro,
                            link_ctx_ref,
                        )?;
                    }
                } else {
                    for pos in start_pos..end_pos {
                        let bi = text_order_ref[pos];
                        let lro_off = fn_local_rodata_ref[bi];
                        if (pos & 1023) == 1023 {
                            budget_ref.check_deadline()?;
                        }
                        let asm = &def_asms_ref[bi];
                        let fn_off = link_ctx_ref.func_text_offs[n_imports + bi];
                        let local_off = (fn_off - chunk_base_off) as usize;
                        let code_end = local_off + asm.code.len();
                        chunk[local_off..code_end].copy_from_slice(&asm.code);
                        let next_off = if pos + 1 < end_pos {
                            let next_bi = text_order_ref[pos + 1];
                            (link_ctx_ref.func_text_offs[n_imports + next_bi] - chunk_base_off)
                                as usize
                        } else {
                            chunk.len()
                        };
                        if next_off > code_end {
                            chunk[code_end..next_off].fill(0xcc);
                        }
                        let lro = (!asm.local_rodata.is_empty()).then_some(lro_off);
                        patch_relocs_in_slice(
                            chunk,
                            chunk_base_off,
                            fn_off,
                            &asm.relocs,
                            lro,
                            link_ctx_ref,
                        )?;
                    }
                }
                Ok(())
            };

            let link_workers = if n_defs >= 64 && defs_slice.len() >= (64 << 10) {
                n_workers.min(8).min(n_defs)
            } else {
                1
            };
            if link_workers <= 1 {
                write_and_patch_range(0, n_defs, defs_start_off as u64, defs_slice)
                    .map_err(X64CompileError::Failed)?;
            } else {
                // Partition `0..n_defs` by byte volume into `<= link_workers` disjoint slices.
                let total_def_bytes = defs_slice.len();
                let target_bytes = total_def_bytes.div_ceil(link_workers);
                let mut ranges: [(usize, usize); 8] = [(0, 0); 8];
                let mut n_ranges = 0usize;
                let mut cur_pos = 0usize;
                let mut cur_byte = defs_start_off as u64;
                while cur_pos < n_defs {
                    let start_pos = cur_pos;
                    if n_ranges + 1 == link_workers {
                        cur_pos = n_defs;
                    } else {
                        let goal = cur_byte + target_bytes as u64;
                        while cur_pos < n_defs
                            && func_text_offs[n_imports + text_order[cur_pos]] < goal
                        {
                            cur_pos += 1;
                        }
                        if cur_pos == start_pos {
                            cur_pos += 1;
                        }
                    }
                    ranges[n_ranges] = (start_pos, cur_pos);
                    n_ranges += 1;
                    if cur_pos < n_defs {
                        cur_byte = func_text_offs[n_imports + text_order[cur_pos]];
                    }
                }

                let first_err: Mutex<Option<(usize, String)>> = Mutex::new(None);
                let failed = AtomicBool::new(false);
                let mut unspawned: [Option<(usize, usize)>; 8] = [None; 8];
                let mut n_unspawned = 0usize;
                std::thread::scope(|s| {
                    let mut rem = &mut *defs_slice;
                    let mut cur_base = defs_start_off as u64;
                    for &(start_bi, end_bi) in &ranges[..n_ranges] {
                        let next_base = if end_bi < n_defs {
                            func_text_offs[n_imports + text_order[end_bi]]
                        } else {
                            planned_text_len as u64
                        };
                        let chunk_len = (next_base - cur_base) as usize;
                        let (chunk, rest) = rem.split_at_mut(chunk_len);
                        let base_off = cur_base;
                        rem = rest;
                        cur_base = next_base;
                        let first_err_ref = &first_err;
                        let failed_ref = &failed;
                        let mut task = move || {
                            if failed_ref.load(Ordering::Acquire) {
                                return;
                            }
                            if let Err(e) = write_and_patch_range(start_bi, end_bi, base_off, chunk)
                            {
                                failed_ref.store(true, Ordering::Release);
                                let mut g = first_err_ref.lock().unwrap_or_else(|x| x.into_inner());
                                if g.as_ref().is_none_or(|(prev, _)| start_bi < *prev) {
                                    *g = Some((start_bi, e));
                                }
                            }
                        };
                        if end_bi == n_defs {
                            task();
                        } else if std::thread::Builder::new().spawn_scoped(s, task).is_err() {
                            unspawned[n_unspawned] = Some((start_bi, end_bi));
                            n_unspawned += 1;
                        }
                    }
                });
                for &(start_bi, end_bi) in unspawned[..n_unspawned].iter().flatten() {
                    if failed.load(Ordering::Acquire) {
                        break;
                    }
                    let base_off = func_text_offs[n_imports + text_order[start_bi]];
                    let end_off = if end_bi < n_defs {
                        func_text_offs[n_imports + text_order[end_bi]]
                    } else {
                        planned_text_len as u64
                    };
                    let s0 = (base_off as usize) - defs_start_off;
                    let s1 = (end_off as usize) - defs_start_off;
                    if let Err(e) =
                        write_and_patch_range(start_bi, end_bi, base_off, &mut defs_slice[s0..s1])
                    {
                        failed.store(true, Ordering::Release);
                        let mut g = first_err.lock().unwrap_or_else(|x| x.into_inner());
                        if g.as_ref().is_none_or(|(prev, _)| start_bi < *prev) {
                            *g = Some((start_bi, e));
                        }
                    }
                }
                if let Some((_, err)) = first_err.into_inner().unwrap_or_else(|g| g.into_inner()) {
                    return Err(X64CompileError::Failed(err));
                }
            }
        }
        check_dl()?;

        text[outlines_start..].copy_from_slice(&outline_text);
        if let Some((_, map)) = startup {
            let meta = store_ro_info.as_ref().ok_or_else(|| {
                X64CompileError::Failed("missing Store metadata for startup receipt".into())
            })?;
            let at = (ro_vaddr + store_metadata_offset.expect("Store metadata")) as usize;
            map.store_metadata = at..at + meta.meta_len as usize;
            map.functions.reserve(n_defs);
            for (bi, asm) in def_asms.iter().enumerate() {
                let entry = (tx_vaddr + func_text_offs[n_imports + bi]) as usize;
                let split = asm.fragment_split().unwrap_or(asm.pos());
                let cold = cold_offsets.get(bi).copied().flatten().map(|off| {
                    let base = (tx_vaddr + off) as usize;
                    base..base + (asm.pos() - split) as usize
                });
                let local = (ro_vaddr + fn_local_rodata_offs[bi]) as usize;
                let blocks = asm
                    .block_range_offsets()
                    .map_err(X64CompileError::Failed)?
                    .into_iter()
                    .map(|r| {
                        if let Some(cold) = &cold
                            && r.start >= split
                        {
                            cold.start + (r.start - split) as usize
                                ..cold.start + (r.end - split) as usize
                        } else {
                            entry + r.start as usize..entry + r.end as usize
                        }
                    })
                    .collect();
                map.functions.push(NativeStartupFunctionRange {
                    defined_ordinal: bi as u32,
                    entry: entry..entry + split as usize,
                    cold,
                    local_rodata: (!asm.local_rodata.is_empty())
                        .then_some(local..local + asm.local_rodata.len()),
                    blocks,
                });
            }
        }
        if let Some(prefix) = &opts.object_prefix {
            let text_relocs = object_text_refs
                .unwrap()
                .into_inner()
                .unwrap_or_else(|e| e.into_inner());
            img = object::emit(
                prefix,
                text,
                &object_rodata.unwrap(),
                layout.use_guard_pages,
                &export_defs,
                text_relocs,
                object_ro_refs.unwrap().relocations,
            )
            .map_err(X64CompileError::Failed)?;
        }
        Ok((img, text_len, text_len - defs_start_off, rodata_len))
    }
}
