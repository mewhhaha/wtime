//! Generational copying collection, root tracing, and Wasm stack walking.

use super::safepoints::{SafepointPcCacheEntry, lookup_safepoint_cached};
use super::{
    CARD_BYTES, CARD_SHIFT, HostRootSlot, NURSERY_RESERVE_BYTES, SEMI_SPACE_RESERVE_BYTES,
    SPACE_START_PAD, StoreExnBox, page_extent,
};

use crate::abi::{GcStackChainNode, StoreState, decode_host_extern_slot};
use crate::config::RegisteredCodeRange;
use crate::error::GcHeapOutOfMemory;
use crate::store::StoreInner;
use crate::types::{CanonComposite, CanonTypeInfo};

use std::any::Any;
use std::collections::HashSet;
use std::sync::Arc;

use wtime_aot::x64::module::{
    GC_HDR_KIND_ARRAY, GC_HDR_KIND_INTERNAL_EXTERN, GC_HDR_KIND_STRUCT, GcStorageKind,
};

struct Collector<'a> {
    infos: &'a [CanonTypeInfo],
    /// Minor GC: `[nursery_base .. nursery_end)` only (`from_old_base == from_old_end`).
    /// Major GC: BOTH `[from_old_base .. from_old_end)` AND `[from_nursery_base .. from_nursery_end)`.
    from_old_base: u64,
    from_old_end: u64,
    from_nursery_base: u64,
    from_nursery_end: u64,
    to_space_start: usize,
    to_alloc: u64,
    to_scan: u64,
    to_limit: u64,
    to_card_first_obj: &'a mut Vec<u16>,
    /// `Some(...)` on Major GC (tracks live host `ExternRef` slots); `None` on Minor GC.
    extern_live: Option<&'a mut [bool]>,
    /// Unpromoted WeakMap table addresses in the collected `from` region(s).
    from_weak_tables: &'a HashSet<u64>,
    /// Optional secondary `from` WeakMap set (Major GC checks both Old and Young sets without merging).
    from_weak_tables_extra: Option<&'a HashSet<u64>>,
    /// Surviving WeakMap table addresses (in Minor GC, starts pre-populated with Old WeakMaps).
    live_weak_tables: &'a mut Vec<u64>,
    live_weak_table_set: &'a mut HashSet<u64>,
}

impl<'a> Collector<'a> {
    #[inline]
    fn in_from(&self, ptr: u64) -> bool {
        (ptr & 7) == 0
            && ((ptr >= self.from_nursery_base && ptr < self.from_nursery_end)
                || (ptr >= self.from_old_base && ptr < self.from_old_end))
    }

    #[inline]
    fn mark_extern_word(&mut self, word: u64) {
        if let Some(extern_live) = self.extern_live.as_deref_mut()
            && let Some(slot) = decode_host_extern_slot(word)
            && let Some(flag) = extern_live.get_mut(slot as usize)
        {
            *flag = true;
        }
    }

    #[inline]
    unsafe fn forwarded_addr(&self, old_ptr: u64) -> Option<u64> {
        if !self.in_from(old_ptr) {
            return None;
        }
        let hdr = unsafe { *(old_ptr as *const u64) };
        if (hdr & 1) != 0 { Some(hdr & !1) } else { None }
    }

    #[inline]
    fn record_card_first_obj(&mut self, new_ptr: u64) {
        let off = (new_ptr as usize) - self.to_space_start;
        let card = off >> CARD_SHIFT;
        if card >= self.to_card_first_obj.len() {
            self.to_card_first_obj.resize(card + 1, u16::MAX);
        }
        if self.to_card_first_obj[card] == u16::MAX {
            self.to_card_first_obj[card] = (off & (CARD_BYTES - 1)) as u16;
        }
    }

    /// Evacuates a single `from` object into `to_old` (idempotent via forwarding bit 0).
    unsafe fn evacuate(&mut self, old_ptr: u64) -> u64 {
        if !self.in_from(old_ptr) {
            self.mark_extern_word(old_ptr);
            return old_ptr;
        }
        let hdr = unsafe { *(old_ptr as *const u64) };
        if (hdr & 1) != 0 {
            return hdr & !1;
        }
        let kind = (hdr as u32) & 6;
        let obj_bytes: u64 = match kind {
            GC_HDR_KIND_STRUCT => {
                let cid = (hdr as u32) >> 3;
                match &self.infos[cid as usize].composite {
                    CanonComposite::Struct { total_bytes, .. } => u64::from(*total_bytes),
                    _ => unreachable!("GC struct header has non-struct canon_id {cid}"),
                }
            }
            GC_HDR_KIND_ARRAY => {
                let cid = (hdr as u32) >> 3;
                let len = unsafe { *((old_ptr + 4) as *const u32) } as u64;
                let elem_sz = match &self.infos[cid as usize].composite {
                    CanonComposite::Array { elem, .. } => u64::from(elem.byte_size()),
                    _ => unreachable!("GC array header has non-array canon_id {cid}"),
                };
                ((8u64 + len * elem_sz) + 7) & !7
            }
            GC_HDR_KIND_INTERNAL_EXTERN => 16,
            other => unreachable!("corrupt GC object header kind {other} at {old_ptr:#x}"),
        };

        assert!(
            self.to_alloc + obj_bytes <= self.to_limit,
            "GC evacuation exceeded its reserved source footprint"
        );
        let new_ptr = self.to_alloc;
        self.to_alloc += obj_bytes;
        unsafe {
            std::ptr::copy_nonoverlapping(
                old_ptr as *const u8,
                new_ptr as *mut u8,
                obj_bytes as usize,
            );
            // Install forwarding pointer in old header (`bit 0 = 1`).
            *(old_ptr as *mut u64) = new_ptr | 1;
        }
        self.record_card_first_obj(new_ptr);
        if kind == GC_HDR_KIND_ARRAY
            && ((!self.from_weak_tables.is_empty() && self.from_weak_tables.contains(&old_ptr))
                || self
                    .from_weak_tables_extra
                    .is_some_and(|extra| !extra.is_empty() && extra.contains(&old_ptr)))
            && self.live_weak_table_set.insert(new_ptr)
        {
            self.live_weak_tables.push(new_ptr);
        }
        new_ptr
    }

    #[inline]
    unsafe fn trace_slot(&mut self, slot: *mut u64) {
        let v = unsafe { *slot };
        if v == 0 || (v & 1) != 0 {
            return;
        }
        if self.in_from(v) {
            let nv = unsafe { self.evacuate(v) };
            unsafe { *slot = nv };
        } else {
            self.mark_extern_word(v);
        }
    }

