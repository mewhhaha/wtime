//! Heap reservation, page management, and host root storage.

#[cfg(target_os = "linux")]
use super::NURSERY_RESERVE_BYTES;
use super::{
    ARENA_TOTAL_BYTES, CAGE_ALIGN_BYTES, CARD_BYTES, CARD_SHIFT, CARD_TABLE_OFFSET,
    ExternArenaSlot, FREE_LIST_BINS, GC_ADDR_RANGE_BYTES, GC_HDR_KIND_FREE, GcHeap, HostRootSlot,
    IncrementalPhase, NURSERY_OFFSET, OLD_A_OFFSET, OLD_B_OFFSET, OLD_SPACE_CARDS_BYTES,
    OldFreeLists, SEMI_SPACE_RESERVE_BYTES, SPACE_START_PAD, StoreExnBox, encode_free_block_hdr,
    page_extent, record_card_first_obj_min,
};

use crate::abi::{StoreState, decode_host_extern_slot, encode_host_extern_raw};
use crate::error::{Error, Result};
use crate::signal::InterruptHandle;

use std::any::Any;
use std::collections::{HashMap, HashSet};

impl OldFreeLists {
    pub(crate) fn new() -> Self {
        Self {
            bins: std::array::from_fn(|_| Vec::new()),
            non_empty_mask: 0,
            total_free_bytes: 0,
            sweep_tail_start: 0,
            sweep_tail_end: 0,
        }
    }

    #[inline]
    pub(crate) fn bin_for_size(size_bytes: usize) -> usize {
        debug_assert!(size_bytes >= 8 && (size_bytes & 7) == 0);
        if size_bytes <= 128 {
            (size_bytes >> 3) - 1
        } else {
            let log2 = (usize::BITS - 1 - size_bytes.leading_zeros()) as usize;
            (16 + log2.saturating_sub(7)).min(FREE_LIST_BINS - 1)
        }
    }

    #[inline]
    pub(crate) fn clear(&mut self) {
        let mut mask = self.non_empty_mask;
        while mask != 0 {
            let b = mask.trailing_zeros() as usize;
            mask &= mask - 1;
            self.bins[b].clear();
        }
        self.non_empty_mask = 0;
        self.total_free_bytes = 0;
        self.sweep_tail_start = 0;
        self.sweep_tail_end = 0;
    }

    #[inline]
    pub(crate) fn set_sweep_tail(&mut self, start: u64, end: u64) {
        self.sweep_tail_start = start;
        self.sweep_tail_end = end;
    }

    #[inline]
    pub(crate) fn clear_sweep_tail(&mut self) {
        self.sweep_tail_start = 0;
        self.sweep_tail_end = 0;
    }

    #[inline]
    pub(crate) fn take_sweep_tail_ending_at(&mut self, end: u64) -> Option<u64> {
        let start = self.sweep_tail_start;
        let cur_end = self.sweep_tail_end;
        self.sweep_tail_start = 0;
        self.sweep_tail_end = 0;
        if start != 0 && cur_end == end {
            Some(start)
        } else {
            None
        }
    }

    /// Removes the exact free block `(ptr, size_bytes)` from its size-class bin if present.
    pub(crate) fn remove_block(&mut self, ptr: u64, size_bytes: usize) -> bool {
        let b = Self::bin_for_size(size_bytes);
        let bin = &mut self.bins[b];
        if let Some(pos) = bin
            .iter()
            .rposition(|&(p, sz)| p == ptr && sz == size_bytes)
        {
            bin.swap_remove(pos);
            if bin.is_empty() {
                self.non_empty_mask &= !(1u32 << b);
            }
            self.total_free_bytes -= size_bytes;
            if self.sweep_tail_start == ptr && self.sweep_tail_end == ptr + size_bytes as u64 {
                self.clear_sweep_tail();
            }
            true
        } else {
            false
        }
    }

    #[inline]
    pub(crate) fn push(&mut self, ptr: u64, size_bytes: usize) {
        debug_assert!(size_bytes >= 8 && (size_bytes & 7) == 0);
        unsafe {
            *(ptr as *mut u64) = encode_free_block_hdr(size_bytes as u64);
        }
        let b = Self::bin_for_size(size_bytes);
        self.bins[b].push((ptr, size_bytes));
        self.non_empty_mask |= 1u32 << b;
        self.total_free_bytes += size_bytes;
    }

    /// Returns `true` if a single free-list block of at least `size_bytes` is available.
    pub(crate) fn has_block_at_least(&self, size_bytes: usize) -> bool {
        let start_bin = Self::bin_for_size(size_bytes);
        let avail = self.non_empty_mask & (!0u32 << start_bin);
        if avail == 0 {
            return false;
        }
        // Any non-empty bin strictly above `start_bin` (except when `start_bin == last`) is
        // guaranteed to hold blocks strictly larger than `size_bytes`.
        if start_bin + 1 < FREE_LIST_BINS && (self.non_empty_mask & (!0u32 << (start_bin + 1))) != 0
        {
            return true;
        }
        self.bins[start_bin].iter().any(|&(_, sz)| sz >= size_bytes)
    }

