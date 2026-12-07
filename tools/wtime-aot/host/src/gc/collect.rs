//! Generational copying collection, root tracing, and Wasm stack walking.

use super::safepoints::{SafepointPcCacheEntry, lookup_safepoint_cached};
use super::{
    CARD_BYTES, CARD_SHIFT, GC_HDR_KIND_FREE, HostRootSlot, IncrementalPhase,
    NURSERY_RESERVE_BYTES, OldFreeLists, SEMI_SPACE_RESERVE_BYTES, SPACE_START_PAD, StoreExnBox,
    decode_free_block_size, page_extent, record_card_first_obj_min,
};

use crate::abi::{GcStackChainNode, StoreState, decode_host_extern_slot};
use crate::config::RegisteredCodeRange;
use crate::error::GcHeapOutOfMemory;
use crate::store::StoreInner;
use crate::types::{CanonComposite, CanonTypeInfo};

use std::any::Any;
use std::collections::HashSet;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};

use wtime_aot::x64::module::{
    GC_HDR_KIND_ARRAY, GC_HDR_KIND_INTERNAL_EXTERN, GC_HDR_KIND_STRUCT, GcStorageKind,
};

/// Returns the 8-byte-aligned size in bytes of any live GC object or coalesced free block.
#[inline]
unsafe fn object_or_free_size(infos: &[CanonTypeInfo], ptr: u64, hdr: u64) -> u64 {
    match (hdr as u32) & 6 {
        GC_HDR_KIND_STRUCT => {
            let cid = (hdr as u32) >> 3;
            match &infos[cid as usize].composite {
                CanonComposite::Struct { total_bytes, .. } => u64::from(*total_bytes),
                _ => unreachable!("GC struct header has non-struct canon_id {cid}"),
            }
        }
        GC_HDR_KIND_ARRAY => {
            let cid = (hdr as u32) >> 3;
            let len = unsafe { *((ptr + 4) as *const u32) } as u64;
            let elem_sz = match &infos[cid as usize].composite {
                CanonComposite::Array { elem, .. } => u64::from(elem.store_byte_size()),
                _ => unreachable!("GC array header has non-array canon_id {cid}"),
            };
            ((8u64 + len * elem_sz) + 7) & !7
        }
        GC_HDR_KIND_INTERNAL_EXTERN => 16,
        GC_HDR_KIND_FREE => decode_free_block_size(hdr),
        other => unreachable!("corrupt GC object header kind {other} at {ptr:#x}"),
    }
}

trait GcTracer {
    unsafe fn trace_slot(&mut self, slot: *mut u64);
    fn nursery_range(&self) -> (u64, u64);
    unsafe fn evacuate_nursery_word(&mut self, ptr: u64) -> u64;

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

struct Collector<'a> {
    infos: &'a [CanonTypeInfo],
    arena_base: u64,
    /// Minor GC: `[nursery_base .. nursery_end)` only (`from_old_base == from_old_end`).
    /// Compacting copy: BOTH `[from_old_base .. from_old_end)` AND `[from_nursery_base .. from_nursery_end)`.
    from_old_base: u64,
    from_old_end: u64,
    from_nursery_base: u64,
    from_nursery_end: u64,
    to_space_start: usize,
    to_alloc: u64,
    to_scan: u64,
    to_limit: u64,
    to_card_first_obj: &'a mut Vec<u16>,
    /// Optional free-list used during Minor GC to reuse swept Old holes before bumping `to_alloc`.
    to_free_lists: Option<&'a mut OldFreeLists>,
    /// Optional scan worklist for objects promoted into free-list holes (below `to_scan`).
    scan_worklist: Option<&'a mut Vec<u64>>,
    /// Active Old-gen hardware write-watch view when incremental marking is in progress.
    write_watch: Option<(usize, usize, usize, usize, usize)>,
    /// When incremental marking is active during Minor GC, records `(new_ptr, obj_bytes, is_weak)`
    /// for every promoted Young object so it is immediately marked black/gray-at-birth.
    inc_promoted: Option<&'a mut Vec<(u64, usize, bool)>>,
    /// When incremental marking is active during Minor GC, tracks free-list addresses allocated
    /// inside `[old_base .. inc_initial_old_alloc)` so SATB page backups skip them.
    inc_newly_allocated_old: Option<&'a mut HashSet<u64>>,
    inc_initial_old_alloc: u64,
    /// Total live bytes evacuated into `to_old` during this collection.
    promoted_bytes: usize,
    /// `Some(...)` on Compacting Major GC (tracks live host `ExternRef` slots); `None` on Minor GC.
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
        record_card_first_obj_min(self.to_card_first_obj, self.to_space_start, new_ptr);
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
        let obj_bytes = unsafe { object_or_free_size(self.infos, old_ptr, hdr) };

        let from_free_list = if let Some(fl) = self.to_free_lists.as_deref_mut() {
            fl.alloc(
                obj_bytes as usize,
                self.to_card_first_obj,
                self.to_space_start,
                self.write_watch,
            )
        } else {
            None
        };
        let new_ptr = if let Some(p) = from_free_list {
            if let Some(newly) = self.inc_newly_allocated_old.as_deref_mut()
                && p < self.inc_initial_old_alloc
            {
                newly.insert(p);
            }
            if let Some(wl) = self.scan_worklist.as_deref_mut() {
                wl.push(p);
            }
            p
        } else {
            assert!(
                self.to_alloc + obj_bytes <= self.to_limit,
                "GC evacuation exceeded its reserved source footprint"
            );
            let p = self.to_alloc;
            self.to_alloc += obj_bytes;
            p
        };
        if let Some((slot_idx, old_start, old_len, card_start, card_len)) = self.write_watch {
            unsafe {
                crate::signal::unprotect_gc_write_watch_range(
                    slot_idx,
                    old_start,
                    old_len,
                    card_start,
                    card_len,
                    new_ptr as usize,
                    obj_bytes as usize,
                );
            }
        }
        self.promoted_bytes += obj_bytes as usize;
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
        let is_weak_table = kind == GC_HDR_KIND_ARRAY
            && ((!self.from_weak_tables.is_empty() && self.from_weak_tables.contains(&old_ptr))
                || self
                    .from_weak_tables_extra
                    .is_some_and(|extra| !extra.is_empty() && extra.contains(&old_ptr)));
        if is_weak_table && self.live_weak_table_set.insert(new_ptr) {
            self.live_weak_tables.push(new_ptr);
        }
        if let Some(inc_promoted) = self.inc_promoted.as_deref_mut() {
            inc_promoted.push((new_ptr, obj_bytes as usize, is_weak_table));
        }
        new_ptr
    }

    #[inline]
    unsafe fn trace_slot_inner(&mut self, slot: *mut u64) {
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

    #[inline]
    unsafe fn trace_compressed_slot(&mut self, slot: *mut u32) {
        let raw = unsafe { *slot };
        if raw == 0 || (raw & 1) != 0 {
            return;
        }
        let v = super::decode_compressed_slot_word(self.arena_base, raw);
        if self.in_from(v) {
            let nv = unsafe { self.evacuate(v) };
            unsafe { *slot = super::encode_heap_ref(self.arena_base, nv) };
        } else {
            self.mark_extern_word(v);
        }
    }

    /// Traces all `GcRef`/`ExternRef` fields of one object at `obj` (skipping WeakMap tables and
    /// coalesced free blocks) and returns its 8-byte-aligned size in bytes.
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
                                    self.trace_compressed_slot(
                                        (obj + 8 + u64::from(slot) * 4) as *mut u32,
                                    );
                                }
                            }
                        } else {
                            for &off in gc_ref_offs {
                                unsafe {
                                    self.trace_compressed_slot((obj + u64::from(off)) as *mut u32)
                                };
                            }
                            for &off in ext_ref_offs {
                                unsafe {
                                    self.trace_compressed_slot((obj + u64::from(off)) as *mut u32)
                                };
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
                let obj_bytes = ((8u64 + len * u64::from(elem.store_byte_size())) + 7) & !7;
                // Registered WeakMap reference arrays are NOT strongly traced during BFS / card scan;
                // their `(key, value)` pairs are resolved in the ephemeron fixed-point loop!
                if matches!(elem, GcStorageKind::GcRef | GcStorageKind::ExternRef)
                    && (self.live_weak_table_set.is_empty()
                        || !self.live_weak_table_set.contains(&obj))
                {
                    for i in 0..len {
                        unsafe { self.trace_compressed_slot((obj + 8 + i * 4) as *mut u32) };
                    }
                }
                obj_bytes
            }
            GC_HDR_KIND_INTERNAL_EXTERN => {
                let payload = unsafe { *((obj + 8) as *const u64) };
                self.mark_extern_word(payload);
                16
            }
            GC_HDR_KIND_FREE => decode_free_block_size(hdr),
            other => unreachable!("corrupt scanned GC object kind {other}"),
        }
    }

    /// Drains both the free-list promotion worklist and Cheney BFS `[to_scan .. to_alloc)` to quiescence.
    unsafe fn scan_to_completion(&mut self) {
        loop {
            let mut did_work = false;
            while let Some(obj) = self.scan_worklist.as_deref_mut().and_then(Vec::pop) {
                did_work = true;
                let _ = unsafe { self.scan_object_fields(obj) };
            }
            while self.to_scan < self.to_alloc {
                did_work = true;
                let obj = self.to_scan;
                let sz = unsafe { self.scan_object_fields(obj) };
                self.to_scan += sz;
            }
            if !did_work {
                break;
            }
        }
    }
}