    /// Traces all `GcRef`/`ExternRef` fields of one object at `obj` (skipping WeakMap tables)
    /// and returns its 8-byte-aligned size in bytes.
    unsafe fn scan_object_fields(&mut self, obj: u64) -> u64 {
        let hdr = unsafe { *(obj as *const u64) };
        let kind = (hdr as u32) & 6;
        match kind {
            GC_HDR_KIND_STRUCT => {
                let cid = (hdr as u32) >> 3;
                match &self.infos[cid as usize].composite {
                    CanonComposite::Struct {
                        total_bytes,
                        gc_ref_mask,
                        ext_ref_mask,
                        refs_inline,
                        gc_ref_offs,
                        ext_ref_offs,
                        ..
                    } => {
                        if *refs_inline {
                            let mut mask = *gc_ref_mask | *ext_ref_mask;
                            while mask != 0 {
                                let slot = mask.trailing_zeros();
                                mask &= mask - 1;
                                unsafe {
                                    self.trace_slot((obj + 8 + u64::from(slot) * 8) as *mut u64);
                                }
                            }
                        } else {
                            for &off in gc_ref_offs {
                                unsafe { self.trace_slot((obj + u64::from(off)) as *mut u64) };
                            }
                            for &off in ext_ref_offs {
                                unsafe { self.trace_slot((obj + u64::from(off)) as *mut u64) };
                            }
                        }
                        u64::from(*total_bytes)
                    }
                    _ => unreachable!(),
                }
            }
            GC_HDR_KIND_ARRAY => {
                let cid = (hdr as u32) >> 3;
                let len = unsafe { *((obj + 4) as *const u32) } as u64;
                let elem = match &self.infos[cid as usize].composite {
                    CanonComposite::Array { elem, .. } => *elem,
                    _ => unreachable!(),
                };
                let obj_bytes = ((8u64 + len * u64::from(elem.byte_size())) + 7) & !7;
                // Registered WeakMap reference arrays are NOT strongly traced during BFS / card scan;
                // their `(key, value)` pairs are resolved in the ephemeron fixed-point loop!
                if matches!(elem, GcStorageKind::GcRef | GcStorageKind::ExternRef)
                    && (self.live_weak_table_set.is_empty()
                        || !self.live_weak_table_set.contains(&obj))
                {
                    for i in 0..len {
                        unsafe { self.trace_slot((obj + 8 + i * 8) as *mut u64) };
                    }
                }
                obj_bytes
            }
            GC_HDR_KIND_INTERNAL_EXTERN => {
                let payload = unsafe { *((obj + 8) as *const u64) };
                self.mark_extern_word(payload);
                16
            }
            other => unreachable!("corrupt scanned GC object kind {other}"),
        }
    }

    /// Drains the Cheney BFS scan queue `[to_scan .. to_alloc)` to quiescence.
    unsafe fn scan_to_completion(&mut self) {
        while self.to_scan < self.to_alloc {
            let obj = self.to_scan;
            let sz = unsafe { self.scan_object_fields(obj) };
            self.to_scan += sz;
        }
    }

    /// Walks one contiguous Wasm call-stack segment from `start_ret_rsp` up to `stop_rsp`.
    ///
    /// Stubs save all five canonical registers below the return address. On AArch64,
    /// the saved FP occupies the intervening word. Frame prologues save only the
    /// registers in their pushed mask, packed in ascending register order.
    unsafe fn walk_stack_segment(
        &mut self,
        code_ranges: &[RegisteredCodeRange],
        pc_cache: &mut [SafepointPcCacheEntry; 64],
        mut cur_ret_rsp: u64,
        stop_rsp: u64,
    ) {
        if cur_ret_rsp == 0 || stop_rsp == 0 {
            return;
        }
        #[cfg(target_arch = "x86_64")]
        const FIRST_SAVE: u64 = 8; // RBX, RBP, R12, R13, R14
        #[cfg(target_arch = "aarch64")]
        const FIRST_SAVE: u64 = 16; // X19..X23, below FP
        let mut callee_saved_addrs = [0; 5];
        update_callee_saved(&mut callee_saved_addrs, cur_ret_rsp, FIRST_SAVE, 0b11111);
        while cur_ret_rsp < stop_rsp {
            let ret_pc = unsafe { *(cur_ret_rsp as *const usize) };
            let Some(sp) = lookup_safepoint_cached(code_ranges, pc_cache, ret_pc) else {
                break;
            };
            let frame_rsp = cur_ret_rsp + 8;
            for slot_off in sp.slots {
                let addr = (frame_rsp as i64 + i64::from(slot_off)) as *mut u64;
                unsafe { self.trace_slot(addr) };
            }
            let caller_ret_rsp = frame_rsp + u64::from(sp.frame_caller_ret_off);
            let mut live = sp.live_callee_mask;
            while live != 0 {
                let reg_idx = live.trailing_zeros() as usize;
                live &= live - 1;
                unsafe { self.trace_slot(callee_saved_addrs[reg_idx] as *mut u64) };
            }
            update_callee_saved(
                &mut callee_saved_addrs,
                caller_ret_rsp,
                FIRST_SAVE,
                sp.pushed_callee_mask,
            );
            cur_ret_rsp = caller_ret_rsp;
        }
    }
}

#[inline]
fn update_callee_saved(addrs: &mut [u64; 5], ret_slot: u64, first_save: u64, mut pushed: u8) {
    let mut slot = ret_slot.wrapping_sub(first_save);
    while pushed != 0 {
        addrs[pushed.trailing_zeros() as usize] = slot;
        slot = slot.wrapping_sub(8);
        pushed &= pushed - 1;
    }
}

#[test]
fn callee_saved_locations_follow_sparse_frame_chains() {
    for (first_save, initial, middle, outer) in [
        (
            8,
            [92, 84, 76, 68, 60],
            [92, 192, 76, 68, 184],
            [292, 192, 76, 284, 184],
        ),
        (
            16,
            [84, 76, 68, 60, 52],
            [84, 184, 68, 60, 176],
            [284, 184, 68, 276, 176],
        ),
    ] {
        let mut addrs = [0; 5];
        update_callee_saved(&mut addrs, 100, first_save, 0b11111);
        assert_eq!(addrs, initial);
        update_callee_saved(&mut addrs, 200, first_save, 0b10010);
        assert_eq!(addrs, middle);
        update_callee_saved(&mut addrs, 300, first_save, 0b01001);
        assert_eq!(addrs, outer);
    }
}