    /// Pops a free block of at least `size_bytes`, splitting and re-inserting any `>= 8` B tail
    /// (recording its start header in `card_first_obj` so dirty card walks remain exact).
    #[inline]
    pub(crate) fn alloc(
        &mut self,
        size_bytes: usize,
        card_first_obj: &mut Vec<u16>,
        old_space_start: usize,
        write_watch: Option<(usize, usize, usize, usize, usize)>,
    ) -> Option<u64> {
        let start_bin = Self::bin_for_size(size_bytes);
        let mut mask = self.non_empty_mask & (!0u32 << start_bin);
        if mask == 0 {
            return None;
        }

        while mask != 0 {
            let b = mask.trailing_zeros() as usize;
            mask &= mask - 1;
            let bin = &mut self.bins[b];
            let chosen = if b > start_bin || size_bytes <= 128 {
                // Exact small bin or strictly larger log2 bin: any block fits in O(1)!
                bin.pop()
            } else {
                // Same log2 bin: scan from back (up to 32 entries, or all entries in the large bin).
                let limit = if b == FREE_LIST_BINS - 1 {
                    bin.len()
                } else {
                    bin.len().min(32)
                };
                let mut found_idx = None;
                for i in (bin.len() - limit..bin.len()).rev() {
                    if bin[i].1 >= size_bytes {
                        found_idx = Some(i);
                        break;
                    }
                }
                found_idx.map(|i| bin.swap_remove(i))
            };

            if let Some((ptr, block_size)) = chosen {
                if bin.is_empty() {
                    self.non_empty_mask &= !(1u32 << b);
                }
                self.total_free_bytes -= block_size;
                let is_sweep_tail = self.sweep_tail_start != 0
                    && ptr == self.sweep_tail_start
                    && ptr + block_size as u64 == self.sweep_tail_end;
                let rem = block_size - size_bytes;
                if rem >= 8 {
                    let rem_ptr = ptr + size_bytes as u64;
                    if let Some((slot_idx, old_start, old_len, card_start, card_len)) = write_watch
                    {
                        unsafe {
                            crate::signal::unprotect_gc_write_watch_range(
                                slot_idx,
                                old_start,
                                old_len,
                                card_start,
                                card_len,
                                rem_ptr as usize,
                                8,
                            );
                        }
                    }
                    self.push(rem_ptr, rem);
                    record_card_first_obj_min(card_first_obj, old_space_start, rem_ptr);
                    if is_sweep_tail {
                        self.sweep_tail_start = rem_ptr;
                    }
                } else if is_sweep_tail {
                    self.clear_sweep_tail();
                }
                return Some(ptr);
            }
        }
        None
    }
}

impl Drop for StoreExnBox {
    fn drop(&mut self) {
        if !self.ptr.is_null() {
            unsafe {
                std::alloc::dealloc(self.ptr, self.layout);
            }
        }
    }
}

impl Drop for GcHeap {
    fn drop(&mut self) {
        self.abort_incremental_mark();
        if self.arena_base != 0 {
            self.interrupt.remove_region(self.old_space_start(false));
            self.interrupt.remove_region(self.old_space_start(true));
            self.interrupt.remove_region(self.nursery_start());
            #[cfg(unix)]
            unsafe {
                let _ = libc::munmap(self.arena_base as *mut libc::c_void, ARENA_TOTAL_BYTES);
            }
            #[cfg(windows)]
            unsafe {
                let _ = crate::os_windows::release_region(
                    self.raw_reservation as *mut std::ffi::c_void,
                );
            }
        }
    }
}

impl GcHeap {
    /// Constructs a lazy [`GcHeap`] without reserving or committing OS virtual memory.
    /// The 16 GiB arena is materialized on demand via [`Self::initialize_arena`] on the first
    /// GC module instantiation, GC allocation, or snapshot restore with GC heap bytes.
    pub(crate) fn new_lazy(
        init_bytes: usize,
        heap_cap: usize,
        incremental_gc_marking: bool,
        interrupt: InterruptHandle,
    ) -> Self {
        let max_allowed = SEMI_SPACE_RESERVE_BYTES - 4096;
        let heap_cap = heap_cap.clamp(64 * 1024, max_allowed);
        let init_cap = ((init_bytes.min(heap_cap) + 4095) & !4095).max(64 * 1024);
        // When incremental Old-gen marking is enabled, reserve <= 25% of `init_cap` for the
        // Young Nursery so Minor GCs keep firing cleanly while Old-gen occupancy is in (50%, 75%]
        // and amortize incremental marking slices before Old Space ever fills `old_cap`.
        let nursery_divisor = if incremental_gc_marking { 4 } else { 2 };
        let nursery_init_cap = (((init_cap / nursery_divisor)
            .clamp(32 * 1024, 1024 * 1024)
            .min(heap_cap)
            + 4095)
            & !4095)
            .max(32 * 1024);

        Self {
            arena_base: 0,
            #[cfg(windows)]
            raw_reservation: 0,
            old_active_is_b: false,
            init_cap,
            old_cap: init_cap,
            old_alloc_ptr: 0,
            old_live_bytes: 0,
            heap_cap,
            old_a_commit: 0,
            old_b_commit: 0,
            old_a_cow_bytes: 0,
            old_a_dirty: 0,
            old_b_dirty: 0,
            old_free_lists: OldFreeLists::new(),
            old_mark_bits: Vec::new(),
            gc_scan_worklist: Vec::new(),
            old_a_card_commit: 0,
            old_b_card_commit: 0,
            old_card_first_obj: Vec::new(),
            nursery_init_cap,
            nursery_cap: nursery_init_cap,
            nursery_commit: 0,
            nursery_dirty: 0,
            minor_gc_count: 0,
            major_gc_count: 0,
            nursery_survival_ema: 500,
            minor_headroom_bumps: 0,
            interrupt,
            host_roots: Vec::new(),
            host_roots_free: Vec::new(),
            scope_starts: Vec::new(),
            scoped_roots: Vec::new(),
            weak_refs: Vec::new(),
            weak_refs_free: Vec::new(),
            snapshot_weak_generations: Default::default(),
            weak_retire_count: 0,
            ephemerons: Vec::new(),
            ephemerons_free: Vec::new(),
            snapshot_ephemeron_generations: Default::default(),
            old_weak_tables: Vec::new(),
            old_weak_table_set: HashSet::new(),
            young_weak_tables: HashSet::new(),
            extern_arena: Vec::new(),
            extern_free: Vec::new(),
            exn_objects: Vec::new(),
            exn_by_ptr: HashMap::new(),
            host_roots_may_have_young: false,
            weak_refs_may_have_young: false,
            ephemerons_may_have_young: false,
            exn_objects_may_have_young: false,
            inc_phase: IncrementalPhase::Idle,
            mark_phase_active: false,
            inc_mark_old_is_b: false,
            inc_sweep_cursor: 0,
            inc_sweep_end: 0,
            inc_sweep_card_cleared_upto: 0,
            inc_sweep_reset_upto: 0,
            inc_sweep_slices_completed: 0,
            inc_mark_stack: Vec::new(),
            satb_buffer: Vec::new(),
            inc_dirty_cards: Vec::new(),
            inc_live_weak_tables: Vec::new(),
            inc_live_weak_table_set: HashSet::new(),
            inc_extern_live: Vec::new(),
            inc_write_watch_slot: None,
            inc_write_watch_len: 0,
            inc_dirty_all_cards: false,
            inc_prot_change_count: 0,
            inc_initial_old_alloc: 0,
            inc_initial_extern_len: 0,
            inc_newly_allocated_old: HashSet::new(),
            inc_backup_page_sz: 4096,
            inc_page_saved_bitmap: Vec::new(),
            inc_backup_buf: Vec::new(),
            inc_saved_page_addrs: Vec::new(),
            inc_backup_nursery_valid_from: 0,
            inc_slices_completed: 0,
            inc_objects_marked: 0,
            #[cfg(test)]
            fail_next_old_commit: false,
        }
    }