impl GcTracer for Collector<'_> {
    #[inline]
    unsafe fn trace_slot(&mut self, slot: *mut u64) {
        unsafe { self.trace_slot_inner(slot) }
    }

    #[inline]
    fn nursery_range(&self) -> (u64, u64) {
        (self.from_nursery_base, self.from_nursery_end)
    }

    #[inline]
    unsafe fn evacuate_nursery_word(&mut self, ptr: u64) -> u64 {
        unsafe { self.evacuate(ptr) }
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
unsafe fn trace_all_strong_roots<T: GcTracer>(
    col: &mut T,
    state: &StoreState,
    instances: &[crate::store::InstanceData],
    standalone_globals: &mut [crate::store::StandaloneGlobalData],
    tables: &[crate::store::DynamicTableData],
    host_roots: &mut [HostRootSlot],
    exn_objects: &[StoreExnBox],
    conts: &mut crate::cont::ContArena,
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
                let (nbase, nend) = col.nursery_range();
                for slot in slice {
                    let v = *slot;
                    if v >= nbase && v < nend && (v & 7) == 0 {
                        *slot = unsafe { col.evacuate_nursery_word(v) };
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

    // (i) Live Wasm stack-switching continuations (bound args + suspended fiber stacks).
    if !conts.is_empty() {
        unsafe {
            conts.visit_roots(|root| match root {
                crate::cont::ContRoot::Slot(slot) => col.trace_slot(slot),
                crate::cont::ContRoot::StackSegment {
                    paused_ret_rsp,
                    stop_rsp,
                } => col.walk_stack_segment(code_ranges, &mut pc_cache, paused_ret_rsp, stop_rsp),
            });
        }
    }
}

/// Scans all objects starting in dirty Old Space card `card_idx`.
///
/// When `sweep_filter` is `Some((old_base, sweep_cursor, sweep_end, mark_bits))` (i.e. a Minor GC
/// occurred mid-`IncrementalPhase::Sweeping`), any unmarked dead object in the unswept region
/// `[sweep_cursor .. sweep_end)` is skipped without reading its fields, because dead objects may
/// retain stale pre-Remark Nursery pointers.
#[inline(always)]
unsafe fn scan_dirty_old_card(
    col: &mut Collector<'_>,
    old_space_start: usize,
    old_alloc_before: u64,
    card_idx: usize,
    sweep_filter: Option<(u64, u64, u64, &[u64])>,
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
            if let Some((old_base, sweep_cursor, sweep_end, mark_bits)) = sweep_filter
                && p >= sweep_cursor
                && p < sweep_end
            {
                let hdr = unsafe { *(p as *const u64) };
                let bit = ((p - old_base) >> 3) as usize;
                let marked = ((hdr as u32) & 6) != GC_HDR_KIND_FREE
                    && (mark_bits[bit >> 6] & (1u64 << (bit & 63))) != 0;
                if !marked {
                    p += unsafe { object_or_free_size(col.infos, p, hdr) };
                    continue;
                }
            }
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
    let mut old_free_lists = std::mem::replace(&mut store.gc.old_free_lists, OldFreeLists::new());
    let mut scan_worklist = std::mem::take(&mut store.gc.gc_scan_worklist);
    scan_worklist.clear();
    let inc_mark_active = store.gc.mark_phase_active;
    let sweep_mark_bits = if store.gc.inc_phase == IncrementalPhase::Sweeping {
        Some((
            old_base,
            store.gc.inc_sweep_cursor,
            store.gc.inc_sweep_end,
            std::mem::take(&mut store.gc.old_mark_bits),
        ))
    } else {
        None
    };
    let inc_initial_old_alloc = store.gc.inc_initial_old_alloc;
    let write_watch = store.gc.active_write_watch_view();
    let mut inc_newly_allocated_old = std::mem::take(&mut store.gc.inc_newly_allocated_old);
    let mut inc_promoted: Vec<(u64, usize, bool)> = Vec::new();
    let mut inc_dirty_cards_local: Vec<usize> = Vec::new();

    let mut col = Collector {
        infos: &types_snap,
        arena_base: store.gc.arena_base as u64,
        from_old_base: 0,
        from_old_end: 0,
        from_nursery_base: nursery_base,
        from_nursery_end: nursery_end,
        to_space_start: old_space_start,
        to_alloc: old_alloc_before,
        to_scan: old_alloc_before,
        to_limit: old_limit,
        to_card_first_obj: &mut card_first_obj,
        to_free_lists: Some(&mut old_free_lists),
        scan_worklist: Some(&mut scan_worklist),
        write_watch,
        inc_promoted: inc_mark_active.then_some(&mut inc_promoted),
        inc_newly_allocated_old: inc_mark_active.then_some(&mut inc_newly_allocated_old),
        inc_initial_old_alloc,
        promoted_bytes: 0,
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
            &mut store.conts,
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
    let sweep_filter = sweep_mark_bits
        .as_ref()
        .map(|(ob, cur, end, bits)| (*ob, *cur, *end, bits.as_slice()));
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
                        if inc_mark_active {
                            inc_dirty_cards_local.push(c + lane);
                        }
                        unsafe {
                            scan_dirty_old_card(
                                &mut col,
                                old_space_start,
                                old_alloc_before,
                                c + lane,
                                sweep_filter,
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
                    if inc_mark_active {
                        inc_dirty_cards_local.push(c + lane);
                    }
                    unsafe {
                        scan_dirty_old_card(
                            &mut col,
                            old_space_start,
                            old_alloc_before,
                            c + lane,
                            sweep_filter,
                        );
                    }
                }
            }
            c += 8;
        }
        while c < old_card_dirty_limit {
            if unsafe { *card_base.add(c) } != 0 {
                unsafe { *card_base.add(c) = 0 };
                if inc_mark_active {
                    inc_dirty_cards_local.push(c);
                }
                unsafe {
                    scan_dirty_old_card(
                        &mut col,
                        old_space_start,
                        old_alloc_before,
                        c,
                        sweep_filter,
                    );
                }
            }
            c += 1;
        }
    }

    // 3. Drain Cheney BFS for newly promoted Young objects `[old_alloc_before .. to_alloc)`.
    unsafe { col.scan_to_completion() };

    // 3b. If incremental marking is active with pre-write SATB page backups, evacuate any Young
    //     Nursery pointers recorded in newly backed-up Old pages BEFORE Nursery is reset so SATB
    //     Remark never sees a stale Nursery address.
    if inc_mark_active
        && let Some(slot_idx) = store.gc.inc_write_watch_slot
        && store.gc.inc_backup_page_sz > 0
        && !store.gc.inc_backup_buf.is_empty()
    {
        let page_sz = store.gc.inc_backup_page_sz;
        let mut cursor = store.gc.inc_backup_nursery_valid_from;
        loop {
            let (saved_count, _) = crate::signal::gc_write_watch_saved_progress(slot_idx);
            if cursor >= saved_count {
                break;
            }
            for bi in cursor..saved_count {
                let page_base = store.gc.inc_saved_page_addrs[bi].load(Ordering::Acquire);
                if page_base == 0 {
                    continue;
                }
                let page_bytes = &store.gc.inc_backup_buf[bi * page_sz..(bi + 1) * page_sz];
                let mut young_words = Vec::new();
                {
                    let newly_ref = col
                        .inc_newly_allocated_old
                        .as_deref()
                        .expect("inc_newly_allocated_old active");
                    unsafe {
                        visit_backup_page_snapshot_fields(
                            col.infos,
                            col.arena_base,
                            col.to_card_first_obj,
                            old_space_start,
                            old_base,
                            inc_initial_old_alloc,
                            newly_ref,
                            col.live_weak_table_set,
                            page_base,
                            page_bytes,
                            |_| true,
                            |w| {
                                if w != 0 && (w & 1) == 0 && col.in_from(w) {
                                    young_words.push(w);
                                }
                            },
                        );
                    }
                }
                for w in young_words {
                    let _ = unsafe { col.evacuate(w) };
                }
                unsafe { col.scan_to_completion() };
            }
            cursor = saved_count;
        }
        store.gc.inc_backup_nursery_valid_from = cursor;
    }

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
                    let key_slot = (arr_ptr + 8 + (p * 8) as u64) as *mut u32;
                    let val_slot = (arr_ptr + 8 + (p * 8 + 4) as u64) as *mut u32;
                    let k_raw = unsafe { *key_slot };
                    if k_raw == 0 {
                        continue;
                    }
                    let k = super::decode_compressed_slot_word(col.arena_base, k_raw);
                    if col.in_from(k) {
                        if let Some(k_fwd) = unsafe { col.forwarded_addr(k) } {
                            unsafe { *key_slot = super::encode_heap_ref(col.arena_base, k_fwd) };
                            let v_raw = unsafe { *val_slot };
                            let v = super::decode_compressed_slot_word(col.arena_base, v_raw);
                            if v != 0 && (v & 1) == 0 && col.in_from(v) {
                                let was_fwd = unsafe { col.forwarded_addr(v).is_some() };
                                let nv = unsafe { col.evacuate(v) };
                                unsafe { *val_slot = super::encode_heap_ref(col.arena_base, nv) };
                                if !was_fwd {
                                    progress = true;
                                    unsafe { col.scan_to_completion() };
                                }
                            }
                        }
                    } else {
                        // Key is in Old Space or is an i31 (alive during Minor GC).
                        let v_raw = unsafe { *val_slot };
                        let v = super::decode_compressed_slot_word(col.arena_base, v_raw);
                        if v != 0 && (v & 1) == 0 && col.in_from(v) {
                            let was_fwd = unsafe { col.forwarded_addr(v).is_some() };
                            let nv = unsafe { col.evacuate(v) };
                            unsafe { *val_slot = super::encode_heap_ref(col.arena_base, nv) };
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
            let key_slot = (arr_ptr + 8 + (p * 8) as u64) as *mut u32;
            let val_slot = (arr_ptr + 8 + (p * 8 + 4) as u64) as *mut u32;
            let k_raw = unsafe { *key_slot };
            if k_raw != 0 {
                let k = super::decode_compressed_slot_word(col.arena_base, k_raw);
                if col.in_from(k) {
                    unsafe {
                        *key_slot = 0;
                        *val_slot = 0;
                    }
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
    let promoted_bytes = col.promoted_bytes;
    let _ = col;
    drop(types_snap);

    if let Some((_, _, _, bits)) = sweep_mark_bits {
        store.gc.old_mark_bits = bits;
    }
    store.gc.inc_newly_allocated_old = inc_newly_allocated_old;
    store.gc.old_card_first_obj = card_first_obj;
    store.gc.old_free_lists = old_free_lists;
    scan_worklist.clear();
    store.gc.gc_scan_worklist = scan_worklist;
    store.gc.old_alloc_ptr = final_old_alloc;
    store.gc.old_live_bytes += promoted_bytes;
    let old_end_dirty = page_extent((final_old_alloc as usize) - old_space_start);
    let dirty_slot = store.gc.old_dirty_mut(old_is_b);
    if old_end_dirty > *dirty_slot {
        *dirty_slot = old_end_dirty;
    }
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

    // Preserve tri-color / SATB invariants across Minor GC promotions during an active
    // incremental mark cycle: retain cleared dirty cards and mark every newly promoted Old object.
    if inc_mark_active {
        store.gc.inc_dirty_cards.extend(inc_dirty_cards_local);
        for (new_ptr, obj_bytes, is_weak) in inc_promoted {
            store
                .gc
                .prepare_old_write_for_incremental(new_ptr, obj_bytes);
            store.gc.mark_old_for_incremental(new_ptr, obj_bytes);
            if is_weak && store.gc.inc_live_weak_table_set.insert(new_ptr) {
                store.gc.inc_live_weak_tables.push(new_ptr);
            }
        }
    }

    // When opt-in incremental marking/sweeping is enabled and Old-gen occupancy exceeds 50% of cap
    // (or an incremental marking/sweeping cycle is already active), amortize one bounded slice on Minor GC!
    if store.engine.config().incremental_gc_marking
        && (store.gc.is_incremental_active() || store.gc.old_live_bytes > store.gc.old_cap / 2)
    {
        let budget = store.engine.config().incremental_gc_mark_slice_objects;
        let _ = unsafe { incremental_mark_step(store, budget, gc_call_ret_rsp, req_usize as u64) };
    }
}

/// Full stop-the-world compacting Cheney Major GC (used for `StoreSnapshot` capture to emit a
/// 100% dense heap image, and as a rare defragmentation fallback if Old-gen fragmentation ever
/// prevents fitting a budget-compliant request).
pub(crate) unsafe fn compact_for_snapshot(
    store: &mut StoreInner,
) -> std::result::Result<(), GcHeapOutOfMemory<()>> {
    store.drain_dropped_owned_roots();
    if store.gc.arena_base == 0 {
        return Ok(());
    }
    if store.gc.inc_phase == IncrementalPhase::Sweeping {
        unsafe { finish_incremental_sweep(store) };
    }
    store.gc.abort_incremental_mark();
    store.interrupt.restore_all_rw();
    unsafe { collect_major_copying(store, 0, 0, true, false) }
}

unsafe fn collect_major_copying(
    store: &mut StoreInner,
    req_bytes: u64,
    gc_call_ret_rsp: u64,
    reclaim_old: bool,
    alloc_in_old: bool,
) -> std::result::Result<(), GcHeapOutOfMemory<()>> {
    store.gc.abort_incremental_mark();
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
        arena_base: store.gc.arena_base as u64,
        from_old_base,
        from_old_end,
        from_nursery_base: nursery_base,
        from_nursery_end,
        to_space_start,
        to_alloc: to_base,
        to_scan: to_base,
        to_limit: to_base + target_cap as u64,
        to_card_first_obj: &mut new_card_first_obj,
        to_free_lists: None,
        scan_worklist: None,
        write_watch: None,
        inc_promoted: None,
        inc_newly_allocated_old: None,
        inc_initial_old_alloc: 0,
        promoted_bytes: 0,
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
            &mut store.conts,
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
                let key_slot = (arr_ptr + 8 + (p * 8) as u64) as *mut u32;
                let val_slot = (arr_ptr + 8 + (p * 8 + 4) as u64) as *mut u32;
                let k_raw = unsafe { *key_slot };
                if k_raw == 0 {
                    continue;
                }
                let k = super::decode_compressed_slot_word(col.arena_base, k_raw);
                if col.in_from(k) {
                    if let Some(k_fwd) = unsafe { col.forwarded_addr(k) } {
                        unsafe { *key_slot = super::encode_heap_ref(col.arena_base, k_fwd) };
                        let v_raw = unsafe { *val_slot };
                        let v = super::decode_compressed_slot_word(col.arena_base, v_raw);
                        if v != 0 && (v & 1) == 0 && col.in_from(v) {
                            let was_fwd = unsafe { col.forwarded_addr(v).is_some() };
                            let nv = unsafe { col.evacuate(v) };
                            unsafe { *val_slot = super::encode_heap_ref(col.arena_base, nv) };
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
                    let v_raw = unsafe { *val_slot };
                    let v = super::decode_compressed_slot_word(col.arena_base, v_raw);
                    if v != 0 && (v & 1) == 0 && col.in_from(v) {
                        let was_fwd = unsafe { col.forwarded_addr(v).is_some() };
                        let nv = unsafe { col.evacuate(v) };
                        unsafe { *val_slot = super::encode_heap_ref(col.arena_base, nv) };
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
            let key_slot = (arr_ptr + 8 + (p * 8) as u64) as *mut u32;
            let val_slot = (arr_ptr + 8 + (p * 8 + 4) as u64) as *mut u32;
            let k_raw = unsafe { *key_slot };
            if k_raw != 0 {
                let k = super::decode_compressed_slot_word(col.arena_base, k_raw);
                if col.in_from(k) {
                    unsafe {
                        *key_slot = 0;
                        *val_slot = 0;
                    }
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
    store.gc.old_live_bytes = (final_alloc - to_base) as usize;
    store.gc.old_free_lists.clear();
    let to_dirty = page_extent((final_alloc as usize) - to_space_start);
    let to_dirty_slot = store.gc.old_dirty_mut(to_is_b);
    if to_dirty > *to_dirty_slot {
        *to_dirty_slot = to_dirty;
    }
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
    let req_usize = usize::try_from(req_bytes).unwrap_or(usize::MAX);
    let nursery_init = store.gc.nursery_init_cap.min(heap_cap_usize);
    let cur_old_cap = store.gc.old_cap;
    let req_old = if alloc_in_old { req_usize } else { 0 };
    let old_goal = live_usize
        .saturating_mul(2)
        .max(live_usize.saturating_add(nursery_init))
        .max(live_usize.saturating_add(req_old))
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

    let nursery_req = if alloc_in_old { 0 } else { req_usize };
    let max_nursery = (NURSERY_RESERVE_BYTES - 4096).min(heap_cap_usize);
    if nursery_req > max_nursery {
        return Err(GcHeapOutOfMemory::new((), req_bytes));
    }
    let desired_nursery = ((nursery_req.max(nursery_init) + 4095) & !4095).min(max_nursery);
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
            crate::memory::reset_private_pages(
                store.gc.nursery_start() as *mut std::ffi::c_void,
                len,
            );
        }
        store.gc.nursery_dirty = 0;
    }
    store.state.gc_alloc_limit = store.gc.nursery_limit();

    Ok(())
}

// =========================================================================
// In-Place Mark-Sweep Old-Gen Major GC (Bit-per-8B Mark Bitmap + Free-List)
// =========================================================================

struct MarkSweepCollector<'a> {
    infos: &'a [CanonTypeInfo],
    arena_base: u64,
    old_space_start: usize,
    old_base: u64,
    old_alloc: u64,
    old_limit: u64,
    from_nursery_base: u64,
    from_nursery_end: u64,
    mark_bits: &'a mut [u64],
    worklist: &'a mut Vec<u64>,
    old_free_lists: &'a mut OldFreeLists,
    scratch_card_first_obj: &'a mut Vec<u16>,
    extern_live: &'a mut [bool],
    prev_old_weak_tables: &'a HashSet<u64>,
    prev_young_weak_tables: &'a HashSet<u64>,
    live_weak_tables: &'a mut Vec<u64>,
    live_weak_table_set: &'a mut HashSet<u64>,
}

impl<'a> MarkSweepCollector<'a> {
    #[inline]
    fn in_nursery(&self, ptr: u64) -> bool {
        (ptr & 7) == 0 && ptr >= self.from_nursery_base && ptr < self.from_nursery_end
    }

    #[inline]
    fn in_old(&self, ptr: u64) -> bool {
        (ptr & 7) == 0 && ptr >= self.old_base && ptr < self.old_alloc
    }

    #[inline]
    fn is_old_marked(&self, ptr: u64) -> bool {
        let bit = ((ptr - self.old_base) >> 3) as usize;
        (self.mark_bits[bit >> 6] & (1u64 << (bit & 63))) != 0
    }

    #[inline]
    fn set_old_marked(&mut self, ptr: u64) -> bool {
        let bit = ((ptr - self.old_base) >> 3) as usize;
        let word = &mut self.mark_bits[bit >> 6];
        let mask = 1u64 << (bit & 63);
        let was = (*word & mask) != 0;
        *word |= mask;
        !was
    }

    #[inline]
    fn mark_extern_word(&mut self, word: u64) {
        if let Some(slot) = decode_host_extern_slot(word)
            && let Some(flag) = self.extern_live.get_mut(slot as usize)
        {
            *flag = true;
        }
    }

    #[inline]
    unsafe fn is_alive(&self, ptr: u64) -> Option<u64> {
        if self.in_nursery(ptr) {
            let hdr = unsafe { *(ptr as *const u64) };
            if (hdr & 1) != 0 { Some(hdr & !1) } else { None }
        } else if self.in_old(ptr) {
            if self.is_old_marked(ptr) {
                Some(ptr)
            } else {
                None
            }
        } else {
            None
        }
    }

    /// Marks an Old object in place or evacuates a Young Nursery object into active Old Space.
    unsafe fn mark_or_evacuate(&mut self, ptr: u64) -> u64 {
        if self.in_nursery(ptr) {
            let hdr = unsafe { *(ptr as *const u64) };
            if (hdr & 1) != 0 {
                return hdr & !1;
            }
            let kind = (hdr as u32) & 6;
            let obj_bytes = unsafe { object_or_free_size(self.infos, ptr, hdr) };
            let new_ptr = if let Some(p) = self.old_free_lists.alloc(
                obj_bytes as usize,
                self.scratch_card_first_obj,
                self.old_space_start,
                None,
            ) {
                p
            } else {
                assert!(
                    self.old_alloc + obj_bytes <= self.old_limit,
                    "Mark-Sweep nursery evacuation exceeded reserved Old Space headroom"
                );
                let p = self.old_alloc;
                self.old_alloc += obj_bytes;
                p
            };
            unsafe {
                std::ptr::copy_nonoverlapping(
                    ptr as *const u8,
                    new_ptr as *mut u8,
                    obj_bytes as usize,
                );
                *(ptr as *mut u64) = new_ptr | 1;
            }
            record_card_first_obj_min(self.scratch_card_first_obj, self.old_space_start, new_ptr);
            let newly = self.set_old_marked(new_ptr);
            debug_assert!(newly, "evacuated nursery object landed on marked slot");
            self.worklist.push(new_ptr);
            if kind == GC_HDR_KIND_ARRAY
                && !self.prev_young_weak_tables.is_empty()
                && self.prev_young_weak_tables.contains(&ptr)
                && self.live_weak_table_set.insert(new_ptr)
            {
                self.live_weak_tables.push(new_ptr);
            }
            return new_ptr;
        }

        if self.in_old(ptr) {
            if self.set_old_marked(ptr) {
                self.worklist.push(ptr);
                if !self.prev_old_weak_tables.is_empty()
                    && self.prev_old_weak_tables.contains(&ptr)
                    && self.live_weak_table_set.insert(ptr)
                {
                    self.live_weak_tables.push(ptr);
                }
            }
            return ptr;
        }

        self.mark_extern_word(ptr);
        ptr
    }

    #[inline]
    unsafe fn trace_slot_inner(&mut self, slot: *mut u64) {
        let v = unsafe { *slot };
        if v == 0 || (v & 1) != 0 {
            return;
        }
        let nv = unsafe { self.mark_or_evacuate(v) };
        if nv != v {
            unsafe { *slot = nv };
        }
    }

    #[inline]
    unsafe fn trace_compressed_slot(&mut self, slot: *mut u32) {
        let raw = unsafe { *slot };
        if raw == 0 || (raw & 1) != 0 {
            return;
        }
        let v = super::decode_compressed_slot_word(self.arena_base, raw);
        let nv = unsafe { self.mark_or_evacuate(v) };
        if nv != v {
            unsafe { *slot = super::encode_heap_ref(self.arena_base, nv) };
        }
    }

    unsafe fn scan_object_fields(&mut self, obj: u64) {
        let hdr = unsafe { *(obj as *const u64) };
        let kind = (hdr as u32) & 6;
        match kind {
            GC_HDR_KIND_STRUCT => {
                let cid = (hdr as u32) >> 3;
                match &self.infos[cid as usize].composite {
                    CanonComposite::Struct {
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
                                    self.trace_compressed_slot(
                                        (obj + 8 + u64::from(slot) * 4) as *mut u32,
                                    );
                                }
                            }
                        } else {
                            for &off in gc_ref_offs {
                                unsafe {
                                    self.trace_compressed_slot((obj + u64::from(off)) as *mut u32)
                                };
                            }
                            for &off in ext_ref_offs {
                                unsafe {
                                    self.trace_compressed_slot((obj + u64::from(off)) as *mut u32)
                                };
                            }
                        }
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
                if matches!(elem, GcStorageKind::GcRef | GcStorageKind::ExternRef)
                    && (self.live_weak_table_set.is_empty()
                        || !self.live_weak_table_set.contains(&obj))
                {
                    for i in 0..len {
                        unsafe { self.trace_compressed_slot((obj + 8 + i * 4) as *mut u32) };
                    }
                }
            }
            GC_HDR_KIND_INTERNAL_EXTERN => {
                let payload = unsafe { *((obj + 8) as *const u64) };
                self.mark_extern_word(payload);
            }
            other => unreachable!("corrupt marked GC object kind {other} at {obj:#x}"),
        }
    }

    unsafe fn drain_worklist(&mut self) {
        while let Some(obj) = self.worklist.pop() {
            unsafe { self.scan_object_fields(obj) };
        }
    }
}

impl GcTracer for MarkSweepCollector<'_> {
    #[inline]
    unsafe fn trace_slot(&mut self, slot: *mut u64) {
        unsafe { self.trace_slot_inner(slot) }
    }

    #[inline]
    fn nursery_range(&self) -> (u64, u64) {
        (self.from_nursery_base, self.from_nursery_end)
    }

    #[inline]
    unsafe fn evacuate_nursery_word(&mut self, ptr: u64) -> u64 {
        unsafe { self.mark_or_evacuate(ptr) }
    }
}

/// Full stop-the-world In-Place Mark-Sweep Major GC over the active Old Space:
/// - Evacuates live Young Nursery objects into active Old Space (reusing free-list blocks first),
/// - Marks live Old Space objects in place using a compact bit-per-8B bitmap (zero Old-gen copying!),
/// - Sweeps dead Old objects in place with adjacent-block coalescing into `OldFreeLists`,
/// - Shrinks `old_alloc_ptr` and returns freed tail + large interior pages via `madvise(MADV_DONTNEED)`,
/// - Rebuilds `old_card_first_obj` cleanly and keeps peak RSS near `~1x` live Old-gen!
///
/// If an incremental tri-color SATB marking cycle is currently active, completes that cycle via
/// STW Remark + Sweep rather than discarding already-completed incremental marking work.
pub(super) unsafe fn collect_major_mark_sweep(
    store: &mut StoreInner,
    req_bytes: u64,
    gc_call_ret_rsp: u64,
    reclaim_old: bool,
    alloc_in_old: bool,
) -> std::result::Result<(), GcHeapOutOfMemory<()>> {
    if store.gc.inc_phase == IncrementalPhase::Sweeping {
        unsafe { finish_incremental_sweep(store) };
    }
    let resume_incremental = store.gc.mark_phase_active;
    if resume_incremental {
        store.gc.inc_slices_completed = store.gc.inc_slices_completed.saturating_add(1);
    }
    unsafe {
        collect_major_mark_sweep_inner(
            store,
            req_bytes,
            gc_call_ret_rsp,
            reclaim_old,
            alloc_in_old,
            resume_incremental,
            false,
        )
    }
}

/// Non-moving tri-color marker used during incremental marking slices (before STW Remark).
///
/// Marks Old-gen objects in place in `old_mark_bits`, pushes newly discovered Old-gen objects
/// onto `inc_mark_stack`, and traverses through any live Nursery objects (via a local visited
/// set, without moving them) to discover Old-gen pointers reachable through the Nursery.
struct IncrementalMarker<'a> {
    infos: &'a [CanonTypeInfo],
    arena_base: u64,
    old_base: u64,
    old_alloc: u64,
    nursery_base: u64,
    nursery_end: u64,
    mark_bits: &'a mut [u64],
    worklist: &'a mut Vec<u64>,
    extern_live: &'a mut Vec<bool>,
    old_weak_table_set: &'a HashSet<u64>,
    young_weak_tables: &'a HashSet<u64>,
    live_weak_tables: &'a mut Vec<u64>,
    live_weak_table_set: &'a mut HashSet<u64>,
    visited_nursery: HashSet<u64>,
    nursery_worklist: Vec<u64>,
}

impl<'a> IncrementalMarker<'a> {
    #[inline]
    fn in_old(&self, ptr: u64) -> bool {
        (ptr & 7) == 0 && ptr >= self.old_base && ptr < self.old_alloc
    }

    #[inline]
    fn in_nursery(&self, ptr: u64) -> bool {
        (ptr & 7) == 0 && ptr >= self.nursery_base && ptr < self.nursery_end
    }

    #[inline]
    fn set_old_marked(&mut self, ptr: u64) -> bool {
        let bit = ((ptr - self.old_base) >> 3) as usize;
        let idx = bit >> 6;
        if idx >= self.mark_bits.len() {
            return false;
        }
        let word = &mut self.mark_bits[idx];
        let mask = 1u64 << (bit & 63);
        let was = (*word & mask) != 0;
        *word |= mask;
        !was
    }

    #[inline]
    fn mark_extern_word(&mut self, word: u64) {
        if let Some(slot) = decode_host_extern_slot(word) {
            let idx = slot as usize;
            if idx >= self.extern_live.len() {
                self.extern_live.resize(idx + 1, false);
            }
            self.extern_live[idx] = true;
        }
    }

    #[inline]
    unsafe fn mark_word(&mut self, v: u64) {
        if v == 0 || (v & 1) != 0 {
            return;
        }
        if self.in_old(v) {
            let hdr = unsafe { *(v as *const u64) };
            if ((hdr as u32) & 6) == GC_HDR_KIND_FREE {
                return;
            }
            if self.set_old_marked(v) {
                self.worklist.push(v);
                if !self.old_weak_table_set.is_empty()
                    && self.old_weak_table_set.contains(&v)
                    && self.live_weak_table_set.insert(v)
                {
                    self.live_weak_tables.push(v);
                }
            }
        } else if self.in_nursery(v) {
            if self.visited_nursery.insert(v) {
                self.nursery_worklist.push(v);
            }
        } else {
            self.mark_extern_word(v);
        }
    }

    unsafe fn scan_object_fields_non_moving(&mut self, obj: u64, is_nursery: bool) {
        let hdr = unsafe { *(obj as *const u64) };
        let kind = (hdr as u32) & 6;
        match kind {
            GC_HDR_KIND_STRUCT => {
                let cid = (hdr as u32) >> 3;
                match &self.infos[cid as usize].composite {
                    CanonComposite::Struct {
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
                                let raw =
                                    unsafe { *((obj + 8 + u64::from(slot) * 4) as *const u32) };
                                let v = super::decode_compressed_slot_word(self.arena_base, raw);
                                unsafe { self.mark_word(v) };
                            }
                        } else {
                            for &off in gc_ref_offs {
                                let raw = unsafe { *((obj + u64::from(off)) as *const u32) };
                                let v = super::decode_compressed_slot_word(self.arena_base, raw);
                                unsafe { self.mark_word(v) };
                            }
                            for &off in ext_ref_offs {
                                let raw = unsafe { *((obj + u64::from(off)) as *const u32) };
                                let v = super::decode_compressed_slot_word(self.arena_base, raw);
                                unsafe { self.mark_word(v) };
                            }
                        }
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
                let skip_weak = if is_nursery {
                    !self.young_weak_tables.is_empty() && self.young_weak_tables.contains(&obj)
                } else {
                    (!self.live_weak_table_set.is_empty()
                        && self.live_weak_table_set.contains(&obj))
                        || (!self.old_weak_table_set.is_empty()
                            && self.old_weak_table_set.contains(&obj))
                };
                if !is_nursery
                    && !self.old_weak_table_set.is_empty()
                    && self.old_weak_table_set.contains(&obj)
                    && self.live_weak_table_set.insert(obj)
                {
                    self.live_weak_tables.push(obj);
                }
                if matches!(elem, GcStorageKind::GcRef | GcStorageKind::ExternRef) && !skip_weak {
                    for i in 0..len {
                        let raw = unsafe { *((obj + 8 + i * 4) as *const u32) };
                        let v = super::decode_compressed_slot_word(self.arena_base, raw);
                        unsafe { self.mark_word(v) };
                    }
                }
            }
            GC_HDR_KIND_INTERNAL_EXTERN => {
                let payload = unsafe { *((obj + 8) as *const u64) };
                self.mark_extern_word(payload);
            }
            GC_HDR_KIND_FREE => {}
            other => {
                unreachable!("corrupt incrementally marked GC object kind {other} at {obj:#x}")
            }
        }
    }

    unsafe fn drain_nursery_reachability(&mut self) {
        while let Some(nobj) = self.nursery_worklist.pop() {
            unsafe { self.scan_object_fields_non_moving(nobj, true) };
        }
    }
}

impl GcTracer for IncrementalMarker<'_> {
    #[inline]
    unsafe fn trace_slot(&mut self, slot: *mut u64) {
        let v = unsafe { *slot };
        unsafe { self.mark_word(v) };
    }

    #[inline]
    fn nursery_range(&self) -> (u64, u64) {
        (self.nursery_base, self.nursery_end)
    }

    #[inline]
    unsafe fn evacuate_nursery_word(&mut self, ptr: u64) -> u64 {
        unsafe { self.mark_word(ptr) };
        ptr
    }
}

/// Starts a fresh incremental tri-color SATB Major GC marking cycle, seeding `inc_mark_stack`
/// from all strong roots and arming Old-gen page write-watch to catch Wasm Old-to-Old mutations.
unsafe fn start_incremental_mark(store: &mut StoreInner, gc_call_ret_rsp: u64) {
    store.drain_dropped_owned_roots();
    store.interrupt.restore_all_rw();
    store.sync_type_descs();
    store.sync_pinned_code_ranges();

    let old_is_b = store.gc.old_active_is_b;
    let old_space_start = store.gc.old_space_start(old_is_b);
    let old_base = store.gc.old_base(old_is_b);
    let old_alloc = store.gc.old_alloc_ptr;
    let nursery_base = store.gc.nursery_base();
    let nursery_end = store.state.gc_alloc_ptr;

    let cover_bytes = ((old_alloc - old_base) as usize).max(store.gc.old_cap);
    let granules = (cover_bytes + 7) >> 3;
    let bitmap_words = (granules + 63) >> 6;
    if store.gc.old_mark_bits.len() < bitmap_words {
        store.gc.old_mark_bits.resize(bitmap_words, 0);
    }
    store.gc.old_mark_bits[..bitmap_words].fill(0);

    store.gc.inc_mark_stack.clear();
    store.gc.satb_buffer.clear();
    store.gc.inc_dirty_cards.clear();
    store.gc.inc_live_weak_tables.clear();
    store.gc.inc_live_weak_table_set.clear();
    store.gc.inc_extern_live.clear();
    store
        .gc
        .inc_extern_live
        .resize(store.gc.extern_arena.len(), false);
    store.gc.inc_mark_old_is_b = old_is_b;
    store.gc.inc_dirty_all_cards = false;
    store.gc.inc_initial_old_alloc = old_alloc;
    store.gc.inc_initial_extern_len = store.gc.extern_arena.len();
    store.gc.inc_newly_allocated_old.clear();
    store.gc.inc_backup_nursery_valid_from = 0;

    // Arm hardware page write-watch + pre-allocated SATB pre-write page backup buffer over
    // active committed Old Space prefix `[old_space_start .. used)`.
    let used_aligned = if old_alloc > old_base {
        page_extent((old_alloc as usize) - old_space_start).min(*store.gc.old_commit_mut(old_is_b))
    } else {
        0
    };
    if used_aligned > 0 {
        let page_sz = crate::memory::host_page_size().max(4096);
        let watched_pages = used_aligned / page_sz;
        let bitmap_words = watched_pages.div_ceil(64);
        const MAX_SATB_BACKUP_BYTES: usize = 1024 * 1024;
        let max_backup_pages = (MAX_SATB_BACKUP_BYTES / page_sz).max(16);
        let backup_cap = watched_pages.min(max_backup_pages);

        store.gc.inc_backup_page_sz = page_sz;
        store.gc.inc_page_saved_bitmap.clear();
        store
            .gc
            .inc_page_saved_bitmap
            .resize_with(bitmap_words, || AtomicU64::new(0));
        store.gc.inc_backup_buf = vec![0u8; backup_cap.saturating_mul(page_sz)];
        store.gc.inc_saved_page_addrs.clear();
        store
            .gc
            .inc_saved_page_addrs
            .resize_with(backup_cap, || AtomicUsize::new(0));

        let backup = crate::signal::GcWriteWatchBackup {
            page_saved_bitmap_ptr: store.gc.inc_page_saved_bitmap.as_ptr(),
            page_saved_bitmap_len: store.gc.inc_page_saved_bitmap.len(),
            backup_buf_ptr: store.gc.inc_backup_buf.as_mut_ptr(),
            saved_page_addrs_ptr: store.gc.inc_saved_page_addrs.as_ptr(),
            backup_capacity: backup_cap,
        };
        let card_start = store.gc.card_table_start(old_is_b);
        let card_len = *store.gc.old_card_commit_mut(old_is_b);
        let (slot_opt, baseline) = unsafe {
            store.interrupt.arm_gc_write_watch(
                old_space_start,
                used_aligned,
                card_start,
                card_len,
                backup,
            )
        };
        store.gc.inc_prot_change_count = baseline;
        if let Some(slot_idx) = slot_opt {
            store.gc.inc_write_watch_slot = Some(slot_idx);
            store.gc.inc_write_watch_len = used_aligned;
        } else {
            store.gc.inc_write_watch_slot = None;
            store.gc.inc_write_watch_len = 0;
            store.gc.inc_dirty_all_cards = true;
            store.gc.inc_page_saved_bitmap.clear();
            store.gc.inc_backup_buf = Vec::new();
            store.gc.inc_saved_page_addrs.clear();
        }
    } else {
        store.gc.inc_write_watch_slot = None;
        store.gc.inc_write_watch_len = 0;
        store.gc.inc_prot_change_count = store.interrupt.prot_change_count();
        store.gc.inc_page_saved_bitmap.clear();
        store.gc.inc_backup_buf = Vec::new();
        store.gc.inc_saved_page_addrs.clear();
    }

    store.gc.inc_phase = IncrementalPhase::Marking;
    store.gc.mark_phase_active = true;

    let types_snap = Arc::clone(&store.types_snapshot);
    let mut mark_bits = std::mem::take(&mut store.gc.old_mark_bits);
    let mut worklist = std::mem::take(&mut store.gc.inc_mark_stack);
    let mut extern_live = std::mem::take(&mut store.gc.inc_extern_live);
    let mut live_weak_tables = std::mem::take(&mut store.gc.inc_live_weak_tables);
    let mut live_weak_table_set = std::mem::take(&mut store.gc.inc_live_weak_table_set);

    {
        let mut marker = IncrementalMarker {
            infos: &types_snap,
            arena_base: store.gc.arena_base as u64,
            old_base,
            old_alloc,
            nursery_base,
            nursery_end,
            mark_bits: &mut mark_bits[..bitmap_words],
            worklist: &mut worklist,
            extern_live: &mut extern_live,
            old_weak_table_set: &store.gc.old_weak_table_set,
            young_weak_tables: &store.gc.young_weak_tables,
            live_weak_tables: &mut live_weak_tables,
            live_weak_table_set: &mut live_weak_table_set,
            visited_nursery: HashSet::new(),
            nursery_worklist: Vec::new(),
        };
        unsafe {
            trace_all_strong_roots(
                &mut marker,
                &store.state,
                &store.instances,
                &mut store.standalone_globals,
                &store.tables,
                &mut store.gc.host_roots,
                &store.gc.exn_objects,
                &mut store.conts,
                &store.pinned_code_ranges,
                gc_call_ret_rsp,
                false,
                true,
                true,
            );
            marker.drain_nursery_reachability();
        }
    }

    store.gc.old_mark_bits = mark_bits;
    store.gc.inc_mark_stack = worklist;
    store.gc.inc_extern_live = extern_live;
    store.gc.inc_live_weak_tables = live_weak_tables;
    store.gc.inc_live_weak_table_set = live_weak_table_set;
}

#[inline]
fn clear_sweep_cards_through(
    card_first_obj: &mut [u16],
    cleared_upto: &mut usize,
    card_idx: usize,
) {
    while *cleared_upto <= card_idx {
        if *cleared_upto < card_first_obj.len() {
            card_first_obj[*cleared_upto] = u16::MAX;
        }
        *cleared_upto += 1;
    }
}

#[inline]
#[allow(clippy::too_many_arguments)]
fn flush_sweep_free_run(
    old_free_lists: &mut OldFreeLists,
    card_first_obj: &mut Vec<u16>,
    old_space_start: usize,
    old_is_b: bool,
    old_a_cow_bytes: &mut usize,
    host_page: usize,
    free_run_start: u64,
    free_run_bytes: u64,
    old_live_bytes: &mut usize,
    reset_upto: &mut usize,
) {
    old_free_lists.push(free_run_start, free_run_bytes as usize);
    record_card_first_obj_min(card_first_obj, old_space_start, free_run_start);
    *old_live_bytes = old_live_bytes.saturating_sub(free_run_bytes as usize);
    // Reclaim interior OS pages of large dead holes (>= 64 KiB) without touching
    // either the 8-byte free header or the adjacent live object.
    if free_run_bytes >= 64 * 1024 {
        let p_start = page_extent((free_run_start + 8) as usize).max(*reset_upto);
        let p_end = ((free_run_start + free_run_bytes) as usize) & !(host_page - 1);
        if p_end > p_start {
            unsafe {
                crate::gc::GcHeap::discard_old_pages_raw(
                    old_space_start,
                    old_a_cow_bytes,
                    old_is_b,
                    p_start,
                    p_end - p_start,
                );
            }
            *reset_upto = p_end;
        }
    }
}

/// Sweeps up to `max_objects` Old-gen objects in `[inc_sweep_cursor .. inc_sweep_end)`.
///
/// Returns `true` when the entire Old-gen sweep range has completed and transitioned back to
/// `IncrementalPhase::Idle`, or `false` when more sweep slices remain.
unsafe fn incremental_sweep_step(store: &mut StoreInner, max_objects: usize) -> bool {
    if store.gc.inc_phase != IncrementalPhase::Sweeping {
        return true;
    }
    store.interrupt.restore_all_rw();
    store.sync_type_descs();
    let types_snap = Arc::clone(&store.types_snapshot);

    let budget = max_objects.max(1);
    let old_is_b = store.gc.inc_mark_old_is_b;
    debug_assert_eq!(old_is_b, store.gc.old_active_is_b);
    let old_space_start = store.gc.old_space_start(old_is_b);
    let old_base = store.gc.old_base(old_is_b);
    let sweep_end = store.gc.inc_sweep_end;
    let host_page = crate::memory::host_page_size();

    let mut cur = store.gc.inc_sweep_cursor;
    let mut cleared_upto = store.gc.inc_sweep_card_cleared_upto;
    let mut reset_upto = store.gc.inc_sweep_reset_upto;
    let mut old_live_bytes = store.gc.old_live_bytes;
    let mut old_free_lists = std::mem::replace(&mut store.gc.old_free_lists, OldFreeLists::new());
    let mut card_first_obj = std::mem::take(&mut store.gc.old_card_first_obj);
    let mark_bits = std::mem::take(&mut store.gc.old_mark_bits);

    // Clear any temporary unswept-boundary placeholder recorded on `cur`'s card when the
    // previous slice paused mid-card with no swept or inter-slice-allocated header before `cur`.
    if cur < sweep_end {
        let start_card = ((cur as usize) - old_space_start) >> CARD_SHIFT;
        let start_rel = (((cur as usize) - old_space_start) & (CARD_BYTES - 1)) as u16;
        if start_card < cleared_upto
            && start_card < card_first_obj.len()
            && card_first_obj[start_card] == start_rel
        {
            card_first_obj[start_card] = u16::MAX;
        }
    }

    let mut prev_tail_free_start = old_free_lists.take_sweep_tail_ending_at(cur);
    let mut free_run_start: u64 = 0;
    let mut free_run_bytes: u64 = 0;
    let mut swept_objs = 0usize;

    while cur < sweep_end && swept_objs < budget {
        let hdr = unsafe { *(cur as *const u64) };
        let obj_bytes = unsafe { object_or_free_size(&types_snap, cur, hdr) };
        let bit = ((cur - old_base) >> 3) as usize;
        let marked = ((hdr as u32) & 6) != GC_HDR_KIND_FREE
            && (mark_bits[bit >> 6] & (1u64 << (bit & 63))) != 0;

        // Clear/finalize card metadata across the ENTIRE swept byte span `[cur .. cur + obj_bytes)`
        // before publishing any dead hole, so inter-slice split allocations on interior cards are
        // never wiped out by a subsequent slice.
        let obj_end = cur + obj_bytes;
        let end_card = (((obj_end as usize) - 1) - old_space_start) >> CARD_SHIFT;
        clear_sweep_cards_through(&mut card_first_obj, &mut cleared_upto, end_card);

        if marked {
            prev_tail_free_start = None;
            if free_run_bytes > 0 {
                flush_sweep_free_run(
                    &mut old_free_lists,
                    &mut card_first_obj,
                    old_space_start,
                    old_is_b,
                    &mut store.gc.old_a_cow_bytes,
                    host_page,
                    free_run_start,
                    free_run_bytes,
                    &mut old_live_bytes,
                    &mut reset_upto,
                );
                free_run_bytes = 0;
            }
            record_card_first_obj_min(&mut card_first_obj, old_space_start, cur);
        } else {
            if free_run_bytes == 0 {
                if let Some(tail_start) = prev_tail_free_start.take() {
                    let tail_bytes = cur - tail_start;
                    let removed = old_free_lists.remove_block(tail_start, tail_bytes as usize);
                    debug_assert!(
                        removed,
                        "tracked sweep tail block missing from old_free_lists"
                    );
                    old_live_bytes += tail_bytes as usize;
                    free_run_start = tail_start;
                    free_run_bytes = tail_bytes;
                } else {
                    free_run_start = cur;
                }
            }
            free_run_bytes += obj_bytes;
        }
        cur = obj_end;
        swept_objs += 1;
    }

    let finished = cur >= sweep_end;
    if !finished {
        // Flush any open dead run at the pause boundary so `[old_base .. cur)` consists solely of
        // valid live headers and coalesced free blocks, track the trailing free block for O(1)
        // cross-slice coalescing, and preserve any unswept header on `cur`'s boundary card.
        if free_run_bytes > 0 {
            flush_sweep_free_run(
                &mut old_free_lists,
                &mut card_first_obj,
                old_space_start,
                old_is_b,
                &mut store.gc.old_a_cow_bytes,
                host_page,
                free_run_start,
                free_run_bytes,
                &mut old_live_bytes,
                &mut reset_upto,
            );
            old_free_lists.set_sweep_tail(free_run_start, cur);
        } else {
            old_free_lists.clear_sweep_tail();
        }
        let next_card = ((cur as usize) - old_space_start) >> CARD_SHIFT;
        if next_card < cleared_upto {
            record_card_first_obj_min(&mut card_first_obj, old_space_start, cur);
        }

        drop(types_snap);
        store.gc.old_mark_bits = mark_bits;
        store.gc.old_free_lists = old_free_lists;
        store.gc.old_card_first_obj = card_first_obj;
        store.gc.old_live_bytes = old_live_bytes;
        store.gc.inc_sweep_cursor = cur;
        store.gc.inc_sweep_card_cleared_upto = cleared_upto;
        store.gc.inc_sweep_reset_upto = reset_upto;
        store.gc.inc_slices_completed = store.gc.inc_slices_completed.saturating_add(1);
        store.gc.inc_sweep_slices_completed = store.gc.inc_sweep_slices_completed.saturating_add(1);
        store.state.gc_alloc_limit = store.gc.nursery_limit();
        debug_assert_eq!(
            store.gc.old_live_bytes + store.gc.old_free_lists.total_free_bytes,
            (store.gc.old_alloc_ptr - old_base) as usize
        );
        return false;
    }

    // Reached `sweep_end`: either trim trailing dead run (if nothing bumped above `sweep_end`
    // during incremental sweeping) or push it to `old_free_lists`.
    old_free_lists.clear_sweep_tail();
    let bumped_above_sweep = store.gc.old_alloc_ptr > sweep_end;
    if free_run_bytes > 0 {
        if !bumped_above_sweep {
            store.gc.old_alloc_ptr = free_run_start;
            old_live_bytes = old_live_bytes.saturating_sub(free_run_bytes as usize);
            let keep_cards = if free_run_start > old_base {
                (((free_run_start as usize) - old_space_start) + CARD_BYTES - 1) >> CARD_SHIFT
            } else {
                0
            };
            card_first_obj.truncate(keep_cards);
            if keep_cards > 0 {
                let last_c = keep_cards - 1;
                let off = card_first_obj[last_c];
                if off != u16::MAX {
                    let card_start = (old_space_start + (last_c << CARD_SHIFT)) as u64;
                    if card_start + u64::from(off) >= free_run_start {
                        card_first_obj[last_c] = u16::MAX;
                    }
                }
            }
        } else {
            flush_sweep_free_run(
                &mut old_free_lists,
                &mut card_first_obj,
                old_space_start,
                old_is_b,
                &mut store.gc.old_a_cow_bytes,
                host_page,
                free_run_start,
                free_run_bytes,
                &mut old_live_bytes,
                &mut reset_upto,
            );
        }
    }
    if bumped_above_sweep {
        // Ensure `sweep_end` (the first object promoted/allocated above `sweep_end`) is visible in
        // `card_first_obj` in case sweeping cleared its shared boundary card.
        record_card_first_obj_min(&mut card_first_obj, old_space_start, sweep_end);
    }

    drop(types_snap);
    store.gc.old_mark_bits = mark_bits;
    store.gc.old_free_lists = old_free_lists;
    store.gc.old_card_first_obj = card_first_obj;
    store.gc.old_live_bytes = old_live_bytes;
    store.gc.inc_sweep_cursor = 0;
    store.gc.inc_sweep_end = 0;
    store.gc.inc_sweep_card_cleared_upto = 0;
    store.gc.inc_sweep_reset_upto = 0;
    store.gc.inc_phase = IncrementalPhase::Idle;
    store.gc.mark_phase_active = false;
    store.gc.inc_slices_completed = store.gc.inc_slices_completed.saturating_add(1);
    store.gc.inc_sweep_slices_completed = store.gc.inc_sweep_slices_completed.saturating_add(1);

    debug_assert_eq!(
        store.gc.old_live_bytes + store.gc.old_free_lists.total_free_bytes,
        (store.gc.old_alloc_ptr - old_base) as usize
    );

    // Release freed physical tail pages above `old_alloc_ptr` and shrink `old_cap` if oversized.
    let final_end = store.gc.old_alloc_ptr;
    let active_commit = *store.gc.old_commit_mut(old_is_b);
    let used_aligned = page_extent((final_end as usize) - old_space_start);
    if active_commit > used_aligned && active_commit - used_aligned >= 64 * 1024 {
        unsafe {
            store.gc.discard_old_pages(
                old_is_b,
                old_space_start + used_aligned,
                active_commit - used_aligned,
            );
        }
        let dirty_slot = store.gc.old_dirty_mut(old_is_b);
        *dirty_slot = (*dirty_slot).min(used_aligned);
    }

    let heap_cap_usize = store.gc.heap_cap;
    let old_span = (final_end - old_base) as usize;
    let live_bytes = store.gc.old_live_bytes;
    let nursery_init = store.gc.nursery_init_cap.min(heap_cap_usize);
    let cur_old_cap = store.gc.old_cap;
    let old_goal = live_bytes
        .saturating_mul(2)
        .max(live_bytes.saturating_add(nursery_init))
        .max(old_span)
        .max(store.gc.init_cap)
        .min(heap_cap_usize);
    if cur_old_cap > store.gc.init_cap
        && live_bytes.saturating_mul(4) < cur_old_cap
        && old_goal <= cur_old_cap / 2
    {
        let shrunk_cap = ((old_goal.max(old_span) + 4095) & !4095).min(cur_old_cap);
        if shrunk_cap < cur_old_cap {
            let shrunk_commit = page_extent(SPACE_START_PAD + shrunk_cap);
            store.gc.shrink_old_space(old_is_b, shrunk_commit);
            store.gc.old_cap = shrunk_cap;
        }
    }

    store.state.gc_alloc_limit = store.gc.nursery_limit();
    true
}

/// Drains any pending `IncrementalPhase::Sweeping` slices to completion synchronously.
pub(super) unsafe fn finish_incremental_sweep(store: &mut StoreInner) {
    if store.gc.inc_phase == IncrementalPhase::Sweeping {
        let done = unsafe { incremental_sweep_step(store, usize::MAX) };
        debug_assert!(done);
    }
}

/// Advances an incremental tri-color SATB Major GC marking or sweeping cycle by at most
/// `max_objects` Old-gen objects.
///
/// Lifecycle:
/// - `Idle` -> starts marking (`Marking`) and marks up to `max_objects` gray objects;
/// - `Marking` -> marks up to `max_objects` gray objects; once drained, runs STW Remark and
///   transitions to `Sweeping` (without stop-the-world full-heap sweep);
/// - `Sweeping` -> sweeps up to `max_objects` Old-gen objects per slice, returning `Ok(true)` once
///   the full sweep completes and transitions back to `Idle`.
pub(crate) unsafe fn incremental_mark_step(
    store: &mut StoreInner,
    max_objects: usize,
    gc_call_ret_rsp: u64,
    req_bytes: u64,
) -> std::result::Result<bool, GcHeapOutOfMemory<()>> {
    let budget = max_objects.max(1);
    if store.gc.inc_phase == IncrementalPhase::Sweeping {
        return Ok(unsafe { incremental_sweep_step(store, budget) });
    }
    if store.gc.inc_phase == IncrementalPhase::Idle {
        unsafe { start_incremental_mark(store, gc_call_ret_rsp) };
    } else {
        store.sync_type_descs();
    }

    let old_is_b = store.gc.inc_mark_old_is_b;
    let old_base = store.gc.old_base(old_is_b);
    let old_alloc = store.gc.old_alloc_ptr;
    let nursery_base = store.gc.nursery_base();
    let nursery_end = store.state.gc_alloc_ptr;
    store.gc.ensure_mark_bitmap_covers(old_base, old_alloc);

    let types_snap = Arc::clone(&store.types_snapshot);
    let mut mark_bits = std::mem::take(&mut store.gc.old_mark_bits);
    let mut worklist = std::mem::take(&mut store.gc.inc_mark_stack);
    let mut extern_live = std::mem::take(&mut store.gc.inc_extern_live);
    let mut live_weak_tables = std::mem::take(&mut store.gc.inc_live_weak_tables);
    let mut live_weak_table_set = std::mem::take(&mut store.gc.inc_live_weak_table_set);

    let mut processed = 0usize;
    {
        let mut marker = IncrementalMarker {
            infos: &types_snap,
            arena_base: store.gc.arena_base as u64,
            old_base,
            old_alloc,
            nursery_base,
            nursery_end,
            mark_bits: &mut mark_bits,
            worklist: &mut worklist,
            extern_live: &mut extern_live,
            old_weak_table_set: &store.gc.old_weak_table_set,
            young_weak_tables: &store.gc.young_weak_tables,
            live_weak_tables: &mut live_weak_tables,
            live_weak_table_set: &mut live_weak_table_set,
            visited_nursery: HashSet::new(),
            nursery_worklist: Vec::new(),
        };
        while processed < budget
            && let Some(obj) = marker.worklist.pop()
        {
            unsafe {
                marker.scan_object_fields_non_moving(obj, false);
                marker.drain_nursery_reachability();
            }
            processed += 1;
        }
    }

    let more_work = !worklist.is_empty();
    store.gc.old_mark_bits = mark_bits;
    store.gc.inc_mark_stack = worklist;
    store.gc.inc_extern_live = extern_live;
    store.gc.inc_live_weak_tables = live_weak_tables;
    store.gc.inc_live_weak_table_set = live_weak_table_set;
    store.gc.inc_objects_marked = store.gc.inc_objects_marked.saturating_add(processed as u64);
    store.gc.inc_slices_completed = store.gc.inc_slices_completed.saturating_add(1);

    if more_work {
        return Ok(false);
    }

    // All initial gray objects have been scanned: run final STW Remark (and defer Old-gen sweep
    // to incremental `IncrementalPhase::Sweeping` slices!).
    store.drain_dropped_owned_roots();
    store.interrupt.restore_all_rw();
    unsafe {
        collect_major_mark_sweep_inner(
            store,
            req_bytes,
            gc_call_ret_rsp,
            false,
            false,
            true,
            true,
        )?;
    }
    Ok(store.gc.inc_phase == IncrementalPhase::Idle)
}

/// Visits every mark-start Old object `p < inc_initial_old_alloc` overlapping
/// `[page_base .. page_base + page_bytes.len())` (skipping free blocks, WeakMap tables, and
/// objects allocated into free-list holes after `start_incremental_mark`), invoking
/// `visit_word(old_word)` for each traced `GcRef`/`ExternRef` field whose address lies inside the
/// backed-up page.
#[allow(clippy::too_many_arguments)]
unsafe fn visit_backup_page_snapshot_fields(
    infos: &[CanonTypeInfo],
    arena_base: u64,
    card_first_obj: &[u16],
    old_space_start: usize,
    old_base: u64,
    inc_initial_old_alloc: u64,
    inc_newly_allocated_old: &HashSet<u64>,
    weak_table_set: &HashSet<u64>,
    page_base: usize,
    page_bytes: &[u8],
    mut should_scan_obj: impl FnMut(u64) -> bool,
    mut visit_word: impl FnMut(u64),
) {
    let page_sz = page_bytes.len();
    let page_end = page_base.saturating_add(page_sz);
    let limit = inc_initial_old_alloc.min(page_end as u64);
    if (page_base as u64) >= inc_initial_old_alloc || limit <= old_base {
        return;
    }
    let first_card = page_base.saturating_sub(old_space_start) >> CARD_SHIFT;
    let mut start_p: Option<u64> = None;

    if first_card > 0 && (page_base as u64) > old_base {
        let mut prev_c = first_card;
        while prev_c > 0 {
            prev_c -= 1;
            let off = card_first_obj.get(prev_c).copied().unwrap_or(u16::MAX);
            if off != u16::MAX {
                let mut p = (old_space_start + (prev_c << CARD_SHIFT)) as u64 + u64::from(off);
                while p < page_base as u64 && p < inc_initial_old_alloc {
                    let hdr = unsafe { *(p as *const u64) };
                    let sz = unsafe { object_or_free_size(infos, p, hdr) };
                    let end = p + sz;
                    if end > page_base as u64 {
                        start_p = Some(p);
                        break;
                    }
                    p = end;
                }
                break;
            }
        }
    }

    let mut cur = match start_p {
        Some(p) => p,
        None => {
            let mut found = None;
            let last_card = (limit as usize - 1).saturating_sub(old_space_start) >> CARD_SHIFT;
            for ci in first_card..=last_card {
                let off = card_first_obj.get(ci).copied().unwrap_or(u16::MAX);
                if off != u16::MAX {
                    let p = (old_space_start + (ci << CARD_SHIFT)) as u64 + u64::from(off);
                    if p < limit {
                        found = Some(p);
                        break;
                    }
                }
            }
            match found {
                Some(p) => p,
                None => return,
            }
        }
    };

    let read_backup_word = |field_addr: u64| -> Option<u64> {
        let addr = field_addr as usize;
        if addr >= page_base && addr.saturating_add(8) <= page_end {
            let rel = addr - page_base;
            Some(u64::from_ne_bytes(
                page_bytes[rel..rel + 8].try_into().unwrap(),
            ))
        } else {
            None
        }
    };
    let read_backup_compressed = |field_addr: u64| -> Option<u64> {
        let addr = field_addr as usize;
        if addr >= page_base && addr.saturating_add(4) <= page_end {
            let rel = addr - page_base;
            let raw = u32::from_ne_bytes(page_bytes[rel..rel + 4].try_into().unwrap());
            Some(super::decode_compressed_slot_word(arena_base, raw))
        } else {
            None
        }
    };

    while cur < limit {
        let hdr = unsafe { *(cur as *const u64) };
        let kind = (hdr as u32) & 6;
        let sz = unsafe { object_or_free_size(infos, cur, hdr) };
        let next = cur + sz;
        if kind != GC_HDR_KIND_FREE
            && !inc_newly_allocated_old.contains(&cur)
            && next > page_base as u64
            && should_scan_obj(cur)
        {
            match kind {
                GC_HDR_KIND_STRUCT => {
                    let cid = (hdr as u32) >> 3;
                    if let CanonComposite::Struct {
                        gc_ref_mask,
                        ext_ref_mask,
                        refs_inline,
                        gc_ref_offs,
                        ext_ref_offs,
                        ..
                    } = &infos[cid as usize].composite
                    {
                        if *refs_inline {
                            let mut mask = *gc_ref_mask | *ext_ref_mask;
                            while mask != 0 {
                                let slot = mask.trailing_zeros();
                                mask &= mask - 1;
                                if let Some(w) =
                                    read_backup_compressed(cur + 8 + u64::from(slot) * 4)
                                {
                                    visit_word(w);
                                }
                            }
                        } else {
                            for &off in gc_ref_offs {
                                if let Some(w) = read_backup_compressed(cur + u64::from(off)) {
                                    visit_word(w);
                                }
                            }
                            for &off in ext_ref_offs {
                                if let Some(w) = read_backup_compressed(cur + u64::from(off)) {
                                    visit_word(w);
                                }
                            }
                        }
                    }
                }
                GC_HDR_KIND_ARRAY => {
                    let cid = (hdr as u32) >> 3;
                    let len = unsafe { *((cur + 4) as *const u32) } as u64;
                    if let CanonComposite::Array { elem, .. } = &infos[cid as usize].composite
                        && matches!(elem, GcStorageKind::GcRef | GcStorageKind::ExternRef)
                        && (weak_table_set.is_empty() || !weak_table_set.contains(&cur))
                    {
                        let elems_start = cur + 8;
                        let start_i = (page_base as u64)
                            .saturating_sub(elems_start)
                            .div_ceil(4)
                            .min(len);
                        let end_i = ((page_end as u64).saturating_sub(elems_start) / 4).min(len);
                        for i in start_i..end_i {
                            if let Some(w) = read_backup_compressed(elems_start + i * 4) {
                                visit_word(w);
                            }
                        }
                    }
                }
                GC_HDR_KIND_INTERNAL_EXTERN => {
                    if let Some(w) = read_backup_word(cur + 8) {
                        visit_word(w);
                    }
                }
                _ => {}
            }
        }
        cur = next;
    }
}

/// Rescans every marked Old-gen object starting in or straddling into dirty card `card_idx`
/// during incremental GC's final STW Remark phase.
unsafe fn remark_scan_dirty_old_card(
    col: &mut MarkSweepCollector<'_>,
    old_space_start: usize,
    old_alloc_before: u64,
    card_idx: usize,
    last_scanned_end: &mut u64,
) {
    let card_start = (old_space_start + (card_idx << CARD_SHIFT)) as u64;
    let card_end = (card_start + CARD_BYTES as u64).min(old_alloc_before);
    if card_start >= old_alloc_before {
        return;
    }

    // Check if an object starting in an earlier card straddles into `card_start`
    // (e.g. a large array or wide struct whose interior page took a write-watch fault).
    if *last_scanned_end <= card_start && card_idx > 0 {
        let mut prev_c = card_idx;
        while prev_c > 0 {
            prev_c -= 1;
            let off = col
                .scratch_card_first_obj
                .get(prev_c)
                .copied()
                .unwrap_or(u16::MAX);
            if off != u16::MAX {
                let mut p = (old_space_start + (prev_c << CARD_SHIFT)) as u64 + u64::from(off);
                while p < card_start {
                    let hdr = unsafe { *(p as *const u64) };
                    let sz = unsafe { object_or_free_size(col.infos, p, hdr) };
                    let end = p + sz;
                    if end > card_start {
                        if ((hdr as u32) & 6) != GC_HDR_KIND_FREE && col.is_old_marked(p) {
                            unsafe { col.scan_object_fields(p) };
                        }
                        *last_scanned_end = end;
                        break;
                    }
                    p = end;
                }
                break;
            }
        }
    }

    let first_off = col
        .scratch_card_first_obj
        .get(card_idx)
        .copied()
        .unwrap_or(u16::MAX);
    if first_off != u16::MAX {
        let mut p = card_start + u64::from(first_off);
        while p < card_end {
            let hdr = unsafe { *(p as *const u64) };
            let sz = unsafe { object_or_free_size(col.infos, p, hdr) };
            let end = p + sz;
            if p >= *last_scanned_end {
                if ((hdr as u32) & 6) != GC_HDR_KIND_FREE && col.is_old_marked(p) {
                    unsafe { col.scan_object_fields(p) };
                }
                *last_scanned_end = end;
            }
            p = end;
        }
    }
}

unsafe fn collect_major_mark_sweep_inner(
    store: &mut StoreInner,
    req_bytes: u64,
    gc_call_ret_rsp: u64,
    reclaim_old: bool,
    alloc_in_old: bool,
    resume_incremental: bool,
    defer_sweep: bool,
) -> std::result::Result<(), GcHeapOutOfMemory<()>> {
    // Disarm any active hardware write-watch first so Old Space pages are writable for Remark/Sweep.
    let mut interrupt_changed = false;
    let mut satb_saved_pages = 0usize;
    let mut satb_overflowed = false;
    if resume_incremental {
        if let Some(slot_idx) = store.gc.inc_write_watch_slot.take() {
            let old_start = store.gc.old_space_start(store.gc.inc_mark_old_is_b);
            let old_len = store.gc.inc_write_watch_len;
            let (saved, overflowed, final_prot) = unsafe {
                store
                    .interrupt
                    .disarm_gc_write_watch(slot_idx, old_start, old_len)
            };
            satb_saved_pages = saved;
            satb_overflowed = overflowed;
            interrupt_changed = final_prot != store.gc.inc_prot_change_count;
        } else {
            interrupt_changed =
                store.interrupt.prot_change_count() != store.gc.inc_prot_change_count;
        }
        store.gc.inc_write_watch_len = 0;
        store.interrupt.restore_all_rw();
    }

    let old_is_b = store.gc.old_active_is_b;
    let old_space_start = store.gc.old_space_start(old_is_b);
    let old_base = store.gc.old_base(old_is_b);
    let old_alloc_before = store.gc.old_alloc_ptr;
    let nursery_base = store.gc.nursery_base();
    let from_nursery_end = store.state.gc_alloc_ptr;
    let heap_cap = store.gc.heap_cap as u64;

    let old_span_before = (old_alloc_before - old_base) as usize;
    let nursery_used = (from_nursery_end - nursery_base) as usize;
    let max_old_bytes = SEMI_SPACE_RESERVE_BYTES - SPACE_START_PAD;
    let worst_old_span = old_span_before.saturating_add(nursery_used);
    if worst_old_span > max_old_bytes {
        if resume_incremental {
            store.gc.abort_incremental_mark();
        }
        return Err(GcHeapOutOfMemory::new((), req_bytes));
    }

    // Reserve worst-case Nursery evacuation headroom inside active Old Space BEFORE mutating
    // any headers, so lowering `StoreLimits` mid-run never corrupts live objects on OOM.
    let evac_reserve = store.gc.old_cap.max(worst_old_span);
    if !store.gc.ensure_old_committed(old_is_b, evac_reserve) {
        if resume_incremental {
            store.gc.abort_incremental_mark();
        }
        return Err(GcHeapOutOfMemory::new((), req_bytes));
    }

    store.sync_type_descs();
    store.sync_pinned_code_ranges();
    let types_snap = Arc::clone(&store.types_snapshot);

    let max_granules = (evac_reserve + 7) >> 3;
    let bitmap_words = (max_granules + 63) >> 6;
    let mut mark_bits = std::mem::take(&mut store.gc.old_mark_bits);
    if mark_bits.len() < bitmap_words {
        mark_bits.resize(bitmap_words, 0);
    }
    if !resume_incremental {
        mark_bits[..bitmap_words].fill(0);
    }

    let mut worklist = if resume_incremental {
        std::mem::take(&mut store.gc.inc_mark_stack)
    } else {
        let mut wl = std::mem::take(&mut store.gc.gc_scan_worklist);
        wl.clear();
        wl
    };
    let satb_buffer = if resume_incremental {
        std::mem::take(&mut store.gc.satb_buffer)
    } else {
        Vec::new()
    };
    let mut remark_dirty_cards = if resume_incremental {
        std::mem::take(&mut store.gc.inc_dirty_cards)
    } else {
        Vec::new()
    };
    let (
        dirty_all_cards,
        satb_conservative_all,
        inc_initial_old_alloc,
        inc_initial_extern_len,
        inc_newly_allocated_old,
        inc_backup_page_sz,
        inc_backup_buf,
        inc_saved_page_addrs,
        inc_backup_nursery_valid_from,
    ) = if resume_incremental {
        let fallback_no_watch = store.gc.inc_dirty_all_cards;
        let dirty_flag = fallback_no_watch || interrupt_changed;
        let satb_conservative = fallback_no_watch || satb_overflowed;
        let init_alloc = store.gc.inc_initial_old_alloc;
        let init_ext = store.gc.inc_initial_extern_len;
        let newly_alloc = std::mem::take(&mut store.gc.inc_newly_allocated_old);
        let page_sz = store.gc.inc_backup_page_sz;
        let backup_buf = std::mem::take(&mut store.gc.inc_backup_buf);
        let saved_addrs = std::mem::take(&mut store.gc.inc_saved_page_addrs);
        let nursery_valid_from = store.gc.inc_backup_nursery_valid_from;
        store.gc.inc_page_saved_bitmap.clear();
        store.gc.inc_dirty_all_cards = false;
        store.gc.inc_initial_old_alloc = 0;
        store.gc.inc_initial_extern_len = 0;
        store.gc.inc_backup_nursery_valid_from = 0;
        store.gc.inc_phase = IncrementalPhase::Idle;
        store.gc.mark_phase_active = false;
        (
            dirty_flag,
            satb_conservative,
            init_alloc,
            init_ext,
            newly_alloc,
            page_sz,
            backup_buf,
            saved_addrs,
            nursery_valid_from,
        )
    } else {
        (
            false,
            false,
            0,
            0,
            HashSet::new(),
            0,
            Vec::new(),
            Vec::new(),
            0,
        )
    };

    // Collect every card currently dirty in `card_table` for STW Remark before clearing cards.
    if resume_incremental && old_alloc_before > old_base {
        let active_card_commit = *store.gc.old_card_commit_mut(old_is_b);
        let max_cards = ((((old_alloc_before as usize) - old_space_start) + CARD_BYTES - 1)
            >> CARD_SHIFT)
            .min(active_card_commit);
        if dirty_all_cards {
            remark_dirty_cards.clear();
            remark_dirty_cards.extend(0..max_cards);
        } else {
            let card_base = store.gc.card_table_start(old_is_b) as *const u8;
            for ci in 0..max_cards {
                if unsafe { *card_base.add(ci) } != 0 {
                    remark_dirty_cards.push(ci);
                }
            }
            remark_dirty_cards.retain(|&ci| ci < max_cards);
            remark_dirty_cards.sort_unstable();
            remark_dirty_cards.dedup();
        }
    }

    let mut old_free_lists = std::mem::replace(&mut store.gc.old_free_lists, OldFreeLists::new());
    let mut scratch_card_first_obj = std::mem::take(&mut store.gc.old_card_first_obj);

    let mut extern_live = if resume_incremental {
        let mut el = std::mem::take(&mut store.gc.inc_extern_live);
        el.resize(store.gc.extern_arena.len(), false);
        el
    } else {
        vec![false; store.gc.extern_arena.len()]
    };
    store.gc.old_weak_tables.clear();
    let prev_old_weak_tables = std::mem::take(&mut store.gc.old_weak_table_set);
    let prev_young_weak_tables = std::mem::take(&mut store.gc.young_weak_tables);
    let (mut live_weak_tables, mut live_weak_table_set) = if resume_incremental {
        (
            std::mem::take(&mut store.gc.inc_live_weak_tables),
            std::mem::take(&mut store.gc.inc_live_weak_table_set),
        )
    } else {
        (Vec::new(), HashSet::new())
    };

    let mut col = MarkSweepCollector {
        infos: &types_snap,
        arena_base: store.gc.arena_base as u64,
        old_space_start,
        old_base,
        old_alloc: old_alloc_before,
        old_limit: old_base + evac_reserve as u64,
        from_nursery_base: nursery_base,
        from_nursery_end,
        mark_bits: &mut mark_bits[..bitmap_words],
        worklist: &mut worklist,
        old_free_lists: &mut old_free_lists,
        scratch_card_first_obj: &mut scratch_card_first_obj,
        extern_live: &mut extern_live,
        prev_old_weak_tables: &prev_old_weak_tables,
        prev_young_weak_tables: &prev_young_weak_tables,
        live_weak_tables: &mut live_weak_tables,
        live_weak_table_set: &mut live_weak_table_set,
    };

    // ---- 1. Trace ALL strong roots (full mark OR STW Remark rescan) ----
    unsafe {
        trace_all_strong_roots(
            &mut col,
            &store.state,
            &store.instances,
            &mut store.standalone_globals,
            &store.tables,
            &mut store.gc.host_roots,
            &store.gc.exn_objects,
            &mut store.conts,
            &store.pinned_code_ranges,
            gc_call_ret_rsp,
            false,
            true,
            true,
        );
    }

    // ---- 1b. Incremental STW Remark: drain SATB pre-write buffer & rescan dirty Old cards ----
    if resume_incremental {
        for prev_val in satb_buffer {
            if col.in_old(prev_val) {
                let hdr = unsafe { *(prev_val as *const u64) };
                if ((hdr as u32) & 6) != GC_HDR_KIND_FREE {
                    let _ = unsafe { col.mark_or_evacuate(prev_val) };
                }
            } else {
                col.mark_extern_word(prev_val);
            }
        }
        let mut last_scanned_end = 0u64;
        for card_idx in remark_dirty_cards {
            unsafe {
                remark_scan_dirty_old_card(
                    &mut col,
                    old_space_start,
                    old_alloc_before,
                    card_idx,
                    &mut last_scanned_end,
                );
            }
        }
    }

    // ---- 2. Drain strong mark worklist ----
    unsafe { col.drain_worklist() };

    // ---- 2b. Incremental Yuasa SATB Guest Deletion Barrier Replay ----
    // Replay pre-write Old page snapshots for every marked mark-start Old object whose page was
    // written during the incremental mark phase, preserving snapshot-at-the-beginning reachability
    // for Old-to-Old edges overwritten by guest Wasm stores.
    if resume_incremental {
        if satb_conservative_all {
            let limit = inc_initial_old_alloc.min(col.old_alloc);
            let mut cur = old_base;
            while cur < limit {
                let hdr = unsafe { *(cur as *const u64) };
                let sz = unsafe { object_or_free_size(col.infos, cur, hdr) };
                if ((hdr as u32) & 6) != GC_HDR_KIND_FREE && !inc_newly_allocated_old.contains(&cur)
                {
                    let _ = unsafe { col.mark_or_evacuate(cur) };
                }
                cur += sz;
            }
            for (idx, slot) in store
                .gc
                .extern_arena
                .iter()
                .enumerate()
                .take(inc_initial_extern_len)
            {
                if slot.data.is_some()
                    && let Some(flag) = col.extern_live.get_mut(idx)
                {
                    *flag = true;
                }
            }
            unsafe { col.drain_worklist() };
        } else if satb_saved_pages > 0 && inc_backup_page_sz > 0 && !inc_backup_buf.is_empty() {
            let max_slots = satb_saved_pages
                .min(inc_saved_page_addrs.len())
                .min(inc_backup_buf.len() / inc_backup_page_sz);
            let mut scanned_backup_objs: HashSet<(usize, u64)> = HashSet::new();
            let mut discovered_words: Vec<(u64, bool)> = Vec::new();
            loop {
                discovered_words.clear();
                for (bi, addr_slot) in inc_saved_page_addrs.iter().enumerate().take(max_slots) {
                    let page_base = addr_slot.load(Ordering::Acquire);
                    if page_base == 0 {
                        continue;
                    }
                    let page_bytes =
                        &inc_backup_buf[bi * inc_backup_page_sz..(bi + 1) * inc_backup_page_sz];
                    let allow_nursery = bi >= inc_backup_nursery_valid_from;
                    unsafe {
                        visit_backup_page_snapshot_fields(
                            col.infos,
                            col.arena_base,
                            col.scratch_card_first_obj,
                            old_space_start,
                            old_base,
                            inc_initial_old_alloc,
                            &inc_newly_allocated_old,
                            col.prev_old_weak_tables,
                            page_base,
                            page_bytes,
                            |p| col.is_old_marked(p) && scanned_backup_objs.insert((bi, p)),
                            |w| {
                                if w != 0 && (w & 1) == 0 {
                                    discovered_words.push((w, allow_nursery));
                                }
                            },
                        );
                    }
                }
                let mut marked_any = false;
                for &(w, allow_nursery) in &discovered_words {
                    if col.in_old(w) {
                        let hdr = unsafe { *(w as *const u64) };
                        if ((hdr as u32) & 6) != GC_HDR_KIND_FREE
                            && !inc_newly_allocated_old.contains(&w)
                        {
                            if !col.is_old_marked(w) {
                                marked_any = true;
                            }
                            let _ = unsafe { col.mark_or_evacuate(w) };
                        }
                    } else if allow_nursery && col.in_nursery(w) {
                        if unsafe { col.is_alive(w).is_none() } {
                            marked_any = true;
                        }
                        let _ = unsafe { col.mark_or_evacuate(w) };
                    } else {
                        col.mark_extern_word(w);
                    }
                }
                if marked_any {
                    unsafe { col.drain_worklist() };
                } else {
                    break;
                }
            }
        }
    }
    drop(inc_backup_buf);
    drop(inc_saved_page_addrs);
    drop(inc_newly_allocated_old);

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
            let owner_alive = unsafe { col.is_alive(e.owner).is_some() };
            let key_alive = unsafe { col.is_alive(e.key).is_some() };
            if owner_alive && key_alive {
                e.activated = true;
                if e.value != 0 && (e.value & 1) == 0 {
                    let old_v = e.value;
                    let was_alive = unsafe { col.is_alive(old_v).is_some() };
                    let new_v = unsafe { col.mark_or_evacuate(old_v) };
                    e.value = new_v;
                    if !was_alive && (col.in_nursery(old_v) || col.in_old(old_v)) {
                        progress = true;
                        unsafe { col.drain_worklist() };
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
                let key_slot = (arr_ptr + 8 + (p * 8) as u64) as *mut u32;
                let val_slot = (arr_ptr + 8 + (p * 8 + 4) as u64) as *mut u32;
                let k_raw = unsafe { *key_slot };
                if k_raw == 0 {
                    continue;
                }
                let k = super::decode_compressed_slot_word(col.arena_base, k_raw);
                let key_live = if (k & 1) != 0 {
                    true
                } else if let Some(k_new) = unsafe { col.is_alive(k) } {
                    if k_new != k {
                        unsafe { *key_slot = super::encode_heap_ref(col.arena_base, k_new) };
                    }
                    true
                } else {
                    false
                };
                if key_live {
                    let v_raw = unsafe { *val_slot };
                    let v = super::decode_compressed_slot_word(col.arena_base, v_raw);
                    if v != 0 && (v & 1) == 0 {
                        if col.in_nursery(v) || col.in_old(v) {
                            let was_alive = unsafe { col.is_alive(v).is_some() };
                            let nv = unsafe { col.mark_or_evacuate(v) };
                            if nv != v {
                                unsafe { *val_slot = super::encode_heap_ref(col.arena_base, nv) };
                            }
                            if !was_alive {
                                progress = true;
                                unsafe { col.drain_worklist() };
                            }
                        } else {
                            col.mark_extern_word(v);
                        }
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
            let key_slot = (arr_ptr + 8 + (p * 8) as u64) as *mut u32;
            let val_slot = (arr_ptr + 8 + (p * 8 + 4) as u64) as *mut u32;
            let k_raw = unsafe { *key_slot };
            if k_raw != 0 {
                let k = super::decode_compressed_slot_word(col.arena_base, k_raw);
                if (k & 1) == 0 && unsafe { col.is_alive(k).is_none() } {
                    unsafe {
                        *key_slot = 0;
                        *val_slot = 0;
                    }
                }
            }
        }
    }

    for (idx, e) in store.gc.ephemerons.iter_mut().enumerate() {
        if !e.live {
            continue;
        }
        if e.activated {
            e.owner = unsafe { col.is_alive(e.owner).expect("activated owner") };
            e.key = unsafe { col.is_alive(e.key).expect("activated key") };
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
        let o_new = unsafe { col.is_alive(w.owner) };
        let t_new = unsafe { col.is_alive(w.target) };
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

    let old_end_after_mark = col.old_alloc;
    let _ = col;

    // ---- 5. In-Place Sweep OR Defer to Incremental `IncrementalPhase::Sweeping` ----
    let can_defer_sweep = defer_sweep
        && !reclaim_old
        && !alloc_in_old
        && old_end_after_mark > old_base
        && (old_end_after_mark - old_base).saturating_add(req_bytes) <= heap_cap;

    if can_defer_sweep {
        // Zero full-heap sweep work in STW Remark! Clear pre-sweep free-lists so all future
        // free-list allocations during sweeping come strictly from `< inc_sweep_cursor`, while
        // keeping `old_card_first_obj` intact for unswept cards `[inc_sweep_cursor .. sweep_end)`.
        old_free_lists.clear();
        drop(types_snap);
        worklist.clear();
        store.gc.old_mark_bits = mark_bits;
        store.gc.gc_scan_worklist = worklist;
        store.gc.old_free_lists = old_free_lists;
        store.gc.old_card_first_obj = scratch_card_first_obj;
        store.gc.old_alloc_ptr = old_end_after_mark;
        store.gc.old_live_bytes = (old_end_after_mark - old_base) as usize;
        store.gc.old_weak_tables = live_weak_tables;
        store.gc.old_weak_table_set = live_weak_table_set;
        store.gc.inc_phase = IncrementalPhase::Sweeping;
        store.gc.mark_phase_active = false;
        store.gc.inc_mark_old_is_b = old_is_b;
        store.gc.inc_sweep_cursor = old_base;
        store.gc.inc_sweep_end = old_end_after_mark;
        store.gc.inc_sweep_card_cleared_upto = 0;
        store.gc.inc_sweep_reset_upto = 0;

        // Clear dirty cards covering the active Old Space prefix (Nursery is now empty!).
        let active_card_commit = *store.gc.old_card_commit_mut(old_is_b);
        if active_card_commit > 0 {
            let dirty_cards = ((((old_end_after_mark as usize) - old_space_start) + CARD_BYTES
                - 1)
                >> CARD_SHIFT)
                .min(active_card_commit);
            if dirty_cards > 0 {
                unsafe {
                    std::ptr::write_bytes(
                        store.gc.card_table_start(old_is_b) as *mut u8,
                        0,
                        dirty_cards,
                    );
                }
            }
        }
        let marked_dirty = page_extent((old_end_after_mark as usize) - old_space_start);
        let dirty_slot = store.gc.old_dirty_mut(old_is_b);
        if marked_dirty > *dirty_slot {
            *dirty_slot = marked_dirty;
        }
        if *store.gc.old_commit_mut(!old_is_b) > 0 {
            store.gc.shrink_old_space(!old_is_b, 0);
        }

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

        // Sweep unreachable `ExternRef` host payloads (strictly AFTER ephemeron fixed-point!).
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

        let nursery_used_pages =
            page_extent(from_nursery_end.saturating_sub(store.gc.nursery_start() as u64) as usize)
                .min(store.gc.nursery_commit);
        store.gc.nursery_dirty = store
            .gc
            .nursery_dirty
            .max(nursery_used_pages)
            .min(store.gc.nursery_commit);
        let heap_cap_usize = heap_cap as usize;
        let old_span = (old_end_after_mark - old_base) as usize;
        if old_span > store.gc.old_cap {
            let bumped = ((old_span + 4095) & !4095)
                .min(heap_cap_usize)
                .max(old_span);
            store.gc.old_cap = bumped.max(store.gc.old_cap);
        }
        let req_usize = usize::try_from(req_bytes).unwrap_or(usize::MAX);
        let nursery_init = store.gc.nursery_init_cap.min(heap_cap_usize);
        let max_nursery = (NURSERY_RESERVE_BYTES - 4096).min(heap_cap_usize);
        let desired_nursery = ((req_usize.max(nursery_init) + 4095) & !4095).min(max_nursery);
        if desired_nursery > store.gc.nursery_cap {
            if !store.gc.ensure_nursery_committed(desired_nursery) {
                return Err(GcHeapOutOfMemory::new((), req_bytes));
            }
            store.gc.nursery_cap = desired_nursery;
        }
        store.state.gc_alloc_ptr = nursery_base;
        store.state.gc_alloc_limit = store.gc.nursery_limit();
        store.state.gc_count = store.state.gc_count.wrapping_add(1);
        store.gc.major_gc_count = store.gc.major_gc_count.wrapping_add(1);
        drop(dropped_payloads);
        return Ok(());
    }

    // Full STW In-Place Sweep + Adjacent-Block Coalescing + Rebuild `old_card_first_obj`.
    old_free_lists.clear();
    let mut new_card_first_obj = scratch_card_first_obj;
    new_card_first_obj.clear();

    let host_page = crate::memory::host_page_size();
    let mut cur = old_base;
    let mut live_bytes: usize = 0;
    let mut last_live_end: u64 = old_base;
    let mut free_run_start: u64 = 0;
    let mut free_run_bytes: u64 = 0;

    while cur < old_end_after_mark {
        let hdr = unsafe { *(cur as *const u64) };
        let obj_bytes = unsafe { object_or_free_size(&types_snap, cur, hdr) };
        let bit = ((cur - old_base) >> 3) as usize;
        let marked = ((hdr as u32) & 6) != GC_HDR_KIND_FREE
            && (mark_bits[bit >> 6] & (1u64 << (bit & 63))) != 0;
        if marked {
            if free_run_bytes > 0 {
                old_free_lists.push(free_run_start, free_run_bytes as usize);
                record_card_first_obj_min(&mut new_card_first_obj, old_space_start, free_run_start);
                // Reclaim interior OS pages of large dead holes (>= 64 KiB) without touching
                // either the 8-byte free header or the adjacent live object.
                if free_run_bytes >= 64 * 1024 {
                    let p_start = page_extent((free_run_start + 8) as usize);
                    let p_end = ((free_run_start + free_run_bytes) as usize) & !(host_page - 1);
                    if p_end > p_start {
                        unsafe {
                            store
                                .gc
                                .discard_old_pages(old_is_b, p_start, p_end - p_start);
                        }
                    }
                }
                free_run_bytes = 0;
            }
            live_bytes += obj_bytes as usize;
            record_card_first_obj_min(&mut new_card_first_obj, old_space_start, cur);
            last_live_end = cur + obj_bytes;
        } else {
            if free_run_bytes == 0 {
                free_run_start = cur;
            }
            free_run_bytes += obj_bytes;
        }
        cur += obj_bytes;
    }

    drop(types_snap);
    worklist.clear();
    store.gc.old_mark_bits = mark_bits;
    store.gc.gc_scan_worklist = worklist;
    store.gc.old_free_lists = old_free_lists;
    store.gc.old_card_first_obj = new_card_first_obj;
    store.gc.old_alloc_ptr = last_live_end;
    store.gc.old_live_bytes = live_bytes;
    store.gc.old_weak_tables = live_weak_tables;
    store.gc.old_weak_table_set = live_weak_table_set;

    // Clear dirty cards covering the active Old Space prefix (Nursery is now empty!).
    let active_card_commit = *store.gc.old_card_commit_mut(old_is_b);
    if active_card_commit > 0 {
        let dirty_cards = ((((old_end_after_mark as usize) - old_space_start) + CARD_BYTES - 1)
            >> CARD_SHIFT)
            .min(active_card_commit);
        if dirty_cards > 0 {
            unsafe {
                std::ptr::write_bytes(
                    store.gc.card_table_start(old_is_b) as *mut u8,
                    0,
                    dirty_cards,
                );
            }
        }
    }

    // Update dirty watermark and release freed tail physical pages via `madvise(MADV_DONTNEED)`.
    let marked_dirty = page_extent((old_end_after_mark as usize) - old_space_start);
    let dirty_slot = store.gc.old_dirty_mut(old_is_b);
    if marked_dirty > *dirty_slot {
        *dirty_slot = marked_dirty;
    }
    let active_commit = *store.gc.old_commit_mut(old_is_b);
    let used_aligned = page_extent((last_live_end as usize) - old_space_start);
    if active_commit > used_aligned && (reclaim_old || active_commit - used_aligned >= 64 * 1024) {
        unsafe {
            store.gc.discard_old_pages(
                old_is_b,
                old_space_start + used_aligned,
                active_commit - used_aligned,
            );
        }
        let dirty_slot = store.gc.old_dirty_mut(old_is_b);
        *dirty_slot = (*dirty_slot).min(used_aligned);
    }

    // If the inactive semi-space still has any committed pages (e.g. from a prior snapshot), drop it.
    if *store.gc.old_commit_mut(!old_is_b) > 0 {
        store.gc.shrink_old_space(!old_is_b, 0);
    }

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

    // ---- 6. Sweep unreachable `ExternRef` host payloads (strictly AFTER ephemeron fixed-point!) ----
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

    // ---- 7. Enforce `heap_cap`, handle rare fragmentation fallback, & resize spaces ----
    let needed_total = (live_bytes as u64).saturating_add(req_bytes);
    if needed_total > heap_cap {
        let reset_cap = store.gc.nursery_init_cap.min(store.gc.heap_cap);
        store.gc.shrink_nursery(reset_cap);
        store.gc.nursery_cap = reset_cap;
        store.state.gc_alloc_limit = store.gc.nursery_limit();
        return Err(GcHeapOutOfMemory::new((), req_bytes));
    }

    let heap_cap_usize = heap_cap as usize;
    let req_usize = usize::try_from(req_bytes).unwrap_or(usize::MAX);
    let old_span = (last_live_end - old_base) as usize;

    // Rare defragmentation fallback: if `live_bytes + req_bytes <= heap_cap`, but free-list
    // fragmentation prevents satisfying `req_usize` in Old Space (or `old_span` is severely
    // inflated near `heap_cap`), run one compacting flip and immediately release the old space.
    let need_compact = if alloc_in_old && req_usize > 0 {
        !store.gc.old_free_lists.has_block_at_least(req_usize)
            && old_span.saturating_add(req_usize) > heap_cap_usize
    } else {
        old_span > store.gc.init_cap
            && old_span > live_bytes.saturating_mul(2).max(256 * 1024)
            && old_span > (heap_cap_usize * 3) / 4
    };
    if need_compact {
        return unsafe {
            collect_major_copying(store, req_bytes, gc_call_ret_rsp, true, alloc_in_old)
        };
    }

    let nursery_init = store.gc.nursery_init_cap.min(heap_cap_usize);
    let cur_old_cap = store.gc.old_cap;
    let req_old_bump = if alloc_in_old
        && req_usize > 0
        && !store.gc.old_free_lists.has_block_at_least(req_usize)
    {
        old_span.saturating_add(req_usize)
    } else if alloc_in_old {
        live_bytes.saturating_add(req_usize)
    } else {
        0
    };
    let old_goal = live_bytes
        .saturating_mul(2)
        .max(live_bytes.saturating_add(nursery_init))
        .max(old_span)
        .max(req_old_bump)
        .max(store.gc.init_cap)
        .min(heap_cap_usize);

    if old_goal > cur_old_cap {
        let mut grown_cap = cur_old_cap.max(64 * 1024);
        while grown_cap < old_goal && grown_cap < heap_cap_usize {
            grown_cap = grown_cap.saturating_mul(2).min(heap_cap_usize);
        }
        grown_cap = ((grown_cap + 4095) & !4095).min(heap_cap_usize);
        if grown_cap > cur_old_cap {
            if !store.gc.ensure_old_committed(old_is_b, grown_cap) {
                return Err(GcHeapOutOfMemory::new((), req_bytes));
            }
            store.gc.old_cap = grown_cap;
        }
    } else if cur_old_cap > store.gc.init_cap
        && live_bytes.saturating_mul(4) < cur_old_cap
        && old_goal <= cur_old_cap / 2
    {
        let shrunk_cap = ((old_goal.max(old_span) + 4095) & !4095).min(cur_old_cap);
        if shrunk_cap < cur_old_cap {
            let shrunk_commit = page_extent(SPACE_START_PAD + shrunk_cap);
            store.gc.shrink_old_space(old_is_b, shrunk_commit);
            store.gc.old_cap = shrunk_cap;
        }
    }

    let nursery_req = if alloc_in_old { 0 } else { req_usize };
    let max_nursery = (NURSERY_RESERVE_BYTES - 4096).min(heap_cap_usize);
    if nursery_req > max_nursery {
        return Err(GcHeapOutOfMemory::new((), req_bytes));
    }
    let desired_nursery = ((nursery_req.max(nursery_init) + 4095) & !4095).min(max_nursery);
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
            crate::memory::reset_private_pages(
                store.gc.nursery_start() as *mut std::ffi::c_void,
                len,
            );
        }
        store.gc.nursery_dirty = 0;
    }
    store.state.gc_alloc_limit = store.gc.nursery_limit();

    Ok(())
}

#[inline]
fn is_cont_heap_type(infos: &[CanonTypeInfo], heap: wtime_types::HeapType) -> bool {
    match heap {
        wtime_types::HeapType::Cont | wtime_types::HeapType::NoCont => true,
        wtime_types::HeapType::Defined(idx) | wtime_types::HeapType::ExactDefined(idx) => infos
            .get(idx.0 as usize)
            .is_some_and(|info| matches!(info.composite, CanonComposite::Cont { .. })),
        _ => false,
    }
}

#[inline]
fn is_cont_val_type(infos: &[CanonTypeInfo], vt: wtime_types::ValType) -> bool {
    matches!(vt, wtime_types::ValType::Ref(rt) if is_cont_heap_type(infos, rt.heap))
}

#[inline]
fn is_cont_storage_type(infos: &[CanonTypeInfo], st: wtime_types::StorageType) -> bool {
    matches!(st, wtime_types::StorageType::Val(vt) if is_cont_val_type(infos, vt))
}

#[inline]
fn is_local_cont_val_type(
    infos: &[CanonTypeInfo],
    local_to_global: &[u32],
    vt: wtime_types::ValType,
) -> bool {
    match vt {
        wtime_types::ValType::Ref(rt) => match rt.heap {
            wtime_types::HeapType::Cont | wtime_types::HeapType::NoCont => true,
            wtime_types::HeapType::Defined(idx) | wtime_types::HeapType::ExactDefined(idx) => {
                local_to_global
                    .get(idx.0 as usize)
                    .and_then(|&cid| infos.get(cid as usize))
                    .is_some_and(|info| matches!(info.composite, CanonComposite::Cont { .. }))
            }
            _ => false,
        },
        _ => false,
    }
}

struct ContLivenessTracer<'a> {
    infos: &'a [CanonTypeInfo],
    arena_base: u64,
    old_base: u64,
    old_alloc: u64,
    nursery_base: u64,
    nursery_end: u64,
    old_weak_table_set: &'a HashSet<u64>,
    young_weak_tables: &'a HashSet<u64>,
    visited_gc: HashSet<u64>,
    gc_worklist: Vec<u64>,
    live_weak_tables: Vec<u64>,
    live_weak_table_set: HashSet<u64>,
    live_conts: HashSet<u64>,
    cont_worklist: Vec<u64>,
}

impl ContLivenessTracer<'_> {
    #[inline]
    fn in_old(&self, ptr: u64) -> bool {
        (ptr & 7) == 0 && ptr >= self.old_base && ptr < self.old_alloc
    }

    #[inline]
    fn in_nursery(&self, ptr: u64) -> bool {
        (ptr & 7) == 0 && ptr >= self.nursery_base && ptr < self.nursery_end
    }

    fn mark_gc_word(&mut self, v: u64) -> bool {
        if v == 0 || (v & 1) != 0 {
            return false;
        }
        if self.in_old(v) {
            let hdr = unsafe { *(v as *const u64) };
            if ((hdr as u32) & 6) == GC_HDR_KIND_FREE {
                return false;
            }
            if self.visited_gc.insert(v) {
                self.gc_worklist.push(v);
                if !self.old_weak_table_set.is_empty()
                    && self.old_weak_table_set.contains(&v)
                    && self.live_weak_table_set.insert(v)
                {
                    self.live_weak_tables.push(v);
                }
                return true;
            }
        } else if self.in_nursery(v) && self.visited_gc.insert(v) {
            self.gc_worklist.push(v);
            if !self.young_weak_tables.is_empty()
                && self.young_weak_tables.contains(&v)
                && self.live_weak_table_set.insert(v)
            {
                self.live_weak_tables.push(v);
            }
            return true;
        }
        false
    }

    #[inline]
    fn mark_cont_word(&mut self, conts: &crate::cont::ContArena, v: u64) -> bool {
        if v != 0 && conts.is_live(v) && self.live_conts.insert(v) {
            self.cont_worklist.push(v);
            return true;
        }
        false
    }

    unsafe fn scan_gc_object(&mut self, obj: u64, conts: &crate::cont::ContArena) {
        let hdr = unsafe { *(obj as *const u64) };
        match (hdr as u32) & 6 {
            GC_HDR_KIND_STRUCT => {
                let cid = (hdr as u32) >> 3;
                if let CanonComposite::Struct {
                    fields,
                    gc_ref_mask,
                    refs_inline,
                    gc_ref_offs,
                    ..
                } = &self.infos[cid as usize].composite
                {
                    if *refs_inline {
                        let mut mask = *gc_ref_mask;
                        while mask != 0 {
                            let slot = mask.trailing_zeros();
                            mask &= mask - 1;
                            let raw = unsafe { *((obj + 8 + u64::from(slot) * 4) as *const u32) };
                            let v = super::decode_compressed_slot_word(self.arena_base, raw);
                            self.mark_gc_word(v);
                        }
                    } else {
                        for &off in gc_ref_offs {
                            let raw = unsafe { *((obj + u64::from(off)) as *const u32) };
                            let v = super::decode_compressed_slot_word(self.arena_base, raw);
                            self.mark_gc_word(v);
                        }
                    }
                    for f in fields {
                        if f.storage == GcStorageKind::OtherRef
                            && is_cont_storage_type(self.infos, f.wasm_storage)
                        {
                            let v = unsafe { *((obj + u64::from(f.offset)) as *const u64) };
                            self.mark_cont_word(conts, v);
                        }
                    }
                }
            }
            GC_HDR_KIND_ARRAY => {
                let cid = (hdr as u32) >> 3;
                let len = unsafe { *((obj + 4) as *const u32) } as u64;
                if let CanonComposite::Array {
                    elem, wasm_storage, ..
                } = &self.infos[cid as usize].composite
                {
                    let is_weak = !self.live_weak_table_set.is_empty()
                        && self.live_weak_table_set.contains(&obj);
                    if !is_weak {
                        match *elem {
                            GcStorageKind::GcRef => {
                                for i in 0..len {
                                    let raw = unsafe { *((obj + 8 + i * 4) as *const u32) };
                                    let v =
                                        super::decode_compressed_slot_word(self.arena_base, raw);
                                    self.mark_gc_word(v);
                                }
                            }
                            GcStorageKind::OtherRef
                                if is_cont_storage_type(self.infos, *wasm_storage) =>
                            {
                                for i in 0..len {
                                    let v = unsafe { *((obj + 8 + i * 8) as *const u64) };
                                    self.mark_cont_word(conts, v);
                                }
                            }
                            _ => {}
                        }
                    }
                }
            }
            _ => {}
        }
    }
}

impl GcTracer for ContLivenessTracer<'_> {
    #[inline]
    unsafe fn trace_slot(&mut self, slot: *mut u64) {
        let v = unsafe { *slot };
        self.mark_gc_word(v);
    }

    #[inline]
    fn nursery_range(&self) -> (u64, u64) {
        (self.nursery_base, self.nursery_end)
    }

    #[inline]
    unsafe fn evacuate_nursery_word(&mut self, ptr: u64) -> u64 {
        self.mark_gc_word(ptr);
        ptr
    }
}

/// Reclaims unreachable stack-switching continuations (and cooperatively unwinds their suspended
/// fiber stacks) when invoked at top-level with zero active Wasm stack frames.
///
/// Compiled Wasm safepoints classify `contref` as `OtherRef` (not traced on active Wasm frames),
/// so sweeping is strictly gated to top-level host calls (`Store::gc` / `StoreContextMut::gc`)
/// where every live continuation must be reachable from Store globals, tables, GC structs/arrays,
/// exceptions, or transitively from another reachable continuation.
pub(crate) fn reclaim_unreachable_continuations(store: &mut StoreInner) -> usize {
    if store.conts.is_empty()
        || store.active_entry_instance.is_some()
        || store.state.gc_stack_chain != 0
        || store.state.gc_walk_stop_rsp != 0
        || crate::fiber::current_fiber_control().is_some()
        || crate::cont::current_cont_fiber().is_some()
    {
        return 0;
    }

    store.drain_dropped_owned_roots();
    store.interrupt.restore_all_rw();
    store.sync_type_descs();
    store.sync_pinned_code_ranges();

    let types_snap = Arc::clone(&store.types_snapshot);
    let old_base = store.gc.active_old_base();
    let old_alloc = store.gc.old_alloc_ptr;
    let nursery_base = store.gc.nursery_base();
    let nursery_end = store.state.gc_alloc_ptr;

    let live_conts = {
        let mut tracer = ContLivenessTracer {
            infos: &types_snap,
            arena_base: store.gc.arena_base as u64,
            old_base,
            old_alloc,
            nursery_base,
            nursery_end,
            old_weak_table_set: &store.gc.old_weak_table_set,
            young_weak_tables: &store.gc.young_weak_tables,
            visited_gc: HashSet::new(),
            gc_worklist: Vec::new(),
            live_weak_tables: Vec::new(),
            live_weak_table_set: HashSet::new(),
            live_conts: HashSet::new(),
            cont_worklist: Vec::new(),
        };

        // 1. Seed from all non-continuation Store roots (globals, elem buffers, tables, host roots, exceptions).
        for inst in &store.instances {
            let ctx_ptr = inst.ctx_buf.as_ptr();
            let local_to_global = &inst.module.inner.local_type_to_global_canon;
            for &(_gi, vt, _mutable, off, is_traced) in &inst.module.inner.meta.defined_globals {
                if off < 0 {
                    continue;
                }
                let word = unsafe { *(ctx_ptr.offset(off as isize).cast::<u64>()) };
                if is_traced {
                    tracer.mark_gc_word(word);
                } else if is_local_cont_val_type(&types_snap, local_to_global, vt) {
                    tracer.mark_cont_word(&store.conts, word);
                }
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
                        let word = unsafe { *base.add(i as usize) };
                        tracer.mark_gc_word(word);
                    }
                }
            }
        }

        for g in &store.standalone_globals {
            if g.is_traced {
                tracer.mark_gc_word(g.cell[0]);
            } else if is_cont_val_type(&types_snap, g._ty.content().to_wasm()) {
                tracer.mark_cont_word(&store.conts, g.cell[0]);
            }
        }

        for tbl in &store.tables {
            if tbl.desc.cur_len == 0 || tbl.desc.ptr.is_null() {
                continue;
            }
            let slice =
                unsafe { std::slice::from_raw_parts(tbl.desc.ptr, tbl.desc.cur_len as usize) };
            if tbl.is_traced {
                for &w in slice {
                    tracer.mark_gc_word(w);
                }
            } else if is_cont_heap_type(&types_snap, tbl.ty.element().to_wasm().heap) {
                for &w in slice {
                    tracer.mark_cont_word(&store.conts, w);
                }
            }
        }

        for slot in &store.gc.host_roots {
            if slot.alive && !slot.is_exn {
                tracer.mark_gc_word(slot.value);
            }
        }

        store.conts.drain_dropped_host_pins();
        for pinned_handle in store.conts.pinned_host_handles() {
            tracer.mark_cont_word(&store.conts, pinned_handle);
        }

        for exn in &store.gc.exn_objects {
            for &(foff, _is_ext) in &exn.traced_fields {
                let word = unsafe { *(exn.ptr.offset(foff as isize).cast::<u64>()) };
                tracer.mark_gc_word(word);
            }
            if let Some(tag_info) = store
                .tags
                .iter()
                .find(|t| t.global_tag_id == exn.global_tag_id)
            {
                for (&(_, foff, _), pty) in tag_info.fields.iter().zip(&tag_info.param_types) {
                    if is_cont_val_type(&types_snap, pty.to_wasm()) {
                        let word = unsafe { *(exn.ptr.offset(foff as isize).cast::<u64>()) };
                        tracer.mark_cont_word(&store.conts, word);
                    }
                }
            }
        }

        // 2. Fixed-point over GC objects, reachable continuations (bound args + suspended stacks),
        //    and ephemerons/WeakMaps.
        let mut pc_cache = [SafepointPcCacheEntry {
            ret_pc: 0,
            range_idx: 0,
            entry_idx: 0,
        }; 64];
        let mut activated_ephemerons = vec![false; store.gc.ephemerons.len()];
        loop {
            let mut progressed = false;
            while let Some(obj) = tracer.gc_worklist.pop() {
                progressed = true;
                unsafe { tracer.scan_gc_object(obj, &store.conts) };
            }
            while let Some(handle) = tracer.cont_worklist.pop() {
                progressed = true;
                let Some(slot) = store.conts.get(handle) else {
                    continue;
                };
                if let Some(ref bound) = slot.bound {
                    for &wi in &bound.traced_indices {
                        if let Some(&w) = bound.words.get(wi) {
                            tracer.mark_gc_word(w);
                        }
                    }
                    for &wi in &bound.cont_indices {
                        if let Some(&w) = bound.words.get(wi) {
                            tracer.mark_cont_word(&store.conts, w);
                        }
                    }
                }
                if let crate::cont::ContBody::Suspended(ref fiber) = slot.body {
                    unsafe {
                        crate::cont::visit_suspended_fiber_segments(
                            fiber.as_ptr(),
                            |paused_ret_rsp, stop_rsp, stack_lo, stack_hi| {
                                tracer.walk_stack_segment(
                                    &store.pinned_code_ranges,
                                    &mut pc_cache,
                                    paused_ret_rsp,
                                    stop_rsp,
                                );
                                // Conservatively scan the active suspended stack frame slice for
                                // `contref` locals/saved registers (unlisted in SafepointsV3).
                                let scan_lo = if stack_lo != 0 {
                                    paused_ret_rsp.saturating_sub(64).max(stack_lo as u64)
                                } else {
                                    paused_ret_rsp
                                };
                                let scan_hi = if stack_hi != 0 {
                                    stop_rsp.min(stack_hi as u64)
                                } else {
                                    stop_rsp
                                };
                                let mut p = (scan_lo + 7) & !7;
                                while p.saturating_add(8) <= scan_hi {
                                    let w = *(p as *const u64);
                                    tracer.mark_cont_word(&store.conts, w);
                                    p += 8;
                                }
                            },
                        );
                    }
                }
            }
            for (i, e) in store.gc.ephemerons.iter().enumerate() {
                if !e.live || activated_ephemerons[i] {
                    continue;
                }
                if tracer.visited_gc.contains(&e.owner) && tracer.visited_gc.contains(&e.key) {
                    activated_ephemerons[i] = true;
                    if e.value != 0 && (e.value & 1) == 0 && tracer.mark_gc_word(e.value) {
                        progressed = true;
                    }
                }
            }
            let mut ti = 0usize;
            while ti < tracer.live_weak_tables.len() {
                let arr_ptr = tracer.live_weak_tables[ti];
                ti += 1;
                let len = unsafe { *((arr_ptr + 4) as *const u32) } as usize;
                for p in 0..(len / 2) {
                    let k_raw = unsafe { *((arr_ptr + 8 + (p * 8) as u64) as *const u32) };
                    if k_raw == 0 {
                        continue;
                    }
                    let k = super::decode_compressed_slot_word(tracer.arena_base, k_raw);
                    let key_live = (k & 1) != 0 || tracer.visited_gc.contains(&k);
                    if key_live {
                        let v_raw = unsafe { *((arr_ptr + 8 + (p * 8 + 4) as u64) as *const u32) };
                        let v = super::decode_compressed_slot_word(tracer.arena_base, v_raw);
                        if v != 0 && (v & 1) == 0 && tracer.mark_gc_word(v) {
                            progressed = true;
                        }
                    }
                }
            }
            if !progressed {
                break;
            }
        }
        tracer.live_conts
    };

    let (reclaimed, dead_suspended) = store.conts.take_unreachable(&live_conts);
    if reclaimed > 0 {
        if store.gc.inc_phase == IncrementalPhase::Sweeping {
            unsafe { finish_incremental_sweep(store) };
        } else {
            store.gc.abort_incremental_mark();
        }
    }
    let store_ptr = store as *mut StoreInner;
    for mut fiber in dead_suspended {
        crate::cont::abort_cont_fiber(store_ptr, &mut fiber);
        drop(fiber);
    }
    reclaimed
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

    #[test]
    fn host_init_allocations_do_not_push_recycled_old_bytes_into_satb_buffer() {
        let mut cfg = Config::new();
        cfg.collector(Collector::Copying)
            .wasm_gc(true)
            .gc_heap_initial_size(512 * 1024)
            .incremental_gc_marking(false);
        let engine = Engine::new(&cfg).unwrap();
        let mut store = Store::new(&engine, ());

        let i64_arr_ty = ArrayType::new(
            &engine,
            FieldType::new(Mutability::Var, StorageType::ValType(ValType::I64)),
        );
        let i64_arr_pre = ArrayRefPre::new(&store, i64_arr_ty);
        let ref_arr_ty = ArrayType::new(
            &engine,
            FieldType::new(Mutability::Var, StorageType::ValType(ValType::ANYREF)),
        );
        let ref_arr_pre = ArrayRefPre::new(&store, ref_arr_ty);
        let node_ty = StructType::new(
            &engine,
            [
                FieldType::new(Mutability::Var, StorageType::ValType(ValType::I64)),
                FieldType::new(Mutability::Var, StorageType::ValType(ValType::ANYREF)),
            ],
        )
        .unwrap();
        let node_pre = StructRefPre::new(&store, node_ty);

        // 1. Place a live Old struct containing an invalid header bit-pattern (`kind == 4`) inside
        //    its payload at `+8`, so any bogus Old-aligned SATB pointer pointing to `anchor + 8`
        //    would immediately crash STW Remark if mistakenly pushed into `satb_buffer`.
        let anchor = StructRef::new(
            &mut store,
            &node_pre,
            &[Val::I64(0xdead_beef_0000_0004u64 as i64), Val::AnyRef(None)],
        )
        .unwrap()
        .to_owned_rooted(&mut store)
        .unwrap();
        // Extra Old chain so `gc_incremental_step(1)` leaves `mark_phase_active == true`.
        let mut keep = Vec::new();
        for i in 0..32 {
            let n = StructRef::new(&mut store, &node_pre, &[Val::I64(i), Val::AnyRef(None)])
                .unwrap()
                .to_owned_rooted(&mut store)
                .unwrap();
            keep.push(n);
        }
        store.gc(None).unwrap();

        let bogus_interior_old_ptr = {
            let mut scope = RootScope::new(&mut store);
            let a = anchor.to_rooted(&mut scope);
            let raw = a.read_abi_word(&scope.store.inner).unwrap();
            raw + 8
        };
        assert_eq!(bogus_interior_old_ptr & 7, 0);

        // 2. Allocate two large (>= 32 KiB) Old-space i64 arrays filled with `bogus_interior_old_ptr`,
        //    plus a trailing live Old sentinel so sweeping turns both i64 arrays into interior
        //    free-list holes (still holding `bogus_interior_old_ptr` bytes in Old Space!).
        {
            let mut scope = RootScope::new(&mut store);
            let _poison1 = ArrayRef::new(
                &mut scope,
                &i64_arr_pre,
                &Val::I64(bogus_interior_old_ptr as i64),
                5 * 1024, // 40 KiB > LARGE_OBJECT_THRESHOLD
            )
            .unwrap();
            let _poison2 = ArrayRef::new(
                &mut scope,
                &i64_arr_pre,
                &Val::I64(bogus_interior_old_ptr as i64),
                5 * 1024,
            )
            .unwrap();
        }
        let tail_sentinel = ArrayRef::new(&mut store, &i64_arr_pre, &Val::I64(1), 5 * 1024)
            .unwrap()
            .to_owned_rooted(&mut store)
            .unwrap();
        store.gc(None).unwrap();
        assert!(
            store.gc_old_free_bytes() >= 64 * 1024,
            "expected recycled Old free-list blocks holding stale bytes"
        );

        // 3. Start incremental marking (pausing mid-mark).
        assert!(
            !store.gc_incremental_step(1).unwrap(),
            "incremental mark must remain active"
        );
        assert!(store.inner.gc.mark_phase_active);

        // 4. Allocate `ArrayRef::new` (non-zero init), `ArrayRef::new_fixed`, and `StructRef::new`
        //    into recycled Old Space during active incremental marking.
        let mut scope = RootScope::new(&mut store);
        let anchor_val: Val = anchor.to_rooted(&mut scope).to_anyref().into();
        let arr_init = ArrayRef::new(&mut scope, &ref_arr_pre, &anchor_val, 4 * 1024 + 16).unwrap();
        let fixed_elems = vec![anchor_val; 4 * 1024 + 16];
        let arr_fixed = ArrayRef::new_fixed(&mut scope, &ref_arr_pre, &fixed_elems).unwrap();
        let s_new = StructRef::new(&mut scope, &node_pre, &[Val::I64(77), anchor_val]).unwrap();

        assert!(
            scope.store.inner.gc.satb_buffer.is_empty(),
            "fresh host allocations must never push recycled Old storage into satb_buffer"
        );
        let arr_init = arr_init.to_owned_rooted(&mut scope).unwrap();
        let arr_fixed = arr_fixed.to_owned_rooted(&mut scope).unwrap();
        let s_new = s_new.to_owned_rooted(&mut scope).unwrap();
        drop(scope);

        // 5. Complete STW Remark + Sweep cleanly without crashing on `bogus_interior_old_ptr`.
        while !store.gc_incremental_step(64).unwrap() {}
        assert!(!store.inner.gc.mark_phase_active);

        // 6. Verify all allocated objects remain valid and intact.
        let mut scope = RootScope::new(&mut store);
        assert_eq!(
            arr_init.to_rooted(&mut scope).len(&scope).unwrap(),
            4 * 1024 + 16
        );
        assert_eq!(
            arr_fixed.to_rooted(&mut scope).len(&scope).unwrap(),
            4 * 1024 + 16
        );
        assert_eq!(
            s_new
                .to_rooted(&mut scope)
                .field(&mut scope, 0)
                .unwrap()
                .i64(),
            Some(77)
        );
        let _ = (keep, tail_sentinel);
    }

    #[test]
    fn incremental_sweep_lifecycle_card_sharing_stale_nursery_and_mid_sweep_promotions() {
        use super::super::IncrementalPhase;

        let mut cfg = Config::new();
        cfg.collector(Collector::Copying)
            .wasm_gc(true)
            .gc_heap_initial_size(256 * 1024)
            .incremental_gc_marking(false);
        let engine = Engine::new(&cfg).unwrap();
        let mut store = Store::new(&engine, ());

        let node_ty = StructType::new(
            &engine,
            [
                FieldType::new(Mutability::Var, StorageType::ValType(ValType::I64)),
                FieldType::new(Mutability::Var, StorageType::ValType(ValType::ANYREF)),
            ],
        )
        .unwrap();
        let node_pre = StructRefPre::new(&store, node_ty);
        let i64_arr_ty = ArrayType::new(
            &engine,
            FieldType::new(Mutability::Var, StorageType::ValType(ValType::I64)),
        );
        let i64_arr_pre = ArrayRefPre::new(&store, i64_arr_ty);

        assert!(!store.gc_incremental_active());
        assert_eq!(store.inner.gc.inc_phase, IncrementalPhase::Idle);

        // Build interleaved dead and live Old objects sharing 512-byte cards, plus a live tail
        // sentinel so dead interior objects become coalesced free-list holes.
        let mut live_nodes = Vec::new();
        let mut dead_nodes = Vec::new();
        {
            let mut scope = RootScope::new(&mut store);
            for i in 0..80i64 {
                let n = StructRef::new(&mut scope, &node_pre, &[Val::I64(i), Val::AnyRef(None)])
                    .unwrap()
                    .to_owned_rooted(&mut scope)
                    .unwrap();
                if i % 3 == 0 {
                    live_nodes.push(n);
                } else {
                    dead_nodes.push(n);
                }
            }
        }
        // Promote all 80 nodes into Old Space.
        store.gc(None).unwrap();

        // Point every soon-to-be-dead Old node at a Young Nursery object, then drop dead_nodes!
        // During STW Remark, dead_nodes are unmarked so their fields retain STALE Nursery addresses.
        {
            let mut scope = RootScope::new(&mut store);
            for d in &dead_nodes {
                let young = StructRef::new(
                    &mut scope,
                    &node_pre,
                    &[Val::I64(0xdead_0000), Val::AnyRef(None)],
                )
                .unwrap();
                d.to_rooted(&mut scope)
                    .set_field(&mut scope, 1, young.to_anyref().into())
                    .unwrap();
            }
        }
        drop(dead_nodes);

        // 1. Advance Marking slices until STW Remark transitions into `IncrementalPhase::Sweeping`!
        let mut mark_steps = 0usize;
        while store.inner.gc.inc_phase != IncrementalPhase::Sweeping {
            let done = store.gc_incremental_step(4).unwrap();
            assert!(!done, "must enter Sweeping phase before finishing");
            assert!(store.gc_incremental_active());
            mark_steps += 1;
            assert!(mark_steps < 64);
        }
        assert!(!store.inner.gc.mark_phase_active);
        assert!(store.gc_incremental_active());
        assert_eq!(store.inner.gc.inc_phase, IncrementalPhase::Sweeping);

        // 2. Sweep a partial prefix (leaving most of Old Space unswept with stale Nursery ptrs!),
        //    then overwrite Nursery with raw i64 arrays, mutate LIVE Old nodes sharing cards with
        //    UNSWEPT dead Old nodes to point to new Young objects, and trigger a Minor GC!
        assert!(!store.gc_incremental_step(8).unwrap());
        assert_eq!(store.inner.gc.inc_phase, IncrementalPhase::Sweeping);
        let old_alloc_before_promo = store.inner.gc.old_alloc_ptr;
        assert!(store.inner.gc.inc_sweep_cursor < store.inner.gc.inc_sweep_end);

        {
            let mut scope = RootScope::new(&mut store);
            // Poison Nursery addresses with raw i64 payload arrays (invalid GC headers inside!).
            for _ in 0..8 {
                let _ = ArrayRef::new(
                    &mut scope,
                    &i64_arr_pre,
                    &Val::I64(0xdead_beef_0000_0004u64 as i64),
                    128,
                )
                .unwrap();
            }
            // Mutate every live Old node (many still unswept >= sweep_cursor!) to point to fresh
            // Young structs, dirtying cards shared with unswept dead nodes holding stale Nursery ptrs!
            for (idx, live) in live_nodes.iter().enumerate() {
                let fresh_young = StructRef::new(
                    &mut scope,
                    &node_pre,
                    &[Val::I64(10_000 + idx as i64), Val::AnyRef(None)],
                )
                .unwrap();
                live.to_rooted(&mut scope)
                    .set_field(&mut scope, 1, fresh_young.to_anyref().into())
                    .unwrap();
            }
        }

        // Churn Nursery until Minor GC fires mid-Sweeping and promotes the fresh Young structs!
        let minor_before = store.gc_minor_count();
        for i in 0..10_000i64 {
            let mut scope = RootScope::new(&mut store);
            let _ =
                StructRef::new(&mut scope, &node_pre, &[Val::I64(i), Val::AnyRef(None)]).unwrap();
        }
        assert!(
            store.gc_minor_count() > minor_before,
            "expected Minor GC mid-Sweeping"
        );
        assert_eq!(store.inner.gc.inc_phase, IncrementalPhase::Sweeping);
        assert!(
            store.inner.gc.old_alloc_ptr >= old_alloc_before_promo,
            "mid-Sweeping promotions must never shrink old_alloc_ptr"
        );

        // 3. Finish remaining sweep slices via `while store.gc_incremental_active()`.
        let mut sweep_steps = 0usize;
        while store.gc_incremental_active() {
            let _ = store.gc_incremental_step(6).unwrap();
            sweep_steps += 1;
            assert!(sweep_steps < 128);
        }
        assert!(sweep_steps >= 2);
        assert_eq!(store.inner.gc.inc_phase, IncrementalPhase::Idle);
        assert!(store.inner.gc.inc_sweep_slices_completed >= 2);
        assert!(store.gc_old_free_bytes() > 0);
        let old_span = (store.inner.gc.old_alloc_ptr - store.inner.gc.active_old_base()) as usize;
        assert_eq!(
            store.gc_old_live_bytes() + store.gc_old_free_bytes(),
            old_span
        );

        // 4. Verify EVERY live Old node AND its newly promoted child survived intact!
        let mut scope = RootScope::new(&mut store);
        for (idx, live) in live_nodes.iter().enumerate() {
            let r = live.to_rooted(&mut scope);
            assert_eq!(
                r.field(&mut scope, 0).unwrap().i64(),
                Some((idx * 3) as i64)
            );
            let child = r
                .field(&mut scope, 1)
                .unwrap()
                .unwrap_anyref()
                .unwrap()
                .as_struct(&scope)
                .unwrap()
                .unwrap();
            assert_eq!(
                child.field(&mut scope, 0).unwrap().i64(),
                Some(10_000 + idx as i64)
            );
        }
    }

    /// Finding 1 regression: STW Remark bump-promotions MUST record the promoted object in
    /// `scratch_card_first_obj` before publishing the card map for deferred sweeping.
    #[test]
    fn remark_bump_promoted_parent_on_fresh_card_survives_minor_gc_child_write() {
        use super::super::{CARD_BYTES, CARD_SHIFT, IncrementalPhase};

        let mut cfg = Config::new();
        cfg.collector(Collector::Copying)
            .wasm_gc(true)
            .gc_heap_initial_size(256 * 1024)
            .incremental_gc_marking(false);
        let engine = Engine::new(&cfg).unwrap();
        let mut store = Store::new(&engine, ());

        let node_ty = StructType::new(
            &engine,
            [
                FieldType::new(Mutability::Var, StorageType::ValType(ValType::I64)),
                FieldType::new(Mutability::Var, StorageType::ValType(ValType::ANYREF)),
            ],
        )
        .unwrap();
        let node_pre = StructRefPre::new(&store, node_ty);
        let i8_arr_ty = ArrayType::new(&engine, FieldType::new(Mutability::Var, StorageType::I8));
        let i8_arr_pre = ArrayRefPre::new(&store, i8_arr_ty);

        // 1. Place enough live Old objects to end EXACTLY at a 512-byte card boundary so the next
        //    bump-promoted object lands at offset 0 of a brand-new previously empty card!
        let mut anchors = Vec::new();
        // First anchor occupies +64..+512 (448 bytes total = 8B header + 440 i8 elements).
        let pad = ArrayRef::new(&mut store, &i8_arr_pre, &Val::I32(1), 440)
            .unwrap()
            .to_owned_rooted(&mut store)
            .unwrap();
        anchors.push(pad);
        // Add 16 live structs (on cards 1..) to guarantee multi-slice marking, plus pad to card edge.
        let mut live_structs = Vec::new();
        for i in 0..16i64 {
            live_structs.push(
                StructRef::new(&mut store, &node_pre, &[Val::I64(i), Val::AnyRef(None)])
                    .unwrap()
                    .to_owned_rooted(&mut store)
                    .unwrap(),
            );
        }
        store.gc(None).unwrap();
        let old_space_start = store
            .inner
            .gc
            .old_space_start(store.inner.gc.old_active_is_b);
        let rem = (store.inner.gc.old_alloc_ptr as usize - old_space_start) & (CARD_BYTES - 1);
        if rem != 0 {
            let need = CARD_BYTES - rem;
            assert!(need >= 8);
            let filler = ArrayRef::new(&mut store, &i8_arr_pre, &Val::I32(2), (need - 8) as u32)
                .unwrap()
                .to_owned_rooted(&mut store)
                .unwrap();
            anchors.push(filler);
            store.gc(None).unwrap();
        }
        assert_eq!(
            (store.inner.gc.old_alloc_ptr as usize - old_space_start) & (CARD_BYTES - 1),
            0,
            "old_alloc_ptr must sit right at a fresh 512-byte card boundary"
        );
        let fresh_card = (store.inner.gc.old_alloc_ptr as usize - old_space_start) >> CARD_SHIFT;
        assert_eq!(
            store
                .inner
                .gc
                .old_card_first_obj
                .get(fresh_card)
                .copied()
                .unwrap_or(u16::MAX),
            u16::MAX,
            "fresh card must initially have no recorded first object"
        );

        // 2. Start incremental marking, allocate a Nursery `parent` struct while marking is active,
        //    then finish marking into STW Remark -> `IncrementalPhase::Sweeping`!
        assert!(!store.gc_incremental_step(2).unwrap());
        assert_eq!(store.inner.gc.inc_phase, IncrementalPhase::Marking);

        let parent = StructRef::new(&mut store, &node_pre, &[Val::I64(4242), Val::AnyRef(None)])
            .unwrap()
            .to_owned_rooted(&mut store)
            .unwrap();
        let parent_young_ptr = {
            let mut scope = RootScope::new(&mut store);
            parent
                .to_rooted(&mut scope)
                .read_abi_word(&scope.store.inner)
                .unwrap()
        };
        assert!(
            parent_young_ptr >= store.inner.gc.nursery_base(),
            "parent must reside in Young Nursery before Remark"
        );

        while store.inner.gc.inc_phase != IncrementalPhase::Sweeping {
            assert!(!store.gc_incremental_step(4).unwrap());
        }
        assert_eq!(store.inner.gc.inc_phase, IncrementalPhase::Sweeping);

        // Verify `parent` was bump-promoted onto `fresh_card` AND recorded in `old_card_first_obj`!
        let parent_old_ptr = {
            let mut scope = RootScope::new(&mut store);
            parent
                .to_rooted(&mut scope)
                .read_abi_word(&scope.store.inner)
                .unwrap()
        };
        let parent_card = ((parent_old_ptr as usize) - old_space_start) >> CARD_SHIFT;
        assert_eq!(parent_card, fresh_card);
        assert_eq!(
            store.inner.gc.old_card_first_obj[fresh_card], 0,
            "Remark bump-promoted parent on fresh card MUST be recorded in old_card_first_obj"
        );

        // 3. Before sweeping reaches `fresh_card`, write a Young Nursery `child` into `parent`
        //    (dirtying `fresh_card`), drop direct root to `child`, and trigger Minor GC!
        {
            let mut scope = RootScope::new(&mut store);
            let child = StructRef::new(
                &mut scope,
                &node_pre,
                &[Val::I64(99_999), Val::AnyRef(None)],
            )
            .unwrap();
            parent
                .to_rooted(&mut scope)
                .set_field(&mut scope, 1, child.to_anyref().into())
                .unwrap();
        }
        let minor_before = store.gc_minor_count();
        for i in 0..8_000i64 {
            let mut scope = RootScope::new(&mut store);
            let _ =
                StructRef::new(&mut scope, &node_pre, &[Val::I64(i), Val::AnyRef(None)]).unwrap();
        }
        assert!(store.gc_minor_count() > minor_before);

        // 4. Finish incremental sweeping + run a full GC and verify `child` survived intact!
        while store.gc_incremental_active() {
            let _ = store.gc_incremental_step(4).unwrap();
        }
        store.gc(None).unwrap();
        let mut scope = RootScope::new(&mut store);
        let child_ref = parent
            .to_rooted(&mut scope)
            .field(&mut scope, 1)
            .unwrap()
            .unwrap_anyref()
            .unwrap()
            .as_struct(&scope)
            .unwrap()
            .unwrap();
        assert_eq!(child_ref.field(&mut scope, 0).unwrap().i64(), Some(99_999));
        let _ = (anchors, live_structs);
    }

    /// Finding 2 regression: Sweeping a multi-card dead array MUST finalize `old_card_first_obj`
    /// across its entire swept byte range before publishing the hole, so an inter-slice split
    /// allocation on an interior card is NOT wiped out when the next sweep slice runs.
    #[test]
    fn incremental_sweep_finalizes_multi_card_dead_array_before_split_allocation() {
        use super::super::{CARD_BYTES, CARD_SHIFT, IncrementalPhase};

        let mut cfg = Config::new();
        cfg.collector(Collector::Copying)
            .wasm_gc(true)
            .gc_heap_initial_size(256 * 1024)
            .incremental_gc_marking(false);
        let engine = Engine::new(&cfg).unwrap();
        let mut store = Store::new(&engine, ());

        let node_ty = StructType::new(
            &engine,
            [
                FieldType::new(Mutability::Var, StorageType::ValType(ValType::I64)),
                FieldType::new(Mutability::Var, StorageType::ValType(ValType::ANYREF)),
            ],
        )
        .unwrap();
        let node_pre = StructRefPre::new(&store, node_ty);
        let i8_arr_ty = ArrayType::new(&engine, FieldType::new(Mutability::Var, StorageType::I8));
        let i8_arr_pre = ArrayRefPre::new(&store, i8_arr_ty);

        // 1. Allocate a multi-card dead array `big_dead` (8 KiB = 16 cards) at the front of Old
        //    Space, followed by live structs so sweeping spans multiple slices.
        //    Allocate inside a `RootScope` so dropping `big_dead` actually unroots it!
        let (big_dead, tail_live) = {
            let mut scope = RootScope::new(&mut store);
            let big_dead = ArrayRef::new(&mut scope, &i8_arr_pre, &Val::I32(0x5a), 8 * 1024 - 8)
                .unwrap()
                .to_owned_rooted(&mut scope)
                .unwrap();
            let mut tail_live = Vec::new();
            for i in 0..24i64 {
                tail_live.push(
                    StructRef::new(&mut scope, &node_pre, &[Val::I64(i), Val::AnyRef(None)])
                        .unwrap()
                        .to_owned_rooted(&mut scope)
                        .unwrap(),
                );
            }
            (big_dead, tail_live)
        };
        store.gc(None).unwrap();
        let old_space_start = store
            .inner
            .gc
            .old_space_start(store.inner.gc.old_active_is_b);
        let big_dead_ptr = {
            let mut scope = RootScope::new(&mut store);
            big_dead
                .to_rooted(&mut scope)
                .read_abi_word(&scope.store.inner)
                .unwrap()
        };
        let big_dead_end = big_dead_ptr + 8 * 1024;
        drop(big_dead);

        // 2. Drive marking into `IncrementalPhase::Sweeping`.
        while store.inner.gc.inc_phase != IncrementalPhase::Sweeping {
            assert!(!store.gc_incremental_step(4).unwrap());
        }
        assert_eq!(store.inner.gc.inc_sweep_cursor, big_dead_ptr);

        // 3. Sweep ONLY `big_dead` in a single 1-object slice!
        assert!(!store.gc_incremental_step(1).unwrap());
        assert_eq!(store.inner.gc.inc_phase, IncrementalPhase::Sweeping);
        assert_eq!(store.inner.gc.inc_sweep_cursor, big_dead_end);
        assert_eq!(store.gc_old_free_bytes(), 8 * 1024);

        // 4. Split the freed 8 KiB hole via two Minor GC promotions: first promote a 2 KiB spacer
        //    array into `[big_dead_ptr .. big_dead_ptr + 2048)` leaving the remainder `[+2048..]`
        //    in `old_free_lists`, then promote a live `holder` struct which lands deterministically
        //    on interior card 4 (`big_dead_ptr + 2048`)!
        let spacer = {
            let mut scope = RootScope::new(&mut store);
            ArrayRef::new(&mut scope, &i8_arr_pre, &Val::I32(7), 2048 - 8)
                .unwrap()
                .to_owned_rooted(&mut scope)
                .unwrap()
        };
        let minor_before = store.gc_minor_count();
        for i in 0..8_000i64 {
            let mut scope = RootScope::new(&mut store);
            let _ =
                StructRef::new(&mut scope, &node_pre, &[Val::I64(i), Val::AnyRef(None)]).unwrap();
        }
        assert!(store.gc_minor_count() > minor_before);
        let holder = {
            let mut scope = RootScope::new(&mut store);
            StructRef::new(&mut scope, &node_pre, &[Val::I64(777), Val::AnyRef(None)])
                .unwrap()
                .to_owned_rooted(&mut scope)
                .unwrap()
        };
        let minor_before_holder = store.gc_minor_count();
        for i in 0..8_000i64 {
            let mut scope = RootScope::new(&mut store);
            let _ =
                StructRef::new(&mut scope, &node_pre, &[Val::I64(i), Val::AnyRef(None)]).unwrap();
        }
        assert!(store.gc_minor_count() > minor_before_holder);
        assert_eq!(store.inner.gc.inc_phase, IncrementalPhase::Sweeping);

        let holder_ptr = {
            let mut scope = RootScope::new(&mut store);
            holder
                .to_rooted(&mut scope)
                .read_abi_word(&scope.store.inner)
                .unwrap()
        };
        assert!(
            holder_ptr >= big_dead_ptr + CARD_BYTES as u64
                && holder_ptr < big_dead_end - CARD_BYTES as u64,
            "holder ({holder_ptr:#x}) must land on an interior card inside [{big_dead_ptr:#x}..{big_dead_end:#x})"
        );
        let holder_card = ((holder_ptr as usize) - old_space_start) >> CARD_SHIFT;
        assert_ne!(store.inner.gc.old_card_first_obj[holder_card], u16::MAX);

        // 5. Resume and finish sweeping! The next slice MUST NOT clear `holder_card`.
        while store.gc_incremental_active() {
            let _ = store.gc_incremental_step(4).unwrap();
        }
        assert_ne!(
            store.inner.gc.old_card_first_obj[holder_card],
            u16::MAX,
            "resuming sweep erased interior card metadata for live split-allocated object!"
        );

        // 6. Mutate `holder` to point to a fresh Young Nursery child, drop direct root, and run
        //    Minor GC + Major GC to verify `holder`'s child is traced via `holder_card`!
        {
            let mut scope = RootScope::new(&mut store);
            let child = StructRef::new(
                &mut scope,
                &node_pre,
                &[Val::I64(88_888), Val::AnyRef(None)],
            )
            .unwrap();
            holder
                .to_rooted(&mut scope)
                .set_field(&mut scope, 1, child.to_anyref().into())
                .unwrap();
        }
        let minor_before2 = store.gc_minor_count();
        for i in 0..8_000i64 {
            let mut scope = RootScope::new(&mut store);
            let _ =
                StructRef::new(&mut scope, &node_pre, &[Val::I64(i), Val::AnyRef(None)]).unwrap();
        }
        assert!(store.gc_minor_count() > minor_before2);
        store.gc(None).unwrap();

        let mut scope = RootScope::new(&mut store);
        let child_ref = holder
            .to_rooted(&mut scope)
            .field(&mut scope, 1)
            .unwrap()
            .unwrap_anyref()
            .unwrap()
            .as_struct(&scope)
            .unwrap()
            .unwrap();
        assert_eq!(child_ref.field(&mut scope, 0).unwrap().i64(), Some(88_888));
        let _ = (spacer, tail_live);
    }

    /// Finding 3 regression: If `restore_snapshot` fails during destination Old-space commit,
    /// the original live heap MUST retain its active `IncrementalPhase::Sweeping` state and
    /// sweep bounds so subsequent Minor GCs never scan unswept dead Old objects!
    #[test]
    fn failed_snapshot_restore_old_commit_preserves_incremental_sweep_state() {
        use super::super::IncrementalPhase;

        let mut cfg = Config::new();
        cfg.collector(Collector::Copying)
            .wasm_gc(true)
            .gc_heap_initial_size(256 * 1024)
            .incremental_gc_marking(false);
        let engine = Engine::new(&cfg).unwrap();

        let node_ty = StructType::new(
            &engine,
            [
                FieldType::new(Mutability::Var, StorageType::ValType(ValType::I64)),
                FieldType::new(Mutability::Var, StorageType::ValType(ValType::ANYREF)),
            ],
        )
        .unwrap();
        let i64_arr_ty = ArrayType::new(
            &engine,
            FieldType::new(Mutability::Var, StorageType::ValType(ValType::I64)),
        );

        // 1. Capture a valid snapshot from a clean source Store.
        let snap = {
            let mut src = Store::new(&engine, ());
            let pre = StructRefPre::new(&src, node_ty.clone());
            let obj = StructRef::new(&mut src, &pre, &[Val::I64(1), Val::AnyRef(None)])
                .unwrap()
                .to_owned_rooted(&mut src)
                .unwrap();
            let eq = {
                let mut scope = RootScope::new(&mut src);
                obj.to_rooted(&mut scope)
                    .to_eqref()
                    .to_owned_rooted(&mut scope)
                    .unwrap()
            };
            src.capture_snapshot(&[&eq]).unwrap()
        };

        // 2. Build a destination Store mid-`IncrementalPhase::Sweeping` with unswept dead Old
        //    objects sharing 512-byte cards with live Old objects AND holding stale Nursery ptrs.
        let mut dest = Store::new(&engine, ());
        let node_pre = StructRefPre::new(&dest, node_ty);
        let i64_arr_pre = ArrayRefPre::new(&dest, i64_arr_ty);
        let mut live_nodes = Vec::new();
        let mut dead_nodes = Vec::new();
        {
            let mut scope = RootScope::new(&mut dest);
            for i in 0..60i64 {
                let n = StructRef::new(&mut scope, &node_pre, &[Val::I64(i), Val::AnyRef(None)])
                    .unwrap()
                    .to_owned_rooted(&mut scope)
                    .unwrap();
                if i % 3 == 0 {
                    live_nodes.push(n);
                } else {
                    dead_nodes.push(n);
                }
            }
        }
        dest.gc(None).unwrap();
        {
            let mut scope = RootScope::new(&mut dest);
            for d in &dead_nodes {
                let young = StructRef::new(
                    &mut scope,
                    &node_pre,
                    &[Val::I64(0xdead), Val::AnyRef(None)],
                )
                .unwrap();
                d.to_rooted(&mut scope)
                    .set_field(&mut scope, 1, young.to_anyref().into())
                    .unwrap();
            }
        }
        drop(dead_nodes);

        while dest.inner.gc.inc_phase != IncrementalPhase::Sweeping {
            assert!(!dest.gc_incremental_step(4).unwrap());
        }
        assert!(!dest.gc_incremental_step(4).unwrap());
        let saved_cursor = dest.inner.gc.inc_sweep_cursor;
        let saved_end = dest.inner.gc.inc_sweep_end;
        assert!(saved_cursor < saved_end);

        // 3. Inject an Old-space commit failure in `restore_snapshot`!
        dest.inner.gc.fail_next_old_commit = true;
        let err = dest.restore_snapshot(&snap).unwrap_err();
        assert!(
            err.downcast_ref::<crate::GcHeapOutOfMemory>().is_some(),
            "expected GcHeapOutOfMemory on Old-space commit failure, got: {err}"
        );
        // Incremental sweeping state and bounds MUST remain completely intact!
        assert_eq!(dest.inner.gc.inc_phase, IncrementalPhase::Sweeping);
        assert_eq!(dest.inner.gc.inc_sweep_cursor, saved_cursor);
        assert_eq!(dest.inner.gc.inc_sweep_end, saved_end);

        // 4. Poison Nursery, dirty shared cards on live Old objects with fresh Young children,
        //    and trigger Minor GC! Unswept dead Old objects MUST still be filtered out safely.
        {
            let mut scope = RootScope::new(&mut dest);
            for _ in 0..8 {
                let _ = ArrayRef::new(
                    &mut scope,
                    &i64_arr_pre,
                    &Val::I64(0xdead_beef_0000_0004u64 as i64),
                    128,
                )
                .unwrap();
            }
            for (idx, live) in live_nodes.iter().enumerate() {
                let fresh = StructRef::new(
                    &mut scope,
                    &node_pre,
                    &[Val::I64(50_000 + idx as i64), Val::AnyRef(None)],
                )
                .unwrap();
                live.to_rooted(&mut scope)
                    .set_field(&mut scope, 1, fresh.to_anyref().into())
                    .unwrap();
            }
        }
        let minor_before = dest.gc_minor_count();
        for i in 0..8_000i64 {
            let mut scope = RootScope::new(&mut dest);
            let _ =
                StructRef::new(&mut scope, &node_pre, &[Val::I64(i), Val::AnyRef(None)]).unwrap();
        }
        assert!(dest.gc_minor_count() > minor_before);

        while dest.gc_incremental_active() {
            let _ = dest.gc_incremental_step(4).unwrap();
        }
        assert_eq!(dest.inner.gc.inc_phase, IncrementalPhase::Idle);

        let mut scope = RootScope::new(&mut dest);
        for (idx, live) in live_nodes.iter().enumerate() {
            let child = live
                .to_rooted(&mut scope)
                .field(&mut scope, 1)
                .unwrap()
                .unwrap_anyref()
                .unwrap()
                .as_struct(&scope)
                .unwrap()
                .unwrap();
            assert_eq!(
                child.field(&mut scope, 0).unwrap().i64(),
                Some(50_000 + idx as i64)
            );
        }
    }

    /// Finding 4 regression: `gc_incremental_step(1)` MUST coalesce contiguous interior dead runs
    /// into a single free block AND trim contiguous dead suffixes completely back to `old_alloc_ptr`.
    #[test]
    fn incremental_sweep_step_1_coalesces_interior_runs_and_trims_contiguous_dead_suffix() {
        use super::super::IncrementalPhase;

        let mut cfg = Config::new();
        cfg.collector(Collector::Copying)
            .wasm_gc(true)
            .gc_heap_initial_size(256 * 1024)
            .incremental_gc_marking(false);
        let engine = Engine::new(&cfg).unwrap();
        let mut store = Store::new(&engine, ());

        let node_ty = StructType::new(
            &engine,
            [
                FieldType::new(Mutability::Var, StorageType::ValType(ValType::I64)),
                FieldType::new(Mutability::Var, StorageType::ValType(ValType::ANYREF)),
            ],
        )
        .unwrap();
        let node_pre = StructRefPre::new(&store, node_ty);

        // Layout in Old Space after promotion:
        //   [anchor (live)] [20 dead interior structs] [mid (live)] [30 dead suffix structs]
        let (anchor, dead_interior, mid, dead_suffix) = {
            let mut scope = RootScope::new(&mut store);
            let anchor = StructRef::new(&mut scope, &node_pre, &[Val::I64(111), Val::AnyRef(None)])
                .unwrap()
                .to_owned_rooted(&mut scope)
                .unwrap();
            let mut dead_interior = Vec::new();
            for i in 0..20i64 {
                dead_interior.push(
                    StructRef::new(
                        &mut scope,
                        &node_pre,
                        &[Val::I64(1000 + i), Val::AnyRef(None)],
                    )
                    .unwrap()
                    .to_owned_rooted(&mut scope)
                    .unwrap(),
                );
            }
            let mid = StructRef::new(&mut scope, &node_pre, &[Val::I64(222), Val::AnyRef(None)])
                .unwrap()
                .to_owned_rooted(&mut scope)
                .unwrap();
            let mut dead_suffix = Vec::new();
            for i in 0..30i64 {
                dead_suffix.push(
                    StructRef::new(
                        &mut scope,
                        &node_pre,
                        &[Val::I64(2000 + i), Val::AnyRef(None)],
                    )
                    .unwrap()
                    .to_owned_rooted(&mut scope)
                    .unwrap(),
                );
            }
            (anchor, dead_interior, mid, dead_suffix)
        };
        store.gc(None).unwrap();

        let old_base = store.inner.gc.active_old_base();
        let (anchor_ptr, mid_ptr) = {
            let mut scope = RootScope::new(&mut store);
            let a = anchor
                .to_rooted(&mut scope)
                .read_abi_word(&scope.store.inner)
                .unwrap();
            let m = mid
                .to_rooted(&mut scope)
                .read_abi_word(&scope.store.inner)
                .unwrap();
            (a, m)
        };
        // Struct { i64, anyref } = 8B hdr + 8B i64 + 8B ref = 24 bytes each.
        let obj_size = 24u64;
        assert_eq!(anchor_ptr, old_base);
        assert_eq!(mid_ptr, old_base + 21 * obj_size);
        let expected_trimmed_alloc = mid_ptr + obj_size;
        assert_eq!(store.inner.gc.old_alloc_ptr, old_base + 52 * obj_size);

        drop(dead_interior);
        drop(dead_suffix);

        // Drive marking into `IncrementalPhase::Sweeping`.
        while store.inner.gc.inc_phase != IncrementalPhase::Sweeping {
            let _ = store.gc_incremental_step(1).unwrap();
        }
        assert_eq!(store.inner.gc.inc_phase, IncrementalPhase::Sweeping);

        // Sweep the ENTIRE Old heap strictly 1 object per slice!
        let mut sweep_slices = 0usize;
        while store.gc_incremental_active() {
            let _ = store.gc_incremental_step(1).unwrap();
            sweep_slices += 1;
            assert!(sweep_slices <= 64);
        }
        assert_eq!(sweep_slices, 52);
        assert_eq!(store.inner.gc.inc_phase, IncrementalPhase::Idle);

        // 1. ALL 30 contiguous dead suffix objects must be trimmed cleanly back to `old_alloc_ptr`!
        assert_eq!(
            store.inner.gc.old_alloc_ptr, expected_trimmed_alloc,
            "1-object-budget incremental sweep failed to trim entire contiguous dead suffix!"
        );
        // 2. ALL 20 contiguous interior dead objects must coalesce into ONE single free block!
        let total_blocks: usize = store
            .inner
            .gc
            .old_free_lists
            .bins
            .iter()
            .map(Vec::len)
            .sum();
        assert_eq!(
            total_blocks, 1,
            "20 contiguous interior dead objects must coalesce into 1 free block, got {total_blocks}"
        );
        assert_eq!(store.gc_old_free_bytes(), (20 * obj_size) as usize);
        assert_eq!(store.gc_old_live_bytes(), (2 * obj_size) as usize);
        assert_eq!(
            store.gc_old_live_bytes() + store.gc_old_free_bytes(),
            (store.inner.gc.old_alloc_ptr - old_base) as usize
        );

        // 3. Verify live objects survive subsequent GC cleanly!
        store.gc(None).unwrap();
        let mut scope = RootScope::new(&mut store);
        assert_eq!(
            anchor
                .to_rooted(&mut scope)
                .field(&mut scope, 0)
                .unwrap()
                .i64(),
            Some(111)
        );
        assert_eq!(
            mid.to_rooted(&mut scope)
                .field(&mut scope, 0)
                .unwrap()
                .i64(),
            Some(222)
        );
    }
}