/// Traces all Store strong roots (Wasm stack frames, reentrant chain, init roots, globals,
/// passive elem ranges, standalone globals, dynamic tables, host roots, exception objects).
#[allow(clippy::too_many_arguments)]
unsafe fn trace_all_strong_roots(
    col: &mut Collector<'_>,
    state: &StoreState,
    instances: &[crate::store::InstanceData],
    standalone_globals: &mut [crate::store::StandaloneGlobalData],
    tables: &[crate::store::DynamicTableData],
    host_roots: &mut [HostRootSlot],
    exn_objects: &[StoreExnBox],
    code_ranges: &[RegisteredCodeRange],
    gc_call_ret_rsp: u64,
    is_minor: bool,
    scan_host_roots: bool,
    scan_exn_objects: bool,
) {
    let mut pc_cache = [SafepointPcCacheEntry {
        ret_pc: 0,
        range_idx: 0,
        entry_idx: 0,
    }; 64];

    // (a) Active Wasm stack segment (if GC was triggered from compiled Wasm code).
    if gc_call_ret_rsp != 0 && state.gc_walk_stop_rsp != 0 {
        unsafe {
            col.walk_stack_segment(
                code_ranges,
                &mut pc_cache,
                gc_call_ret_rsp,
                state.gc_walk_stop_rsp,
            );
        }
    }

    // (b) Paused outer Wasm stack segments across reentrant Host -> Wasm -> Host calls.
    let mut chain_ptr = state.gc_stack_chain;
    while chain_ptr != 0 {
        let node = unsafe { *(chain_ptr as *const GcStackChainNode) };
        if node.outer_paused_ret_rsp != 0 && node.outer_stop_rsp != 0 {
            unsafe {
                col.walk_stack_segment(
                    code_ranges,
                    &mut pc_cache,
                    node.outer_paused_ret_rsp,
                    node.outer_stop_rsp,
                );
            }
        }
        chain_ptr = node.prev_chain;
    }

    // (c) In-flight `init_instance` constant-expression root buffer.
    if state.gc_init_roots_ptr != 0 && state.gc_init_roots_len != 0 {
        let ptr = state.gc_init_roots_ptr as *mut u64;
        for i in 0..state.gc_init_roots_len {
            unsafe { col.trace_slot(ptr.add(i as usize)) };
        }
    }

    // (d) All instantiated modules' defined traced globals + live passive GC elem buffers.
    for inst in instances {
        let ctx_ptr = inst.ctx_buf.as_ptr() as *mut u8;
        for &goff in &inst.traced_mut_defined_global_offs {
            unsafe { col.trace_slot(ctx_ptr.offset(goff as isize).cast::<u64>()) };
        }
        if !is_minor || inst.const_roots_may_have_young {
            for &goff in &inst.traced_const_defined_global_offs {
                unsafe { col.trace_slot(ctx_ptr.offset(goff as isize).cast::<u64>()) };
            }
            if !inst.elem_buf.is_null() {
                let elem_dropped_base = inst
                    .module
                    .inner
                    .meta
                    .elem_dropped_off
                    .map(|off| unsafe { ctx_ptr.offset(off as isize) });
                for &(seg_idx, byte_off, count) in &inst.module.inner.meta.passive_gc_elem_ranges {
                    let dropped =
                        elem_dropped_base.is_some_and(|p| unsafe { *p.add(seg_idx as usize) != 0 });
                    if dropped {
                        continue;
                    }
                    let base = unsafe { inst.elem_buf.offset(byte_off as isize).cast::<u64>() };
                    for i in 0..count {
                        unsafe { col.trace_slot(base.add(i as usize)) };
                    }
                }
            }
        }
    }

    // (e) Standalone host-created traced globals (`Global::new`).
    for g in standalone_globals {
        if g.is_traced {
            unsafe { col.trace_slot(g.cell.as_mut() as *mut [u64; 2] as *mut u64) };
        }
    }

    // (f) All traced dynamic tables (`Any` / `Extern` ref families).
    for tbl in tables {
        if tbl.is_traced
            && tbl.desc.cur_len > 0
            && !tbl.desc.ptr.is_null()
            && (!is_minor || tbl.wasm_accessible || tbl.may_have_young)
        {
            let slice =
                unsafe { std::slice::from_raw_parts_mut(tbl.desc.ptr, tbl.desc.cur_len as usize) };
            if is_minor {
                let nbase = col.from_nursery_base;
                let nend = col.from_nursery_end;
                for slot in slice {
                    let v = *slot;
                    if v >= nbase && v < nend && (v & 7) == 0 {
                        *slot = unsafe { col.evacuate(v) };
                    }
                }
            } else {
                for slot in slice {
                    unsafe { col.trace_slot(slot as *mut u64) };
                }
            }
        }
    }

    // (g) All host `RootScope` / `Rooted` / `OwnedRooted` slots.
    if scan_host_roots {
        for slot in host_roots {
            if slot.alive && !slot.is_exn {
                unsafe { col.trace_slot(&mut slot.value as *mut u64) };
            }
        }
    }

    // (h) All Store exception objects' traced payload fields.
    if scan_exn_objects {
        for exn in exn_objects {
            for &(foff, _is_ext) in &exn.traced_fields {
                unsafe { col.trace_slot(exn.ptr.offset(foff as isize).cast::<u64>()) };
            }
        }
    }
}

/// Scans all objects starting in dirty Old Space card `card_idx`.
#[inline(always)]
unsafe fn scan_dirty_old_card(
    col: &mut Collector<'_>,
    old_space_start: usize,
    old_alloc_before: u64,
    card_idx: usize,
) {
    let first_off = col
        .to_card_first_obj
        .get(card_idx)
        .copied()
        .unwrap_or(u16::MAX);
    if first_off != u16::MAX {
        let card_start = (old_space_start + (card_idx << CARD_SHIFT)) as u64;
        let card_end = (card_start + CARD_BYTES as u64).min(old_alloc_before);
        let mut p = card_start + u64::from(first_off);
        while p < card_end {
            p += unsafe { col.scan_object_fields(p) };
        }
    }
}