    /// Reserves and commits the 8 GiB-aligned 8 GiB generational GC virtual arena on first use.
    pub(crate) fn initialize_arena(&mut self) -> Result<()> {
        if self.arena_base != 0 {
            return Ok(());
        }
        let init_cap = self.old_cap.min(self.heap_cap).max(64 * 1024);
        let nursery_cap = self.nursery_cap.min(self.heap_cap).max(32 * 1024);
        let reserve_len = ARENA_TOTAL_BYTES + CAGE_ALIGN_BYTES;

        #[cfg(unix)]
        let arena_base = {
            let p = unsafe {
                libc::mmap(
                    std::ptr::null_mut(),
                    reserve_len,
                    libc::PROT_NONE,
                    libc::MAP_PRIVATE | libc::MAP_ANONYMOUS | libc::MAP_NORESERVE,
                    -1,
                    0,
                )
            };
            if p == libc::MAP_FAILED {
                return Err(Error::msg(
                    "failed to reserve 8 GiB-aligned GC virtual cage",
                ));
            }
            let raw_base = p as usize;
            let aligned_base = (raw_base + CAGE_ALIGN_BYTES - 1) & !(CAGE_ALIGN_BYTES - 1);
            let lead = aligned_base - raw_base;
            if lead > 0 {
                unsafe {
                    let _ = libc::munmap(raw_base as *mut libc::c_void, lead);
                }
            }
            let tail_start = aligned_base + ARENA_TOTAL_BYTES;
            let tail = (raw_base + reserve_len) - tail_start;
            if tail > 0 {
                unsafe {
                    let _ = libc::munmap(tail_start as *mut libc::c_void, tail);
                }
            }
            assert_eq!(aligned_base & (CAGE_ALIGN_BYTES - 1), 0);
            assert!(aligned_base >= CAGE_ALIGN_BYTES);
            aligned_base
        };
        #[cfg(windows)]
        let (arena_base, raw_reservation) = {
            let p = unsafe { crate::os_windows::reserve_region(reserve_len) };
            if p.is_null() {
                return Err(Error::msg(
                    "failed to reserve 8 GiB-aligned GC virtual cage",
                ));
            }
            let raw_base = p as usize;
            let aligned_base = (raw_base + CAGE_ALIGN_BYTES - 1) & !(CAGE_ALIGN_BYTES - 1);
            assert_eq!(aligned_base & (CAGE_ALIGN_BYTES - 1), 0);
            assert!(aligned_base >= CAGE_ALIGN_BYTES);
            (aligned_base, raw_base)
        };
        #[cfg(target_os = "linux")]
        unsafe {
            // Keep Young Nursery and Card Table on 4 KiB base pages so sparse young
            // allocations and 512-byte card marks do not fault 2 MiB THPs per idle Store.
            // OLD_A and OLD_B retain default THP for fast snapshot memcpy and dTLB hits.
            let _ = libc::madvise(
                (arena_base + NURSERY_OFFSET) as *mut libc::c_void,
                NURSERY_RESERVE_BYTES + OLD_SPACE_CARDS_BYTES * 2,
                libc::MADV_NOHUGEPAGE,
            );
        }

        // Commit `OLD_A`, its 512-byte card table, and the Young Nursery.
        let old_a_commit = page_extent(SPACE_START_PAD + init_cap);
        let old_a_card_commit = page_extent(old_a_commit >> CARD_SHIFT);
        let nursery_commit = page_extent(SPACE_START_PAD + nursery_cap);
        let nursery_start = arena_base + NURSERY_OFFSET;
        let card_a_start = arena_base + CARD_TABLE_OFFSET;

        #[cfg(unix)]
        let commit_ok = unsafe {
            let rc1 = libc::mprotect(
                arena_base as *mut libc::c_void,
                old_a_commit,
                libc::PROT_READ | libc::PROT_WRITE,
            );
            let rc2 = libc::mprotect(
                card_a_start as *mut libc::c_void,
                old_a_card_commit,
                libc::PROT_READ | libc::PROT_WRITE,
            );
            let rc3 = libc::mprotect(
                nursery_start as *mut libc::c_void,
                nursery_commit,
                libc::PROT_READ | libc::PROT_WRITE,
            );
            rc1 == 0 && rc2 == 0 && rc3 == 0
        };
        #[cfg(windows)]
        let commit_ok = unsafe {
            crate::os_windows::commit_rw_pages(arena_base as *mut std::ffi::c_void, old_a_commit)
                && crate::os_windows::commit_rw_pages(
                    card_a_start as *mut std::ffi::c_void,
                    old_a_card_commit,
                )
                && crate::os_windows::commit_rw_pages(
                    nursery_start as *mut std::ffi::c_void,
                    nursery_commit,
                )
        };
        if !commit_ok {
            #[cfg(unix)]
            unsafe {
                let _ = libc::munmap(arena_base as *mut libc::c_void, ARENA_TOTAL_BYTES);
            }
            #[cfg(windows)]
            unsafe {
                let _ = crate::os_windows::release_region(raw_reservation as *mut std::ffi::c_void);
            }
            return Err(Error::msg(
                "failed to commit initial generational GC spaces",
            ));
        }
        self.interrupt.set_region(arena_base, old_a_commit);
        self.interrupt.set_region(nursery_start, nursery_commit);

        self.arena_base = arena_base;
        #[cfg(windows)]
        {
            self.raw_reservation = raw_reservation;
        }
        self.old_cap = init_cap;
        self.old_alloc_ptr = (arena_base + OLD_A_OFFSET + SPACE_START_PAD) as u64;
        self.old_a_commit = old_a_commit;
        self.old_a_card_commit = old_a_card_commit;
        self.nursery_cap = nursery_cap;
        self.nursery_commit = nursery_commit;
        Ok(())
    }

    #[inline]
    pub(crate) fn old_space_start(&self, is_b: bool) -> usize {
        self.arena_base + if is_b { OLD_B_OFFSET } else { OLD_A_OFFSET }
    }

    #[inline]
    pub(crate) fn old_base(&self, is_b: bool) -> u64 {
        (self.old_space_start(is_b) + SPACE_START_PAD) as u64
    }

    #[inline]
    pub(crate) fn active_old_base(&self) -> u64 {
        self.old_base(self.old_active_is_b)
    }

    #[inline]
    pub(crate) fn nursery_start(&self) -> usize {
        self.arena_base + NURSERY_OFFSET
    }

    #[inline]
    pub(crate) fn nursery_base(&self) -> u64 {
        (self.nursery_start() + SPACE_START_PAD) as u64
    }

    #[inline]
    pub(crate) fn card_table_base(&self) -> u64 {
        (self.arena_base + CARD_TABLE_OFFSET) as u64
    }

    #[inline]
    pub(crate) fn card_table_start(&self, is_b: bool) -> usize {
        self.arena_base + CARD_TABLE_OFFSET + if is_b { OLD_SPACE_CARDS_BYTES } else { 0 }
    }

    /// Zeroes the potentially dirty prefix of `OLD_A`'s card table before restoring a snapshot.
    /// When `OLD_A` is active, only cards covering `[old_space_start .. old_alloc_ptr)` can be
    /// non-zero; when `OLD_B` is active, `OLD_A` may retain warm pre-Major-GC cards, so the full
    /// committed `OLD_A` card prefix is cleared.
    pub(crate) fn clear_old_a_dirty_cards(&mut self) {
        if self.old_a_card_commit == 0 {
            return;
        }
        let len = if self.old_active_is_b {
            self.old_a_card_commit
        } else if self.old_alloc_ptr == self.old_base(false) {
            return;
        } else {
            let used = (self.old_alloc_ptr as usize).saturating_sub(self.old_space_start(false));
            let dirty_cards = (used + CARD_BYTES - 1) >> CARD_SHIFT;
            dirty_cards.min(self.old_a_card_commit)
        };
        if len > 0 {
            unsafe {
                std::ptr::write_bytes(self.card_table_start(false) as *mut u8, 0, len);
            }
        }
    }

    pub(crate) fn nursery_limit(&self) -> u64 {
        self.nursery_limit_with_reserve(0)
    }

    pub(crate) fn nursery_limit_with_reserve(&self, reserve: usize) -> u64 {
        let remaining = self
            .heap_cap
            .saturating_sub(self.old_live_bytes)
            .saturating_sub(reserve);
        self.nursery_base() + self.nursery_cap.min(remaining) as u64
    }

    pub(crate) fn invalidate_host_roots(&mut self) {
        self.host_roots_free.clear();
        for (index, slot) in self.host_roots.iter_mut().enumerate() {
            slot.generation = slot.generation.wrapping_add(1).max(1);
            slot.value = 0;
            slot.alive = false;
            slot.is_extern = false;
            slot.is_exn = false;
            self.host_roots_free.push(index as u32);
        }
        self.host_roots_may_have_young = false;
    }

    #[inline]
    pub(crate) fn heap_capacity(&self) -> usize {
        self.old_cap.max(self.nursery_cap)
    }

    #[inline]
    pub(crate) fn old_dirty_mut(&mut self, is_b: bool) -> &mut usize {
        if is_b {
            &mut self.old_b_dirty
        } else {
            &mut self.old_a_dirty
        }
    }

    #[inline]
    pub(super) fn old_commit_mut(&mut self, is_b: bool) -> &mut usize {
        if is_b {
            &mut self.old_b_commit
        } else {
            &mut self.old_a_commit
        }
    }

    #[inline]
    pub(super) fn old_card_commit_mut(&mut self, is_b: bool) -> &mut usize {
        if is_b {
            &mut self.old_b_card_commit
        } else {
            &mut self.old_a_card_commit
        }
    }

    /// Commits RW pages in Old Space `is_b` and its matching card table to cover `cap` bytes.
    pub(crate) fn ensure_old_committed(&mut self, is_b: bool, cap: usize) -> bool {
        #[cfg(test)]
        if self.fail_next_old_commit {
            self.fail_next_old_commit = false;
            return false;
        }
        let space_start = self.old_space_start(is_b);
        let commit_needed = page_extent(SPACE_START_PAD + cap);
        let prev_commit = *self.old_commit_mut(is_b);
        if commit_needed > prev_commit {
            let delta_ptr = (space_start + prev_commit) as *mut std::ffi::c_void;
            let delta_len = commit_needed - prev_commit;
            #[cfg(unix)]
            let ok =
                unsafe { libc::mprotect(delta_ptr, delta_len, libc::PROT_READ | libc::PROT_WRITE) }
                    == 0;
            #[cfg(windows)]
            let ok = unsafe { crate::os_windows::commit_rw_pages(delta_ptr, delta_len) };
            if !ok {
                return false;
            }
            *self.old_commit_mut(is_b) = commit_needed;
            self.interrupt.set_region(space_start, commit_needed);
        }
        let card_needed = page_extent(commit_needed >> CARD_SHIFT);
        let prev_card = *self.old_card_commit_mut(is_b);
        if card_needed > prev_card {
            let card_start = self.card_table_start(is_b);
            let delta_ptr = (card_start + prev_card) as *mut std::ffi::c_void;
            let delta_len = card_needed - prev_card;
            #[cfg(unix)]
            let ok =
                unsafe { libc::mprotect(delta_ptr, delta_len, libc::PROT_READ | libc::PROT_WRITE) }
                    == 0;
            #[cfg(windows)]
            let ok = unsafe { crate::os_windows::commit_rw_pages(delta_ptr, delta_len) };
            if !ok {
                return false;
            }
            *self.old_card_commit_mut(is_b) = card_needed;
        }
        true
    }