/// Fast Young-Nursery Minor GC: evacuates only live Young Nursery objects into active Old Space,
/// scanning only dirty 512-byte Old Space cards (zero `mprotect`/`madvise` syscalls in steady state,
/// zero copying of Old Space objects, and NO `extern_arena` sweep).
pub(super) unsafe fn collect_minor_gc(
    store: &mut StoreInner,
    req_usize: usize,
    gc_call_ret_rsp: u64,
    reserved_old_cap: usize,
) {
    store.sync_type_descs();
    store.sync_pinned_code_ranges();
    let types_snap = Arc::clone(&store.types_snapshot);

    let old_is_b = store.gc.old_active_is_b;
    let old_space_start = store.gc.old_space_start(old_is_b);
    let old_base = store.gc.old_base(old_is_b);
    let old_alloc_before = store.gc.old_alloc_ptr;
    let old_limit = old_base + reserved_old_cap as u64;
    let nursery_base = store.gc.nursery_base();
    let nursery_end = store.state.gc_alloc_ptr;
    let card_base = store.gc.card_table_start(old_is_b) as *mut u8;

    // Reuse persistent Old WeakMap table containers directly (zero HashSet rebuilds on Minor GC).
    let young_weak_tables = std::mem::take(&mut store.gc.young_weak_tables);
    let mut live_weak_tables = std::mem::take(&mut store.gc.old_weak_tables);
    let mut live_weak_table_set = std::mem::take(&mut store.gc.old_weak_table_set);

    let mut card_first_obj = std::mem::take(&mut store.gc.old_card_first_obj);

    let mut col = Collector {
        infos: &types_snap,
        from_old_base: 0,
        from_old_end: 0,
        from_nursery_base: nursery_base,
        from_nursery_end: nursery_end,
        to_space_start: old_space_start,
        to_alloc: old_alloc_before,
        to_scan: old_alloc_before,
        to_limit: old_limit,
        to_card_first_obj: &mut card_first_obj,
        extern_live: None,
        from_weak_tables: &young_weak_tables,
        from_weak_tables_extra: None,
        live_weak_tables: &mut live_weak_tables,
        live_weak_table_set: &mut live_weak_table_set,
    };

    // 1. Trace all strong roots (stack, globals, tables, host roots, exceptions).
    let scan_host_roots = store.gc.host_roots_may_have_young;
    let scan_exn_objects = store.gc.exn_objects_may_have_young;
    unsafe {
        trace_all_strong_roots(
            &mut col,
            &store.state,
            &store.instances,
            &mut store.standalone_globals,
            &store.tables,
            &mut store.gc.host_roots,
            &store.gc.exn_objects,
            &store.pinned_code_ranges,
            gc_call_ret_rsp,
            true,
            scan_host_roots,
            scan_exn_objects,
        );
    }

    // 2. Scan dirty 512-byte Old Space cards up to `old_alloc_before`:
    //    64-card (32 KiB) OR-reduction skips clean chunks at full SIMD/word speed, and
    //    non-zero 8-byte words clear all 8 cards in one store and iterate only dirty lanes.
    if old_alloc_before > old_base {
        let old_card_dirty_limit =
            (((old_alloc_before as usize) - old_space_start) + CARD_BYTES - 1) >> CARD_SHIFT;
        let mut c = 0usize;
        while c + 64 <= old_card_dirty_limit {
            let p = unsafe { card_base.add(c) as *const u64 };
            let any = unsafe {
                p.read_unaligned()
                    | p.add(1).read_unaligned()
                    | p.add(2).read_unaligned()
                    | p.add(3).read_unaligned()
                    | p.add(4).read_unaligned()
                    | p.add(5).read_unaligned()
                    | p.add(6).read_unaligned()
                    | p.add(7).read_unaligned()
            };
            if any == 0 {
                c += 64;
                continue;
            }
            let chunk_end = c + 64;
            while c < chunk_end {
                let word = unsafe { (card_base.add(c) as *const u64).read_unaligned() };
                if word != 0 {
                    unsafe { (card_base.add(c) as *mut u64).write_unaligned(0) };
                    let mut w = u64::from_le(word);
                    while w != 0 {
                        let lane = (w.trailing_zeros() >> 3) as usize;
                        w &= !(0xffu64 << (lane * 8));
                        unsafe {
                            scan_dirty_old_card(
                                &mut col,
                                old_space_start,
                                old_alloc_before,
                                c + lane,
                            );
                        }
                    }
                }
                c += 8;
            }
        }
        while c + 8 <= old_card_dirty_limit {
            let word = unsafe { (card_base.add(c) as *const u64).read_unaligned() };
            if word != 0 {
                unsafe { (card_base.add(c) as *mut u64).write_unaligned(0) };
                let mut w = u64::from_le(word);
                while w != 0 {
                    let lane = (w.trailing_zeros() >> 3) as usize;
                    w &= !(0xffu64 << (lane * 8));
                    unsafe {
                        scan_dirty_old_card(&mut col, old_space_start, old_alloc_before, c + lane);
                    }
                }
            }
            c += 8;
        }
        while c < old_card_dirty_limit {
            if unsafe { *card_base.add(c) } != 0 {
                unsafe { *card_base.add(c) = 0 };
                unsafe {
                    scan_dirty_old_card(&mut col, old_space_start, old_alloc_before, c);
                }
            }
            c += 1;
        }
    }

    // 3. Drain Cheney BFS for newly promoted Young objects `[old_alloc_before .. to_alloc)`.
    unsafe { col.scan_to_completion() };

    // 4. Ephemeron + WeakMap fixed-point loop (Old pointers are assumed live in Minor GC).
    let scan_ephemerons = store.gc.ephemerons_may_have_young && !store.gc.ephemerons.is_empty();
    if scan_ephemerons || !col.live_weak_tables.is_empty() {
        if scan_ephemerons {
            for e in &mut store.gc.ephemerons {
                e.activated = false;
            }
        }
        let mut progress = true;
        while progress {
            progress = false;

            // (a) Explicit `GcEphemeron` entries.
            if scan_ephemerons {
                for e in &mut store.gc.ephemerons {
                    if !e.live || e.activated {
                        continue;
                    }
                    let owner_alive =
                        !col.in_from(e.owner) || unsafe { col.forwarded_addr(e.owner).is_some() };
                    let key_alive =
                        !col.in_from(e.key) || unsafe { col.forwarded_addr(e.key).is_some() };
                    if owner_alive && key_alive {
                        e.activated = true;
                        if e.value != 0 && (e.value & 1) == 0 && col.in_from(e.value) {
                            let was_fwd = unsafe { col.forwarded_addr(e.value).is_some() };
                            e.value = unsafe { col.evacuate(e.value) };
                            if !was_fwd {
                                progress = true;
                                unsafe { col.scan_to_completion() };
                            }
                        }
                    }
                }
            }

            // (b) Registered WeakMap reference arrays (both Old and newly promoted Young tables).
            let mut ti = 0usize;
            while ti < col.live_weak_tables.len() {
                let arr_ptr = col.live_weak_tables[ti];
                ti += 1;
                let len = unsafe { *((arr_ptr + 4) as *const u32) } as usize;
                let pairs = len / 2;
                for p in 0..pairs {
                    let key_slot = (arr_ptr + 8 + (p * 16) as u64) as *mut u64;
                    let val_slot = (arr_ptr + 8 + (p * 16 + 8) as u64) as *mut u64;
                    let k = unsafe { *key_slot };
                    if k == 0 {
                        continue;
                    }
                    if col.in_from(k) {
                        if let Some(k_fwd) = unsafe { col.forwarded_addr(k) } {
                            unsafe { *key_slot = k_fwd };
                            let v = unsafe { *val_slot };
                            if v != 0 && (v & 1) == 0 && col.in_from(v) {
                                let was_fwd = unsafe { col.forwarded_addr(v).is_some() };
                                let nv = unsafe { col.evacuate(v) };
                                unsafe { *val_slot = nv };
                                if !was_fwd {
                                    progress = true;
                                    unsafe { col.scan_to_completion() };
                                }
                            }
                        }
                    } else {
                        // Key is in Old Space or is an i31 (alive during Minor GC).
                        let v = unsafe { *val_slot };
                        if v != 0 && (v & 1) == 0 && col.in_from(v) {
                            let was_fwd = unsafe { col.forwarded_addr(v).is_some() };
                            let nv = unsafe { col.evacuate(v) };
                            unsafe { *val_slot = nv };
                            if !was_fwd {
                                progress = true;
                                unsafe { col.scan_to_completion() };
                            }
                        }
                    }
                }
            }
        }
    }

    // 5. Finalize WeakMap tables, ephemerons, and weak refs (retiring dead Young entries).
    for &arr_ptr in col.live_weak_tables.iter() {
        let len = unsafe { *((arr_ptr + 4) as *const u32) } as usize;
        let pairs = len / 2;
        for p in 0..pairs {
            let key_slot = (arr_ptr + 8 + (p * 16) as u64) as *mut u64;
            let val_slot = (arr_ptr + 8 + (p * 16 + 8) as u64) as *mut u64;
            let k = unsafe { *key_slot };
            if k != 0 && col.in_from(k) {
                unsafe {
                    *key_slot = 0;
                    *val_slot = 0;
                }
            }
        }
    }

    if scan_ephemerons {
        for (idx, e) in store.gc.ephemerons.iter_mut().enumerate() {
            if !e.live {
                continue;
            }
            if e.activated {
                if col.in_from(e.owner) {
                    e.owner =
                        unsafe { col.forwarded_addr(e.owner).expect("activated young owner") };
                }
                if col.in_from(e.key) {
                    e.key = unsafe { col.forwarded_addr(e.key).expect("activated young key") };
                }
                e.activated = false;
            } else {
                e.live = false;
                e.owner = 0;
                e.key = 0;
                e.value = 0;
                store.gc.ephemerons_free.push(idx as u32);
            }
        }
    }

    if store.gc.weak_refs_may_have_young && !store.gc.weak_refs.is_empty() {
        let mut retired_any_weak = false;
        for (idx, w) in store.gc.weak_refs.iter_mut().enumerate() {
            if !w.live {
                continue;
            }
            let o_new = if col.in_from(w.owner) {
                unsafe { col.forwarded_addr(w.owner) }
            } else {
                Some(w.owner)
            };
            let t_new = if col.in_from(w.target) {
                unsafe { col.forwarded_addr(w.target) }
            } else {
                Some(w.target)
            };
            if let (Some(o), Some(t)) = (o_new, t_new) {
                w.owner = o;
                w.target = t;
            } else {
                w.live = false;
                w.owner = 0;
                w.target = 0;
                store.gc.weak_refs_free.push(idx as u32);
                retired_any_weak = true;
            }
        }
        if retired_any_weak {
            store.gc.weak_retire_count = store.gc.weak_retire_count.wrapping_add(1);
        }
    }

    let final_old_alloc = col.to_alloc;
    let _ = col;
    drop(types_snap);

    store.gc.old_card_first_obj = card_first_obj;
    store.gc.old_alloc_ptr = final_old_alloc;
    store.gc.old_weak_tables = live_weak_tables;
    store.gc.old_weak_table_set = live_weak_table_set;
    for inst in &mut store.instances {
        inst.const_roots_may_have_young = false;
    }
    for tbl in &mut store.tables {
        tbl.may_have_young = false;
    }
    store.gc.host_roots_may_have_young = false;
    store.gc.weak_refs_may_have_young = false;
    store.gc.ephemerons_may_have_young = false;
    store.gc.exn_objects_may_have_young = false;

    // 6. Reset Young Nursery bump pointer, update EMA survival ratio, adapt nursery cap for
    //    large low-survival heaps, and update dirty watermark (zero syscalls in steady state).
    let nursery_used = nursery_end.saturating_sub(nursery_base) as usize;
    let promoted_bytes = final_old_alloc.saturating_sub(old_alloc_before) as usize;
    let old_used_after = final_old_alloc.saturating_sub(old_base) as usize;
    if old_used_after > store.gc.old_cap {
        let bumped = ((old_used_after + 4095) & !4095).min(store.gc.heap_cap);
        store.gc.old_cap = bumped.max(store.gc.old_cap);
        store.gc.minor_headroom_bumps = store.gc.minor_headroom_bumps.saturating_add(1);
    }
    let cycle_permille = if nursery_used > 0 {
        ((promoted_bytes as u128 * 1000) / nursery_used as u128).min(1000) as u32
    } else {
        0
    };
    store.gc.nursery_survival_ema = (store.gc.nursery_survival_ema * 3 + cycle_permille) / 4;
    let nursery_used_pages =
        page_extent(nursery_end.saturating_sub(store.gc.nursery_start() as u64) as usize)
            .min(store.gc.nursery_commit);
    store.gc.nursery_dirty = store
        .gc
        .nursery_dirty
        .max(nursery_used_pages)
        .min(store.gc.nursery_commit);
    // Keep nurseries <= 1 MiB (L2-resident) for small/medium heaps; only expand up to 4 MiB
    // on large (>= 32 MiB) old spaces where card-table scanning dominates Minor GC cost.
    let adaptive_max =
        if store.gc.nursery_init_cap >= 512 * 1024 && store.gc.old_cap >= 32 * 1024 * 1024 {
            (store.gc.old_cap / 16)
                .min(4 * 1024 * 1024)
                .min(store.gc.heap_cap / 4)
                .max(store.gc.nursery_init_cap)
                & !4095
        } else {
            store.gc.nursery_init_cap
        };
    let min_needed_cap =
        ((req_usize.max(store.gc.nursery_init_cap) + 4095) & !4095).min(store.gc.nursery_cap);
    if adaptive_max > store.gc.nursery_cap
        && nursery_used >= store.gc.nursery_cap / 2
        && store.gc.nursery_survival_ema <= 200
    {
        let grown = (store.gc.nursery_cap.saturating_mul(2)).min(adaptive_max) & !4095;
        if grown > store.gc.nursery_cap
            && old_used_after.saturating_add(grown) <= store.gc.old_cap
            && old_used_after.saturating_add(grown) <= store.gc.heap_cap
            && store.gc.ensure_nursery_committed(grown)
        {
            store.gc.nursery_cap = grown;
        }
    } else if store.gc.nursery_cap > min_needed_cap
        && (store.gc.nursery_cap > adaptive_max
            || store.gc.nursery_survival_ema >= 450
            || old_used_after.saturating_add(store.gc.nursery_cap) > store.gc.old_cap)
    {
        store.gc.shrink_nursery(min_needed_cap);
        store.gc.nursery_cap = min_needed_cap;
    }
    store.state.gc_alloc_ptr = nursery_base;
    store.state.gc_alloc_limit = store.gc.nursery_limit();
    store.state.gc_count = store.state.gc_count.wrapping_add(1);
    store.gc.minor_gc_count = store.gc.minor_gc_count.wrapping_add(1);
}