    /// Maps a `MAP_PRIVATE` copy-on-write snapshot prefix from `fd` into `[OLD_A .. +cow_vma_bytes)`.
    ///
    /// Caller must ensure `cow_vma_bytes` is page-aligned, nonzero, and `<= self.old_a_commit`.
    #[cfg(target_os = "linux")]
    pub(crate) unsafe fn map_old_a_cow_prefix(&mut self, fd: i32, cow_vma_bytes: usize) -> bool {
        debug_assert!(cow_vma_bytes > 0 && cow_vma_bytes <= self.old_a_commit);
        let space_start = self.old_space_start(false);
        let mapped = unsafe {
            libc::mmap(
                space_start as *mut libc::c_void,
                cow_vma_bytes,
                libc::PROT_READ | libc::PROT_WRITE,
                libc::MAP_PRIVATE | libc::MAP_FIXED,
                fd,
                0,
            )
        };
        if mapped == libc::MAP_FAILED {
            return false;
        }
        let prev_cow = self.old_a_cow_bytes;
        if prev_cow > cow_vma_bytes {
            let tail_ptr = (space_start + cow_vma_bytes) as *mut libc::c_void;
            let tail_len = prev_cow - cow_vma_bytes;
            let replaced = unsafe {
                libc::mmap(
                    tail_ptr,
                    tail_len,
                    libc::PROT_READ | libc::PROT_WRITE,
                    libc::MAP_PRIVATE | libc::MAP_ANONYMOUS | libc::MAP_NORESERVE | libc::MAP_FIXED,
                    -1,
                    0,
                )
            };
            if replaced == libc::MAP_FAILED {
                unsafe {
                    std::ptr::write_bytes(tail_ptr.cast::<u8>(), 0, tail_len);
                }
                self.old_a_cow_bytes = prev_cow;
                return true;
            }
        }
        self.old_a_cow_bytes = cow_vma_bytes;
        true
    }

    /// Replaces any active `OLD_A` CoW `memfd` prefix with clean zero-on-demand anonymous RW pages.
    pub(crate) unsafe fn detach_old_a_cow_prefix(&mut self) {
        if self.old_a_cow_bytes == 0 {
            return;
        }
        let len = self.old_a_cow_bytes;
        let space_start = self.old_space_start(false);
        #[cfg(target_os = "linux")]
        {
            let replaced = unsafe {
                libc::mmap(
                    space_start as *mut libc::c_void,
                    len,
                    libc::PROT_READ | libc::PROT_WRITE,
                    libc::MAP_PRIVATE | libc::MAP_ANONYMOUS | libc::MAP_NORESERVE | libc::MAP_FIXED,
                    -1,
                    0,
                )
            };
            if replaced != libc::MAP_FAILED {
                self.old_a_cow_bytes = 0;
            }
        }
        #[cfg(not(target_os = "linux"))]
        {
            let _ = (space_start, len);
            self.old_a_cow_bytes = 0;
        }
    }

    /// Releases physical pages for `[addr .. addr + len)` inside Old Space `is_b`, replacing any
    /// CoW `memfd` overlap with clean anonymous RW pages so `MADV_DONTNEED` cannot revert them to
    /// snapshot contents.
    pub(crate) unsafe fn discard_old_pages(&mut self, is_b: bool, addr: usize, len: usize) {
        let space_start = self.old_space_start(is_b);
        unsafe {
            Self::discard_old_pages_raw(space_start, &mut self.old_a_cow_bytes, is_b, addr, len);
        }
    }

    pub(crate) unsafe fn discard_old_pages_raw(
        old_space_start: usize,
        old_a_cow_bytes: &mut usize,
        is_b: bool,
        addr: usize,
        len: usize,
    ) {
        if len == 0 {
            return;
        }
        #[cfg(target_os = "linux")]
        if !is_b && *old_a_cow_bytes > 0 {
            let cow_end = old_space_start + *old_a_cow_bytes;
            if addr < cow_end {
                let overlap_end = (addr + len).min(cow_end);
                let overlap_len = overlap_end - addr;
                let replaced = unsafe {
                    libc::mmap(
                        addr as *mut libc::c_void,
                        overlap_len,
                        libc::PROT_READ | libc::PROT_WRITE,
                        libc::MAP_PRIVATE
                            | libc::MAP_ANONYMOUS
                            | libc::MAP_NORESERVE
                            | libc::MAP_FIXED,
                        -1,
                        0,
                    )
                };
                if replaced != libc::MAP_FAILED && overlap_end == cow_end {
                    *old_a_cow_bytes = addr - old_space_start;
                }
                if addr + len > cow_end {
                    unsafe {
                        crate::memory::reset_private_pages(
                            cow_end as *mut std::ffi::c_void,
                            addr + len - cow_end,
                        );
                    }
                }
                return;
            }
        }
        let _ = (old_space_start, old_a_cow_bytes, is_b);
        unsafe {
            crate::memory::reset_private_pages(addr as *mut std::ffi::c_void, len);
        }
    }