/// Full stop-the-world Cheney Major GC: evacuates all live objects from BOTH active Old Space
/// and the Young Nursery into the inactive Old semi-space, sweeps unreachable `ExternRef`
/// host payloads, flips `OLD_A <-> OLD_B`, and resizes Old Space + Young Nursery.
pub(super) unsafe fn collect_major_gc(
    store: &mut StoreInner,
    req_bytes: u64,
    gc_call_ret_rsp: u64,
    reclaim_old: bool,
) -> std::result::Result<(), GcHeapOutOfMemory<()>> {
    let old_is_b = store.gc.old_active_is_b;
    let to_is_b = !old_is_b;
    let from_old_base = store.gc.old_base(old_is_b);
    let from_old_end = store.gc.old_alloc_ptr;
    let nursery_base = store.gc.nursery_base();
    let from_nursery_end = store.state.gc_alloc_ptr;
    let heap_cap = store.gc.heap_cap as u64;

    let total_from_bytes = (from_old_end - from_old_base) + (from_nursery_end - nursery_base);
    // A collection may follow a limit reduction. Reserve the entire source footprint
    // before installing forwarding headers, then enforce the new limit on survivors.
    let max_copy_bytes = (SEMI_SPACE_RESERVE_BYTES - SPACE_START_PAD) as u64;
    if total_from_bytes > max_copy_bytes {
        return Err(GcHeapOutOfMemory::new((), req_bytes));
    }
    let target_cap = store
        .gc
        .old_cap
        .min(heap_cap as usize)
        .max(total_from_bytes as usize);

    let prev_to_card = *store.gc.old_card_commit_mut(to_is_b);
    if !store.gc.ensure_old_committed(to_is_b, target_cap) {
        return Err(GcHeapOutOfMemory::new((), req_bytes));
    }
    if prev_to_card > 0 {
        let to_card_start = store.gc.card_table_start(to_is_b);
        unsafe {
            std::ptr::write_bytes(to_card_start as *mut u8, 0, prev_to_card);
        }
    }

    let to_space_start = store.gc.old_space_start(to_is_b);
    let to_base = store.gc.old_base(to_is_b);

    store.sync_type_descs();
    store.sync_pinned_code_ranges();
    let types_snap = Arc::clone(&store.types_snapshot);

    let mut extern_live = vec![false; store.gc.extern_arena.len()];
    store.gc.old_weak_tables.clear();
    let prev_old_weak_table_set = std::mem::take(&mut store.gc.old_weak_table_set);
    let prev_young_weak_tables = std::mem::take(&mut store.gc.young_weak_tables);
    let mut live_weak_tables: Vec<u64> = Vec::new();
    let mut live_weak_table_set: HashSet<u64> = HashSet::new();
    let mut new_card_first_obj: Vec<u16> = Vec::new();

    let mut col = Collector {
        infos: &types_snap,
        from_old_base,
        from_old_end,
        from_nursery_base: nursery_base,
        from_nursery_end,
        to_space_start,
        to_alloc: to_base,
        to_scan: to_base,
        to_limit: to_base + target_cap as u64,
        to_card_first_obj: &mut new_card_first_obj,
        extern_live: Some(&mut extern_live),
        from_weak_tables: &prev_old_weak_table_set,
        from_weak_tables_extra: (!prev_young_weak_tables.is_empty())
            .then_some(&prev_young_weak_tables),
        live_weak_tables: &mut live_weak_tables,
        live_weak_table_set: &mut live_weak_table_set,
    };

    // ---- 1. Trace ALL strong roots ----
    unsafe {
        trace_all_strong_roots(
            &mut col,
            &store.state,
            &store.instances,
            &mut store.standalone_globals,
            &store.tables,
            &mut store.gc.host_roots,
            &store.gc.exn_objects,
            &store.pinned_code_ranges,
            gc_call_ret_rsp,
            false,
            true,
            true,
        );
    }

    // ---- 2. Drain strong Cheney BFS ----
    unsafe { col.scan_to_completion() };

    // ---- 3. Ephemeron + WeakMap Table Fixed-Point Loop ----
    for e in &mut store.gc.ephemerons {
        e.activated = false;
    }
    let mut progress = true;
    while progress {
        progress = false;

        // (a) Explicit `GcEphemeron` entries.
        for e in &mut store.gc.ephemerons {
            if !e.live || e.activated {
                continue;
            }
            let owner_alive = unsafe { col.forwarded_addr(e.owner).is_some() };
            let key_alive = unsafe { col.forwarded_addr(e.key).is_some() };
            if owner_alive && key_alive {
                e.activated = true;
                if e.value != 0 && (e.value & 1) == 0 {
                    let old_v = e.value;
                    let was_fwd = unsafe { col.forwarded_addr(old_v).is_some() };
                    let new_v = unsafe { col.evacuate(old_v) };
                    e.value = new_v;
                    if !was_fwd {
                        progress = true;
                        unsafe { col.scan_to_completion() };
                    }
                }
            }
        }

        // (b) Registered WeakMap reference arrays (`(key, value)` interleaved pairs).
        let mut ti = 0usize;
        while ti < col.live_weak_tables.len() {
            let arr_ptr = col.live_weak_tables[ti];
            ti += 1;
            let len = unsafe { *((arr_ptr + 4) as *const u32) } as usize;
            let pairs = len / 2;
            for p in 0..pairs {
                let key_slot = (arr_ptr + 8 + (p * 16) as u64) as *mut u64;
                let val_slot = (arr_ptr + 8 + (p * 16 + 8) as u64) as *mut u64;
                let k = unsafe { *key_slot };
                if k == 0 {
                    continue;
                }
                if col.in_from(k) {
                    if let Some(k_fwd) = unsafe { col.forwarded_addr(k) } {
                        unsafe { *key_slot = k_fwd };
                        let v = unsafe { *val_slot };
                        if v != 0 && (v & 1) == 0 && col.in_from(v) {
                            let was_fwd = unsafe { col.forwarded_addr(v).is_some() };
                            let nv = unsafe { col.evacuate(v) };
                            unsafe { *val_slot = nv };
                            if !was_fwd {
                                progress = true;
                                unsafe { col.scan_to_completion() };
                            }
                        } else if v != 0 && (v & 1) == 0 {
                            col.mark_extern_word(v);
                        }
                    }
                } else if (k & 1) != 0 {
                    // Immediate i31 key (always alive if ever placed in a WeakMap table).
                    let v = unsafe { *val_slot };
                    if v != 0 && (v & 1) == 0 && col.in_from(v) {
                        let was_fwd = unsafe { col.forwarded_addr(v).is_some() };
                        let nv = unsafe { col.evacuate(v) };
                        unsafe { *val_slot = nv };
                        if !was_fwd {
                            progress = true;
                            unsafe { col.scan_to_completion() };
                        }
                    } else if v != 0 && (v & 1) == 0 {
                        col.mark_extern_word(v);
                    }
                }
            }
        }
    }

    // ---- 4. Finalize weak tables, ephemerons, and weak refs ----
    for &arr_ptr in col.live_weak_tables.iter() {
        let len = unsafe { *((arr_ptr + 4) as *const u32) } as usize;
        let pairs = len / 2;
        for p in 0..pairs {
            let key_slot = (arr_ptr + 8 + (p * 16) as u64) as *mut u64;
            let val_slot = (arr_ptr + 8 + (p * 16 + 8) as u64) as *mut u64;
            let k = unsafe { *key_slot };
            if k != 0 && col.in_from(k) {
                unsafe {
                    *key_slot = 0;
                    *val_slot = 0;
                }
            }
        }
    }

    for (idx, e) in store.gc.ephemerons.iter_mut().enumerate() {
        if !e.live {
            continue;
        }
        if e.activated {
            e.owner = unsafe { col.forwarded_addr(e.owner).expect("activated owner") };
            e.key = unsafe { col.forwarded_addr(e.key).expect("activated key") };
            e.activated = false;
        } else {
            e.live = false;
            e.owner = 0;
            e.key = 0;
            e.value = 0;
            store.gc.ephemerons_free.push(idx as u32);
        }
    }

    let mut retired_any_weak = false;
    for (idx, w) in store.gc.weak_refs.iter_mut().enumerate() {
        if !w.live {
            continue;
        }
        let o_fwd = unsafe { col.forwarded_addr(w.owner) };
        let t_fwd = unsafe { col.forwarded_addr(w.target) };
        if let (Some(o), Some(t)) = (o_fwd, t_fwd) {
            w.owner = o;
            w.target = t;
        } else {
            w.live = false;
            w.owner = 0;
            w.target = 0;
            store.gc.weak_refs_free.push(idx as u32);
            retired_any_weak = true;
        }
    }
    if retired_any_weak {
        store.gc.weak_retire_count = store.gc.weak_retire_count.wrapping_add(1);
    }

    let final_alloc = col.to_alloc;
    let _ = col;
    drop(types_snap);

    store.gc.old_weak_tables = live_weak_tables;
    store.gc.old_weak_table_set = live_weak_table_set;
    store.gc.old_card_first_obj = new_card_first_obj;
    for inst in &mut store.instances {
        inst.const_roots_may_have_young = false;
    }
    for tbl in &mut store.tables {
        tbl.may_have_young = false;
    }
    store.gc.minor_headroom_bumps = 0;
    store.gc.host_roots_may_have_young = false;
    store.gc.weak_refs_may_have_young = false;
    store.gc.ephemerons_may_have_young = false;
    store.gc.exn_objects_may_have_young = false;

    // ---- 5. Sweep unreachable `ExternRef` host payloads (strictly AFTER ephemeron fixed-point!) ----
    let mut dropped_payloads: Vec<Box<dyn Any + Send + Sync>> = Vec::new();
    for (idx, (slot, &alive)) in store
        .gc
        .extern_arena
        .iter_mut()
        .zip(extern_live.iter())
        .enumerate()
    {
        if !alive && let Some(payload) = slot.data.take() {
            store.gc.extern_free.push(idx as u32);
            dropped_payloads.push(payload);
        }
    }

    // ---- 6. Flip Old semi-spaces, reset Young Nursery, & return excess/reclaimed pages ----
    let old_commit = *store.gc.old_commit_mut(old_is_b);
    let warm_commit = page_extent(SPACE_START_PAD + store.gc.init_cap.min(store.gc.heap_cap));
    let keep_old_commit = if reclaim_old {
        0
    } else {
        warm_commit.min(old_commit)
    };
    store.gc.shrink_old_space(old_is_b, keep_old_commit);

    store.gc.old_active_is_b = to_is_b;
    store.gc.old_alloc_ptr = final_alloc;
    store.gc.old_cap = target_cap;

    let nursery_used_pages =
        page_extent(from_nursery_end.saturating_sub(store.gc.nursery_start() as u64) as usize)
            .min(store.gc.nursery_commit);
    store.gc.nursery_dirty = store
        .gc
        .nursery_dirty
        .max(nursery_used_pages)
        .min(store.gc.nursery_commit);
    store.state.gc_alloc_ptr = nursery_base;
    store.state.gc_alloc_limit = store.gc.nursery_limit();
    store.state.gc_count = store.state.gc_count.wrapping_add(1);
    store.gc.major_gc_count = store.gc.major_gc_count.wrapping_add(1);

    // Drop swept `ExternRef` payloads AFTER Store GC state is completely consistent!
    drop(dropped_payloads);

    // ---- 7. Resize Old Space & Young Nursery from actual post-Major live bytes + req_bytes ----
    let live_bytes = store.gc.old_alloc_ptr - to_base;
    let needed_total = live_bytes.saturating_add(req_bytes);
    if needed_total > heap_cap {
        // Still release empty nursery burst pages if reclaiming/failing cleanly.
        let reset_cap = store.gc.nursery_init_cap.min(store.gc.heap_cap);
        store.gc.shrink_nursery(reset_cap);
        store.gc.nursery_cap = reset_cap;
        store.state.gc_alloc_limit = store.gc.nursery_limit();
        return Err(GcHeapOutOfMemory::new((), req_bytes));
    }

    let live_usize = live_bytes as usize;
    let heap_cap_usize = heap_cap as usize;
    let nursery_init = store.gc.nursery_init_cap.min(heap_cap_usize);
    let cur_old_cap = store.gc.old_cap;
    let old_goal = live_usize
        .saturating_mul(2)
        .max(live_usize.saturating_add(nursery_init))
        .max(store.gc.init_cap)
        .min(heap_cap_usize);

    if old_goal > cur_old_cap {
        let mut grown_cap = cur_old_cap.max(64 * 1024);
        while grown_cap < old_goal && grown_cap < heap_cap_usize {
            grown_cap = grown_cap.saturating_mul(2).min(heap_cap_usize);
        }
        grown_cap = ((grown_cap + 4095) & !4095).min(heap_cap_usize);
        if grown_cap > cur_old_cap {
            if !store.gc.ensure_old_committed(to_is_b, grown_cap) {
                return Err(GcHeapOutOfMemory::new((), req_bytes));
            }
            store.gc.old_cap = grown_cap;
        }
    } else if cur_old_cap > store.gc.init_cap
        && live_usize.saturating_mul(4) < cur_old_cap
        && old_goal <= cur_old_cap / 2
    {
        let shrunk_cap = ((old_goal + 4095) & !4095).min(cur_old_cap);
        if shrunk_cap < cur_old_cap {
            let shrunk_commit = page_extent(SPACE_START_PAD + shrunk_cap);
            store.gc.shrink_old_space(to_is_b, shrunk_commit);
            store.gc.old_cap = shrunk_cap;
        }
    }

    let req_usize = usize::try_from(req_bytes).unwrap_or(usize::MAX);
    let max_nursery = (NURSERY_RESERVE_BYTES - 4096).min(heap_cap_usize);
    if req_usize > max_nursery {
        return Err(GcHeapOutOfMemory::new((), req_bytes));
    }
    let desired_nursery = ((req_usize.max(nursery_init) + 4095) & !4095).min(max_nursery);
    if desired_nursery > store.gc.nursery_cap {
        if !store.gc.ensure_nursery_committed(desired_nursery) {
            return Err(GcHeapOutOfMemory::new((), req_bytes));
        }
        store.gc.nursery_cap = desired_nursery;
    } else if desired_nursery < store.gc.nursery_cap {
        store.gc.shrink_nursery(desired_nursery);
        store.gc.nursery_cap = desired_nursery;
    }
    if reclaim_old && req_bytes == 0 && store.gc.nursery_dirty > 0 {
        let len = store.gc.nursery_dirty.min(store.gc.nursery_commit);
        unsafe {
            crate::memory::reset_private_pages(store.gc.nursery_start() as *mut libc::c_void, len);
        }
        store.gc.nursery_dirty = 0;
    }
    store.state.gc_alloc_limit = store.gc.nursery_limit();

    Ok(())
}

#[cfg(test)]
mod gc_nextgen_tests {
    use crate::{
        ArrayRef, ArrayRefPre, ArrayType, Collector, Config, Engine, ExternRef, FieldType,
        Mutability, RefType, RootScope, StorageType, Store, StructRef, StructRefPre, StructType,
        Table, TableType, Val, ValType,
    };

    #[test]
    fn inline_and_overflow_struct_bitmasks_and_multi_chunk_cards_preserve_refs() {
        let mut cfg = Config::new();
        cfg.collector(Collector::Copying)
            .wasm_gc(true)
            .gc_heap_initial_size(256 * 1024);
        let engine = Engine::new(&cfg).unwrap();
        let mut store = Store::new(&engine, ());

        // 1. Inline-bitmask struct (<= 64 8-byte slots): i32, anyref, f64, externref.
        let small_ty = StructType::new(
            &engine,
            [
                FieldType::new(Mutability::Var, StorageType::ValType(ValType::I32)),
                FieldType::new(Mutability::Var, StorageType::ValType(ValType::ANYREF)),
                FieldType::new(Mutability::Var, StorageType::ValType(ValType::F64)),
                FieldType::new(Mutability::Var, StorageType::ValType(ValType::EXTERNREF)),
            ],
        )
        .unwrap();
        // Verify bitmasks directly on CanonTypeInfo.
        {
            let reg = engine.inner.types.read().unwrap();
            let info = reg.info(small_ty.canon_id).unwrap();
            let crate::types::CanonComposite::Struct {
                gc_ref_mask,
                ext_ref_mask,
                refs_inline,
                ..
            } = &info.composite
            else {
                panic!("expected struct");
            };
            assert!(*refs_inline);
            assert_eq!(gc_ref_mask.count_ones(), 1);
            assert_eq!(ext_ref_mask.count_ones(), 1);
            assert_eq!(*gc_ref_mask & *ext_ref_mask, 0);
        }

        // 2. Overflow struct (> 64 8-byte slots): 70 i64 fields + mutable anyref + mutable externref.
        let mut wide_fields =
            vec![FieldType::new(Mutability::Const, StorageType::ValType(ValType::I64)); 70];
        wide_fields.push(FieldType::new(
            Mutability::Var,
            StorageType::ValType(ValType::ANYREF),
        ));
        wide_fields.push(FieldType::new(
            Mutability::Var,
            StorageType::ValType(ValType::EXTERNREF),
        ));
        let wide_ty = StructType::new(&engine, wide_fields).unwrap();
        {
            let reg = engine.inner.types.read().unwrap();
            let info = reg.info(wide_ty.canon_id).unwrap();
            let crate::types::CanonComposite::Struct { refs_inline, .. } = &info.composite else {
                panic!("expected struct");
            };
            assert!(
                !*refs_inline,
                "70+ slot struct must fall back to overflow offsets"
            );
        }

        let small_pre = StructRefPre::new(&store, small_ty);
        let wide_pre = StructRefPre::new(&store, wide_ty);
        let arr_ty = ArrayType::new(&engine, FieldType::new(Mutability::Var, StorageType::I8));
        let arr_pre = ArrayRefPre::new(&store, arr_ty);

        // Allocate many Old Space objects spanning > 70 cards (> 35 KiB) to exercise
        // 64-card chunk skipping, 8-card word lane extraction, and tail cards.
        let mut holders = Vec::new();
        for i in 0..80 {
            let s = StructRef::new(
                &mut store,
                &small_pre,
                &[
                    Val::I32(i),
                    Val::AnyRef(None),
                    Val::F64(0),
                    Val::ExternRef(None),
                ],
            )
            .unwrap();
            let pad = ArrayRef::new(&mut store, &arr_pre, &Val::I32(i), 512).unwrap();
            s.set_field(&mut store, 1, pad.to_anyref().into()).unwrap();
            holders.push(s.to_owned_rooted(&mut store).unwrap());
        }
        let mut wide_init = vec![Val::I64(99); 70];
        wide_init.push(Val::AnyRef(None));
        wide_init.push(Val::ExternRef(None));
        let wide = StructRef::new(&mut store, &wide_pre, &wide_init)
            .unwrap()
            .to_owned_rooted(&mut store)
            .unwrap();
        let table = Table::new(
            &mut store,
            TableType::new(RefType::ANYREF, 2, Some(8)),
            Val::AnyRef(None),
        )
        .unwrap();

        // Promote everything to Old Space.
        store.gc(None).unwrap();
        assert!(!store.inner.tables[0].may_have_young);

        // Now write Young objects into card 0, a high card (> 64), the wide overflow struct,
        // and the host-only traced table, then force Minor GCs via nursery allocation churn.
        {
            let mut scope = RootScope::new(&mut store);
            let y0 = ArrayRef::new(&mut scope, &arr_pre, &Val::I32(41), 128).unwrap();
            let y_hi = ArrayRef::new(&mut scope, &arr_pre, &Val::I32(42), 128).unwrap();
            let y_wide = ArrayRef::new(&mut scope, &arr_pre, &Val::I32(43), 128).unwrap();
            let y_tbl = ArrayRef::new(&mut scope, &arr_pre, &Val::I32(44), 128).unwrap();
            let ext_small = ExternRef::new(&mut scope, 777u32).unwrap();
            let ext_wide = ExternRef::new(&mut scope, 888u32).unwrap();

            let h0 = holders[0].to_rooted(&mut scope);
            h0.set_field(&mut scope, 1, y0.to_anyref().into()).unwrap();
            h0.set_field(&mut scope, 3, ext_small.into()).unwrap();

            let h_hi = holders[75].to_rooted(&mut scope);
            h_hi.set_field(&mut scope, 1, y_hi.to_anyref().into())
                .unwrap();

            let w = wide.to_rooted(&mut scope);
            w.set_field(&mut scope, 70, y_wide.to_anyref().into())
                .unwrap();
            w.set_field(&mut scope, 71, ext_wide.into()).unwrap();

            table.set(&mut scope, 1, y_tbl.to_anyref().into()).unwrap();
        }
        assert!(store.inner.tables[0].may_have_young);

        let minor_before = store.gc_minor_count();
        for _ in 0..20 {
            let mut scope = RootScope::new(&mut store);
            let _ = ArrayRef::new(&mut scope, &arr_pre, &Val::I32(1), 16 * 1024).unwrap();
        }
        assert!(store.gc_minor_count() > minor_before);
        assert!(!store.inner.tables[0].may_have_young);

        // Verify all references survived Minor GC AND subsequent Major GC intact.
        store.gc(None).unwrap();
        let mut scope = RootScope::new(&mut store);
        let a0 = holders[0]
            .to_rooted(&mut scope)
            .field(&mut scope, 1)
            .unwrap()
            .unwrap_anyref()
            .unwrap()
            .as_array(&scope)
            .unwrap()
            .unwrap();
        assert_eq!(a0.get(&mut scope, 127).unwrap().i32(), Some(41));
        let e0 = holders[0]
            .to_rooted(&mut scope)
            .field(&mut scope, 3)
            .unwrap()
            .unwrap_externref()
            .unwrap();
        assert_eq!(
            e0.data(&scope).unwrap().unwrap().downcast_ref::<u32>(),
            Some(&777)
        );

        let a_hi = holders[75]
            .to_rooted(&mut scope)
            .field(&mut scope, 1)
            .unwrap()
            .unwrap_anyref()
            .unwrap()
            .as_array(&scope)
            .unwrap()
            .unwrap();
        assert_eq!(a_hi.get(&mut scope, 127).unwrap().i32(), Some(42));

        let a_wide = wide
            .to_rooted(&mut scope)
            .field(&mut scope, 70)
            .unwrap()
            .unwrap_anyref()
            .unwrap()
            .as_array(&scope)
            .unwrap()
            .unwrap();
        assert_eq!(a_wide.get(&mut scope, 127).unwrap().i32(), Some(43));
        let e_wide = wide
            .to_rooted(&mut scope)
            .field(&mut scope, 71)
            .unwrap()
            .unwrap_externref()
            .unwrap();
        assert_eq!(
            e_wide.data(&scope).unwrap().unwrap().downcast_ref::<u32>(),
            Some(&888)
        );

        let a_tbl = table
            .get(&mut scope, 1)
            .unwrap()
            .unwrap_anyref()
            .unwrap()
            .as_array(&scope)
            .unwrap()
            .unwrap();
        assert_eq!(a_tbl.get(&mut scope, 127).unwrap().i32(), Some(44));
    }
}