    /// Reclaims pages above `keep_commit` (or all pages if `keep_commit == 0`) from Old Space `is_b`
    /// and its card table by discarding and protecting/decommitting their pages.
    pub(crate) fn shrink_old_space(&mut self, is_b: bool, keep_commit: usize) {
        let space_start = self.old_space_start(is_b);
        let cur_commit = *self.old_commit_mut(is_b);
        if cur_commit > keep_commit {
            if keep_commit == 0 {
                self.interrupt.remove_region(space_start);
            } else {
                self.interrupt.set_region(space_start, keep_commit);
            }
            #[cfg(not(target_os = "linux"))]
            let anon_tail_start = keep_commit;
            #[cfg(target_os = "linux")]
            let anon_tail_start = if !is_b && self.old_a_cow_bytes > keep_commit {
                let cow_drop_end = self.old_a_cow_bytes.min(cur_commit);
                let cow_drop_len = cow_drop_end - keep_commit;
                let cow_ptr = (space_start + keep_commit) as *mut libc::c_void;
                let replaced = unsafe {
                    libc::mmap(
                        cow_ptr,
                        cow_drop_len,
                        libc::PROT_NONE,
                        libc::MAP_PRIVATE
                            | libc::MAP_ANONYMOUS
                            | libc::MAP_NORESERVE
                            | libc::MAP_FIXED,
                        -1,
                        0,
                    )
                };
                if replaced != libc::MAP_FAILED {
                    self.old_a_cow_bytes = keep_commit;
                    cow_drop_end
                } else {
                    keep_commit
                }
            } else {
                keep_commit
            };
            if cur_commit > anon_tail_start {
                let tail_ptr = (space_start + anon_tail_start) as *mut std::ffi::c_void;
                let tail_len = cur_commit - anon_tail_start;
                #[cfg(unix)]
                unsafe {
                    crate::memory::reset_private_pages(tail_ptr, tail_len);
                    let _ = libc::mprotect(tail_ptr, tail_len, libc::PROT_NONE);
                }
                #[cfg(windows)]
                unsafe {
                    let _ = crate::os_windows::decommit_pages(tail_ptr, tail_len);
                }
            }
            *self.old_commit_mut(is_b) = keep_commit;
            let dirty = self.old_dirty_mut(is_b);
            *dirty = (*dirty).min(keep_commit);
        }
        let keep_card = if keep_commit == 0 {
            0
        } else {
            page_extent(keep_commit >> CARD_SHIFT)
        };
        let cur_card = *self.old_card_commit_mut(is_b);
        let card_start = self.card_table_start(is_b);
        if cur_card > keep_card {
            let tail_ptr = (card_start + keep_card) as *mut std::ffi::c_void;
            let tail_len = cur_card - keep_card;
            #[cfg(unix)]
            unsafe {
                crate::memory::reset_private_pages(tail_ptr, tail_len);
                let _ = libc::mprotect(tail_ptr, tail_len, libc::PROT_NONE);
            }
            #[cfg(windows)]
            unsafe {
                let _ = crate::os_windows::decommit_pages(tail_ptr, tail_len);
            }
            *self.old_card_commit_mut(is_b) = keep_card;
        }
        if keep_card > 0 {
            unsafe {
                std::ptr::write_bytes(card_start as *mut u8, 0, keep_card);
            }
        }
    }

    /// Commits RW pages in the Young Nursery to cover `cap` bytes.
    pub(crate) fn ensure_nursery_committed(&mut self, cap: usize) -> bool {
        let start = self.nursery_start();
        let needed = page_extent(SPACE_START_PAD + cap);
        if needed > self.nursery_commit {
            let delta_ptr = (start + self.nursery_commit) as *mut std::ffi::c_void;
            let delta_len = needed - self.nursery_commit;
            #[cfg(unix)]
            let ok =
                unsafe { libc::mprotect(delta_ptr, delta_len, libc::PROT_READ | libc::PROT_WRITE) }
                    == 0;
            #[cfg(windows)]
            let ok = unsafe { crate::os_windows::commit_rw_pages(delta_ptr, delta_len) };
            if !ok {
                return false;
            }
            self.nursery_commit = needed;
            self.interrupt.set_region(start, needed);
        }
        true
    }

    /// Shrinks the Young Nursery committed tail down to `cap` bytes (when Nursery is empty).
    pub(crate) fn shrink_nursery(&mut self, cap: usize) {
        let start = self.nursery_start();
        let keep_commit = page_extent(SPACE_START_PAD + cap);
        if self.nursery_commit > keep_commit {
            self.interrupt.set_region(start, keep_commit);
            let tail_ptr = (start + keep_commit) as *mut std::ffi::c_void;
            let tail_len = self.nursery_commit - keep_commit;
            #[cfg(unix)]
            unsafe {
                crate::memory::reset_private_pages(tail_ptr, tail_len);
                let _ = libc::mprotect(tail_ptr, tail_len, libc::PROT_NONE);
            }
            #[cfg(windows)]
            unsafe {
                let _ = crate::os_windows::decommit_pages(tail_ptr, tail_len);
            }
            self.nursery_commit = keep_commit;
            self.nursery_dirty = self.nursery_dirty.min(keep_commit);
        }
    }

    /// Releases physical pages of the inactive Old Space (and its card table), the unused
    /// committed tail of the active Old Space above `old_alloc_ptr`, and dirty physical pages
    /// of the Young Nursery (when empty) back to the OS.
    pub(crate) fn reclaim_inactive_space(&mut self, nursery_is_empty: bool) {
        let inactive_is_b = !self.old_active_is_b;
        self.shrink_old_space(inactive_is_b, 0);
        let active_is_b = self.old_active_is_b;
        let active_start = self.old_space_start(active_is_b);
        let active_commit = *self.old_commit_mut(active_is_b);
        let used_aligned = page_extent((self.old_alloc_ptr as usize).saturating_sub(active_start));
        if active_commit > used_aligned {
            unsafe {
                self.discard_old_pages(
                    active_is_b,
                    active_start + used_aligned,
                    active_commit - used_aligned,
                );
            }
            let dirty = self.old_dirty_mut(active_is_b);
            *dirty = (*dirty).min(used_aligned);
        }
        if nursery_is_empty {
            self.shrink_nursery(self.nursery_init_cap);
            self.nursery_cap = self.nursery_init_cap;
            if self.nursery_dirty > 0 {
                let len = self.nursery_dirty.min(self.nursery_commit);
                unsafe {
                    crate::memory::reset_private_pages(
                        self.nursery_start() as *mut std::ffi::c_void,
                        len,
                    );
                }
                self.nursery_dirty = 0;
            }
        }
    }

    /// Host-side generational write barrier: marks the 512-byte card of an Old Space object header
    /// when a Young Nursery reference is written into one of its traced fields.
    #[inline]
    pub(crate) fn write_barrier(&self, obj_ptr: u64, val_word: u64) {
        let nursery_base = self.nursery_base();
        if obj_ptr != 0 && obj_ptr < nursery_base && val_word >= nursery_base {
            let card_idx = ((obj_ptr - self.arena_base as u64) >> CARD_SHIFT) as usize;
            unsafe {
                *(self.card_table_base() as *mut u8).add(card_idx) = 1;
            }
        }
    }

    /// Returns `(slot_idx, old_start, old_len, card_start, card_len)` when hardware Old-gen
    /// write-watch is armed for an active incremental marking cycle.
    #[inline]
    pub(crate) fn active_write_watch_view(&self) -> Option<(usize, usize, usize, usize, usize)> {
        if let Some(slot_idx) = self.inc_write_watch_slot
            && self.inc_write_watch_len > 0
        {
            let old_is_b = self.inc_mark_old_is_b;
            let old_start = self.old_space_start(old_is_b);
            let card_start = self.card_table_start(old_is_b);
            let card_len = if old_is_b {
                self.old_b_card_commit
            } else {
                self.old_a_card_commit
            };
            Some((
                slot_idx,
                old_start,
                self.inc_write_watch_len,
                card_start,
                card_len,
            ))
        } else {
            None
        }
    }

    /// Returns `true` when an incremental Major GC cycle is active (`Marking` or `Sweeping`).
    #[inline]
    pub(crate) fn is_incremental_active(&self) -> bool {
        self.inc_phase != IncrementalPhase::Idle
    }

    /// Disarms any active incremental GC write-watch (restoring Old Space pages to RW) and clears
    /// all in-progress incremental marking/sweeping state cleanly.
    pub(crate) fn abort_incremental_mark(&mut self) {
        if let Some(slot_idx) = self.inc_write_watch_slot.take() {
            let old_start = self.old_space_start(self.inc_mark_old_is_b);
            let old_len = self.inc_write_watch_len;
            unsafe {
                let _ = self
                    .interrupt
                    .disarm_gc_write_watch(slot_idx, old_start, old_len);
            }
        }
        self.inc_write_watch_len = 0;
        self.inc_phase = IncrementalPhase::Idle;
        self.mark_phase_active = false;
        self.inc_sweep_cursor = 0;
        self.inc_sweep_end = 0;
        self.inc_sweep_card_cleared_upto = 0;
        self.inc_sweep_reset_upto = 0;
        self.old_free_lists.clear_sweep_tail();
        self.inc_mark_stack.clear();
        self.satb_buffer.clear();
        self.inc_dirty_cards.clear();
        self.inc_live_weak_tables.clear();
        self.inc_live_weak_table_set.clear();
        self.inc_extern_live.clear();
        self.inc_dirty_all_cards = false;
        self.inc_initial_old_alloc = 0;
        self.inc_initial_extern_len = 0;
        self.inc_newly_allocated_old.clear();
        self.inc_page_saved_bitmap.clear();
        self.inc_backup_buf = Vec::new();
        self.inc_saved_page_addrs.clear();
        self.inc_backup_nursery_valid_from = 0;
    }

    /// Ensures `old_mark_bits` has enough 64-bit words to cover every 8-byte granule in
    /// `[old_base .. end_addr)`.
    #[inline]
    pub(crate) fn ensure_mark_bitmap_covers(&mut self, old_base: u64, end_addr: u64) {
        if end_addr <= old_base {
            return;
        }
        let span = (end_addr - old_base) as usize;
        let granules = (span + 7) >> 3;
        let words = (granules + 63) >> 6;
        if self.old_mark_bits.len() < words {
            self.old_mark_bits.resize(words, 0);
        }
    }

    /// Immediately marks an Old-gen object allocated or promoted during an active incremental mark
    /// cycle (marking its bitmap bit and pushing it onto the gray stack for its outgoing edges).
    #[inline]
    pub(crate) fn mark_old_for_incremental(&mut self, ptr: u64, size_bytes: usize) {
        if !self.mark_phase_active {
            return;
        }
        let old_base = self.old_base(self.inc_mark_old_is_b);
        if ptr < old_base || (ptr & 7) != 0 {
            return;
        }
        self.ensure_mark_bitmap_covers(old_base, ptr + size_bytes as u64);
        let bit = ((ptr - old_base) >> 3) as usize;
        let word = &mut self.old_mark_bits[bit >> 6];
        let mask = 1u64 << (bit & 63);
        if (*word & mask) == 0 {
            *word |= mask;
            self.inc_mark_stack.push(ptr);
        }
    }

    /// Unprotects Old-gen pages overlapping `[addr, addr + size_bytes)` during an active
    /// incremental mark cycle and records every overlapping 512-byte card in both `card_table`
    /// and `inc_dirty_cards` so STW Remark is guaranteed to rescan any modified Old-gen object.
    #[inline]
    pub(crate) fn prepare_old_write_for_incremental(&mut self, addr: u64, size_bytes: usize) {
        if !self.mark_phase_active || size_bytes == 0 {
            return;
        }
        let old_is_b = self.inc_mark_old_is_b;
        let old_start = self.old_space_start(old_is_b);
        let old_end_limit = old_start + *self.old_commit_mut(old_is_b);
        let addr_usize = addr as usize;
        if addr_usize < old_start || addr_usize >= old_end_limit {
            return;
        }
        let card_start = self.card_table_start(old_is_b);
        let card_len = *self.old_card_commit_mut(old_is_b);
        if let Some((slot_idx, w_start, w_len, w_card_start, w_card_len)) =
            self.active_write_watch_view()
        {
            unsafe {
                crate::signal::unprotect_gc_write_watch_range(
                    slot_idx,
                    w_start,
                    w_len,
                    w_card_start,
                    w_card_len,
                    addr_usize,
                    size_bytes,
                );
            }
        }
        let first_card = (addr_usize - old_start) >> CARD_SHIFT;
        let last_card = (addr_usize
            .saturating_add(size_bytes)
            .saturating_sub(1)
            .min(old_end_limit - 1)
            - old_start)
            >> CARD_SHIFT;
        for ci in first_card..=last_card.min(card_len.saturating_sub(1)) {
            unsafe {
                *(card_start as *mut u8).add(ci) = 1;
            }
            self.inc_dirty_cards.push(ci);
        }
    }

    /// SATB pre-write barrier: records an overwritten Old-gen pointer or host `ExternRef` handle
    /// into `satb_buffer` when an incremental tri-color marking cycle is active.
    #[inline]
    pub(crate) fn record_satb_old_val(&mut self, prev_val: u64) {
        if !self.mark_phase_active || prev_val == 0 || (prev_val & 1) != 0 {
            return;
        }
        let old_base = self.old_base(self.inc_mark_old_is_b);
        if (prev_val >= old_base && prev_val < self.old_alloc_ptr && (prev_val & 7) == 0)
            || decode_host_extern_slot(prev_val).is_some()
        {
            self.satb_buffer.push(prev_val);
        }
    }

    #[inline]
    pub(crate) fn is_in_gc_arena(&self, ptr: u64) -> bool {
        let base = self.arena_base as u64;
        ptr >= base && ptr < base.wrapping_add(GC_ADDR_RANGE_BYTES as u64) && (ptr & 7) == 0
    }

    /// Converts an active-heap 64-bit GC pointer / i31 / null into a compact 32-bit raw handle
    /// (identical to the 8 GiB shift-by-1 cage compressed pointer encoding).
    #[inline]
    pub(crate) fn abi_word_to_raw_u32(&self, word: u64) -> u32 {
        if word == 0 {
            0
        } else if (word & 1) != 0 {
            word as u32
        } else {
            let off = word.wrapping_sub(self.arena_base as u64);
            debug_assert!(
                off >= SPACE_START_PAD as u64
                    && off < (GC_ADDR_RANGE_BYTES as u64)
                    && (off & 7) == 0
            );
            let raw = (off >> 1) as u32;
            debug_assert!(raw != 0 && (raw & 3) == 0);
            raw
        }
    }

    /// Converts a compact 32-bit raw GC handle back to a 64-bit ABI word.
    #[inline]
    pub(crate) fn raw_u32_to_abi_word(&self, raw: u32) -> u64 {
        if raw == 0 {
            0
        } else if (raw & 1) != 0 {
            u64::from(raw)
        } else {
            debug_assert_eq!(raw & 3, 0);
            (self.arena_base as u64) | (u64::from(raw) << 1)
        }
    }

    #[inline]
    pub(crate) fn is_valid_active_heap_ptr(&self, ptr: u64, state: &StoreState) -> bool {
        if ptr == 0 || (ptr & 7) != 0 {
            return false;
        }
        let old_base = self.active_old_base();
        let nursery_base = self.nursery_base();
        if ptr >= old_base && ptr < self.old_alloc_ptr {
            let hdr = unsafe { *(ptr as *const u64) };
            return ((hdr as u32) & 6) != GC_HDR_KIND_FREE;
        }
        ptr >= nursery_base && ptr < state.gc_alloc_ptr
    }

    #[inline]
    pub(crate) fn word_is_young(&self, w: u64) -> bool {
        w != 0 && (w & 1) == 0 && w >= self.nursery_base()
    }

    #[inline]
    pub(crate) fn push_root_scope(&mut self) {
        self.scope_starts.push(self.scoped_roots.len());
    }

    #[inline]
    pub(crate) fn pop_root_scope(&mut self) {
        let Some(start) = self.scope_starts.pop() else {
            return;
        };
        let len = self.scoped_roots.len();
        if start < len {
            for index in start..len {
                let (slot, generation) = self.scoped_roots[index];
                self.free_host_root(slot, generation);
            }
            self.scoped_roots.truncate(start);
        }
        // Keep enough capacity for ordinary calls. Large nested calls can
        // grow the stack while active and release it after the outer scope.
        if self.scope_starts.is_empty() && self.scoped_roots.capacity() > 128 {
            self.scoped_roots = Vec::new();
        }
    }

    /// Allocates a host root slot; if a `RootScope` is active, attaches it to the innermost scope.
    #[inline]
    pub(crate) fn alloc_host_root(
        &mut self,
        value: u64,
        is_extern: bool,
        is_exn: bool,
        owned: bool,
    ) -> (u32, u32) {
        if !is_exn && self.word_is_young(value) {
            self.host_roots_may_have_young = true;
        }
        let (idx, generation) = if let Some(idx) = self.host_roots_free.pop() {
            let slot = &mut self.host_roots[idx as usize];
            slot.generation = slot.generation.wrapping_add(1).max(1);
            slot.value = value;
            slot.is_extern = is_extern;
            slot.is_exn = is_exn;
            slot.alive = true;
            (idx, slot.generation)
        } else {
            let idx = self.host_roots.len() as u32;
            self.host_roots.push(HostRootSlot {
                value,
                generation: 1,
                is_extern,
                is_exn,
                alive: true,
            });
            (idx, 1)
        };
        if !owned && !self.scope_starts.is_empty() {
            self.scoped_roots.push((idx, generation));
        }
        (idx, generation)
    }

    #[inline]
    pub(crate) fn free_host_root(&mut self, idx: u32, generation: u32) {
        if let Some(slot) = self.host_roots.get_mut(idx as usize)
            && slot.alive
            && slot.generation == generation
        {
            slot.alive = false;
            slot.value = 0;
            self.host_roots_free.push(idx);
        }
    }

    #[inline]
    pub(crate) fn read_host_root(&self, idx: u32, generation: u32) -> Result<u64> {
        let Some(slot) = self.host_roots.get(idx as usize) else {
            return Err(Error::msg("invalid rooted GC handle"));
        };
        if !slot.alive || slot.generation != generation {
            return Err(Error::msg("rooted GC handle has expired"));
        }
        Ok(slot.value)
    }

    pub(crate) fn alloc_extern_data(&mut self, data: Box<dyn Any + Send + Sync>) -> u64 {
        let idx = if let Some(idx) = self.extern_free.pop() {
            self.extern_arena[idx as usize].data = Some(data);
            idx
        } else {
            let idx = self.extern_arena.len() as u32;
            self.extern_arena.push(ExternArenaSlot { data: Some(data) });
            idx
        };
        encode_host_extern_raw(idx)
    }

    pub(crate) fn get_extern_data(&self, raw: u64) -> Option<&(dyn Any + Send + Sync)> {
        let slot = decode_host_extern_slot(raw)?;
        self.extern_arena
            .get(slot as usize)
            .and_then(|s| s.data.as_deref())
    }
}
