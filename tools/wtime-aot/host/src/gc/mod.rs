//! Cheney semi-space copying GC, multi-module return-address stack walker,
//! `WeakAnyRef`, `GcEphemeron` + registered WeakMap tables, `ExternRef` finalization sweep,
//! and rooted GC reference API (`RootScope`, `Rooted`, `OwnedRooted`, `AnyRef`, `EqRef`,
//! `StructRef`, `ArrayRef`, `ExternRef`, `ExnRef`).

use crate::abi::StoreState;
use crate::error::GcHeapOutOfMemory;
use crate::signal::InterruptHandle;
use crate::store::{AsContextMut, StoreInner};
use crate::types::{ArrayType, ExnType, StructType};
use std::any::Any;
use std::collections::{HashMap, HashSet};
use std::marker::PhantomData;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, AtomicUsize};

use wtime_aot::x64::module::GcStorageKind;

mod collect;
mod heap;
mod objects;
mod roots;
pub(crate) mod safepoints;
mod values;

pub(crate) use values::{heap_family, host_type_to_wasm, ref_type_matches};
mod weak;

use collect::{collect_major_mark_sweep, collect_minor_gc};
pub(crate) use collect::{
    compact_for_snapshot, incremental_mark_step, reclaim_unreachable_continuations,
};

/// Generational GC arena layout (8 GiB-aligned 8 GiB shift-by-1 pointer cage + 12 MiB card table):
/// - `OLD_A`:      `[arena_base + 0 GiB + 64,    arena_base + 3.0 GiB)` (3.0 GiB Old semi-space A)
/// - `OLD_B`:      `[arena_base + 3.0 GiB + 64,  arena_base + 6.0 GiB)` (3.0 GiB Old semi-space B)
/// - `NURSERY`:    `[arena_base + 6.0 GiB + 64,  arena_base + 8.0 GiB)` (2.0 GiB young bump-alloc space)
/// - `CARD_TABLE`: `[arena_base + 8.0 GiB,       arena_base + 8.0 GiB + 12 MiB)` (1 B / 512 B Old card)
///
/// Aligning `arena_base` to 8 GiB (`(arena_base & 0x1_ffff_ffff) == 0`) means every live
/// 8-byte-aligned GC heap pointer `p = arena_base + off` (`64 <= off < 8 GiB`, `off & 7 == 0`)
/// compresses via `raw = (p >> 1) as u32 == (off >> 1) as u32` (with `(raw & 3) == 0`, `raw != 0`)
/// and decompresses via `arena_base + (u64::from(raw) << 1)`.
/// `null` (`0`), `i31`/`ExternI31` (`bit 0 == 1`), and host `ExternRef` (`low 3 bits == 0b010`)
/// all occupy disjoint low-bit encodings in the same 32-bit compressed heap slot.
pub(crate) const CAGE_ALIGN_BYTES: usize = 1usize << 33; // 8 GiB alignment
pub const SEMI_SPACE_RESERVE_BYTES: usize = 3usize << 30; // 3.0 GiB per Old semi-space
const OLD_A_OFFSET: usize = 0;
const OLD_B_OFFSET: usize = SEMI_SPACE_RESERVE_BYTES; // 3.0 GiB
const NURSERY_OFFSET: usize = SEMI_SPACE_RESERVE_BYTES * 2; // 6.0 GiB
const NURSERY_RESERVE_BYTES: usize = 2usize << 30; // 2.0 GiB Young Nursery
const CARD_TABLE_OFFSET: usize = NURSERY_OFFSET + NURSERY_RESERVE_BYTES; // 8.0 GiB
const CARD_SHIFT: usize = 9; // 512 bytes per card
pub(crate) const CARD_BYTES: usize = 1usize << CARD_SHIFT;
const OLD_SPACE_CARDS_BYTES: usize = SEMI_SPACE_RESERVE_BYTES >> CARD_SHIFT; // 6 MiB per Old space
pub(crate) const GC_ADDR_RANGE_BYTES: usize = CARD_TABLE_OFFSET; // 8.0 GiB (OLD_A + OLD_B + NURSERY)
const ARENA_TOTAL_BYTES: usize = CARD_TABLE_OFFSET + OLD_SPACE_CARDS_BYTES * 2; // 8.0 GiB + 12 MiB
pub(crate) const SPACE_START_PAD: usize = 64;

/// Compresses any 64-bit `GcRef` or `ExternRef` ABI word into a 32-bit shift-by-1 cage heap slot.
#[inline]
pub(crate) fn encode_heap_ref(arena_base: u64, word: u64) -> u32 {
    debug_assert_eq!(arena_base & (CAGE_ALIGN_BYTES as u64 - 1), 0);
    if word == 0 || (word & 1) != 0 || crate::abi::decode_host_extern_slot(word).is_some() {
        return word as u32;
    }
    let off = word.wrapping_sub(arena_base);
    debug_assert!(
        off >= SPACE_START_PAD as u64 && off < (GC_ADDR_RANGE_BYTES as u64) && (off & 7) == 0,
        "heap pointer {word:#x} outside 8 GiB cage at {arena_base:#x}"
    );
    let raw = (off >> 1) as u32;
    debug_assert!(raw != 0 && (raw & 3) == 0);
    raw
}

/// Decompresses a 32-bit heap `GcRef` slot (`null`, `i31`, or heap pointer) into a 64-bit ABI word.
#[inline]
pub(crate) fn decode_heap_gc_ref(arena_base: u64, raw: u32) -> u64 {
    if raw == 0 {
        0
    } else if (raw & 1) != 0 {
        u64::from(raw)
    } else {
        debug_assert_eq!(arena_base & (CAGE_ALIGN_BYTES as u64 - 1), 0);
        debug_assert_eq!(raw & 3, 0);
        arena_base | (u64::from(raw) << 1)
    }
}

/// Decompresses a 32-bit heap `ExternRef` slot (`null`, `ExternI31`, host `ExternRef`, or GC heap
/// object) into a 64-bit ABI word.
#[inline]
pub(crate) fn decode_heap_extern_ref(arena_base: u64, raw: u32) -> u64 {
    if raw == 0 {
        0
    } else if (raw & 1) != 0 {
        wtime_aot::x64::module::GC_EXT_I31_TAG_HI | u64::from(raw)
    } else if (raw & 3) == 2 {
        crate::abi::HOST_EXTERN_TAG_HI | u64::from(raw)
    } else {
        debug_assert_eq!(arena_base & (CAGE_ALIGN_BYTES as u64 - 1), 0);
        debug_assert_eq!(raw & 3, 0);
        arena_base | (u64::from(raw) << 1)
    }
}

/// Decodes a compressed 32-bit `GcRef` or `ExternRef` heap slot for GC tracing:
/// returns `0` / `bit 0 == 1` for immediates (ignored by tracers), `HOST_EXTERN_TAG_HI | raw`
/// for host `ExternRef` handles, and `arena_base | (raw << 1)` for GC heap pointers.
#[inline]
pub(crate) fn decode_compressed_slot_word(arena_base: u64, raw: u32) -> u64 {
    if raw == 0 || (raw & 1) != 0 {
        u64::from(raw)
    } else if (raw & 3) == 2 {
        crate::abi::HOST_EXTERN_TAG_HI | u64::from(raw)
    } else {
        debug_assert_eq!(arena_base & (CAGE_ALIGN_BYTES as u64 - 1), 0);
        debug_assert_eq!(raw & 3, 0);
        arena_base | (u64::from(raw) << 1)
    }
}
/// Allocations at or above this threshold (32 KiB) bypass the Young Nursery and allocate
/// directly into Old Space (reusing free-list blocks or bumping Old Space without inflating Nursery).
pub(crate) const LARGE_OBJECT_THRESHOLD: usize = 32 * 1024;
/// Unused GC object header kind bits (`2:1 == 11`) tagging coalesced free holes in Old Space.
pub(crate) const GC_HDR_KIND_FREE: u32 = 6;
pub(crate) const FREE_LIST_BINS: usize = 32;

#[inline]
pub(crate) fn encode_free_block_hdr(size_bytes: u64) -> u64 {
    debug_assert!(size_bytes >= 8 && (size_bytes & 7) == 0);
    size_bytes | u64::from(GC_HDR_KIND_FREE)
}

#[inline]
pub(crate) fn decode_free_block_size(hdr: u64) -> u64 {
    debug_assert_eq!((hdr as u32) & 7, GC_HDR_KIND_FREE);
    hdr & !7
}

#[inline]
pub(crate) fn record_card_first_obj_min(
    card_first_obj: &mut Vec<u16>,
    old_space_start: usize,
    ptr: u64,
) {
    let off = (ptr as usize) - old_space_start;
    let card = off >> CARD_SHIFT;
    if card >= card_first_obj.len() {
        card_first_obj.resize(card + 1, u16::MAX);
    }
    let rel = (off & (CARD_BYTES - 1)) as u16;
    if rel < card_first_obj[card] {
        card_first_obj[card] = rel;
    }
}

/// Segregated size-class free-list over active Old Space (`8..=128` B exact 8B bins + log2 bins).
pub(crate) struct OldFreeLists {
    pub(crate) bins: [Vec<(u64, usize)>; FREE_LIST_BINS],
    pub(crate) non_empty_mask: u32,
    pub(crate) total_free_bytes: usize,
    /// Optional free block immediately preceding `inc_sweep_cursor` so the next incremental
    /// sweep slice can coalesce adjacent dead runs and trim contiguous dead suffixes in O(1).
    pub(crate) sweep_tail_start: u64,
    pub(crate) sweep_tail_end: u64,
}

pub(crate) fn page_extent(bytes: usize) -> usize {
    bytes.next_multiple_of(crate::memory::host_page_size())
}

/// A 31-bit signed integer stored unboxed in Wasm GC `i31ref` slots (`(val << 1) | 1`).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct I31(u32);

/// Raw ABI value slot matching `wasmtime::ValRaw` (used by `func_new_unchecked` fast paths).
#[repr(C)]
#[derive(Clone, Copy)]
pub union ValRaw {
    i32: i32,
    i64: i64,
    f32: u32,
    f64: u64,
    v128: u128,
    anyref: u32,
    externref: u32,
    funcref: usize,
    raw_u64: u64,
}

/// One slot in the Store's generational host root table (traced & updated by `store_gc_collect`).
pub(crate) struct HostRootSlot {
    pub(crate) value: u64,
    pub(crate) generation: u32,
    pub(crate) is_extern: bool,
    pub(crate) is_exn: bool,
    pub(crate) alive: bool,
}

/// Generational `WeakAnyRef` entry inside `GcHeap`.
pub(crate) struct WeakRefEntry {
    pub(crate) owner: u64,
    pub(crate) target: u64,
    pub(crate) generation: u32,
    pub(crate) live: bool,
}

/// Generational `GcEphemeron` entry inside `GcHeap`.
pub(crate) struct EphemeronEntry {
    pub(crate) owner: u64,
    pub(crate) key: u64,
    pub(crate) value: u64, // 0 = None, i31, or GC heap ptr
    pub(crate) generation: u32,
    pub(crate) live: bool,
    pub(crate) activated: bool,
}

/// Host-data arena slot backing `ExternRef::new(store, data)`.
pub(crate) struct ExternArenaSlot {
    pub(crate) data: Option<Box<dyn Any + Send + Sync>>,
}

/// Host-allocated Wasm exception object (`StoreExnObject`: `[u32 global_tag_id, u32 pad, payload...]`).
pub(crate) struct StoreExnBox {
    pub(crate) ptr: *mut u8,
    pub(crate) layout: std::alloc::Layout,
    pub(crate) global_tag_id: u32,
    /// `(byte_offset, is_extern)` for traced GC/Extern payload fields inside this exception.
    pub(crate) traced_fields: Vec<(i32, bool)>,
}

// SAFETY: Owned exclusively by `StoreInner` (accessed under `&mut Store`).
unsafe impl Send for StoreExnBox {}

/// Phase of the incremental tri-color SATB + lazy-sweep Major GC state machine.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum IncrementalPhase {
    /// No incremental Major GC cycle in progress.
    Idle,
    /// Tri-color SATB Old-gen marking slices are in progress.
    Marking,
    /// STW Remark has completed; bounded Old-gen sweep slices are reclaiming unmarked objects.
    Sweeping,
}

/// Per-`Store` generational GC heap (Young Nursery + dual-semi-space Old Space + 512 B card table)
/// plus root tables and Weak/Ephemeron/Extern arenas.
pub(crate) struct GcHeap {
    pub(crate) arena_base: usize,
    #[cfg(windows)]
    pub(crate) raw_reservation: usize,
    /// Which Old semi-space is currently active (`false` = `OLD_A` @ +0, `true` = `OLD_B` @ +3.0 GiB).
    pub(crate) old_active_is_b: bool,
    /// Initial committed bytes of Old Space (floor when shrinking back after bursts).
    pub(crate) init_cap: usize,
    /// Active Old Space capacity (4 KiB-aligned, bounded by `heap_cap`).
    pub(crate) old_cap: usize,
    /// Active Old Space bump pointer (`[active_old_base() .. active_old_base() + old_cap]`).
    pub(crate) old_alloc_ptr: u64,
    /// Exact live bytes inside active Old Space (`old_alloc_ptr - active_old_base() - free_bytes`).
    pub(crate) old_live_bytes: usize,
    /// Hard cap for live heap + request bytes (bounded by `StoreLimits` & `SEMI_SPACE_RESERVE_BYTES - 4096`).
    pub(crate) heap_cap: usize,
    /// Currently committed RW prefix bytes (4 KiB-aligned) of `OLD_A` and `OLD_B`.
    pub(crate) old_a_commit: usize,
    pub(crate) old_b_commit: usize,
    /// Page-aligned prefix of `OLD_A` currently backed by a `MAP_PRIVATE` CoW snapshot `memfd`.
    /// Any reclamation or shrink overlapping `[0 .. old_a_cow_bytes)` replaces those pages with
    /// anonymous memory instead of `MADV_DONTNEED` so stale snapshot bytes are never resurrected.
    pub(crate) old_a_cow_bytes: usize,
    /// High-water 4 KiB-aligned dirty byte offset relative to `old_space_start(is_b)` that may
    /// hold non-zero bytes from prior cycles; pages at/beyond this offset are OS-zeroed.
    pub(crate) old_a_dirty: usize,
    pub(crate) old_b_dirty: usize,
    /// Segregated size-class free-list of swept holes inside active Old Space.
    pub(crate) old_free_lists: OldFreeLists,
    /// Reusable bit-per-8B mark bitmap for in-place Old Space Mark-Sweep Major GC.
    pub(crate) old_mark_bits: Vec<u64>,
    /// Reusable traversal worklist for Minor GC free-list promotion and Major GC marking.
    pub(crate) gc_scan_worklist: Vec<u64>,
    /// Currently committed RW prefix bytes (4 KiB-aligned) of `OLD_A` and `OLD_B` card tables.
    pub(crate) old_a_card_commit: usize,
    pub(crate) old_b_card_commit: usize,
    /// For each 512-byte card in the active Old Space, the byte offset (`0..511`) of the first
    /// object header starting inside that card, or `u16::MAX` if no object header starts in it.
    pub(crate) old_card_first_obj: Vec<u16>,
    /// Steady-state Young Nursery capacity (4 KiB-aligned, `32 KiB..=1 MiB`).
    pub(crate) nursery_init_cap: usize,
    /// Current Young Nursery capacity (may grow temporarily for single allocations `> nursery_init_cap`).
    pub(crate) nursery_cap: usize,
    /// Currently committed RW prefix bytes (4 KiB-aligned) of the Young Nursery.
    pub(crate) nursery_commit: usize,
    /// High-water 4 KiB-aligned dirty byte offset (relative to `nursery_start()`) that may hold
    /// non-zero bytes from prior cycles; pages at/beyond this offset are guaranteed OS-zeroed.
    pub(crate) nursery_dirty: usize,
    /// Count of Minor (nursery-only) and Major (full old+nursery) collections.
    pub(crate) minor_gc_count: u64,
    pub(crate) major_gc_count: u64,
    /// Exponential moving average of Minor GC nursery survival ratio in permille (`0..=1000`).
    pub(crate) nursery_survival_ema: u32,
    /// Bounded count of speculative pre-committed Minor GC headroom extensions since last Major GC.
    pub(crate) minor_headroom_bumps: u8,
    /// Active interrupt handle to keep GC heap regions registered for `mprotect`.
    pub(crate) interrupt: InterruptHandle,
    /// Generational host root table (`Rooted` & `OwnedRooted`).
    pub(crate) host_roots: Vec<HostRootSlot>,
    pub(crate) host_roots_free: Vec<u32>,
    /// Each frame lists the first root it owns in the shared stack.
    scope_starts: Vec<usize>,
    scoped_roots: Vec<(u32, u32)>,
    /// Generational `WeakAnyRef` table.
    pub(crate) weak_refs: Vec<WeakRefEntry>,
    pub(crate) weak_refs_free: Vec<u32>,
    pub(crate) snapshot_weak_generations: crate::snapshot::SnapshotGenerations,
    /// Incremented whenever GC retires at least one `WeakAnyRef`.
    pub(crate) weak_retire_count: u64,
    /// Generational `GcEphemeron` table.
    pub(crate) ephemerons: Vec<EphemeronEntry>,
    pub(crate) ephemerons_free: Vec<u32>,
    pub(crate) snapshot_ephemeron_generations: crate::snapshot::SnapshotGenerations,
    /// Active-heap addresses of WeakMap reference arrays already residing in Old Space.
    /// Maintained as both a dense `Vec` (for Minor GC fixed-point iteration) and a `HashSet`
    /// (for O(1) dedup and Major GC lookup) so Minor GC never rebuilds Old WeakMap sets.
    pub(crate) old_weak_tables: Vec<u64>,
    pub(crate) old_weak_table_set: HashSet<u64>,
    /// Active-heap addresses of WeakMap reference arrays currently in Young Nursery.
    pub(crate) young_weak_tables: HashSet<u64>,
    /// Arena of host-owned `ExternRef` payloads (swept after ephemeron fixed-point on Major GC).
    pub(crate) extern_arena: Vec<ExternArenaSlot>,
    pub(crate) extern_free: Vec<u32>,
    /// All Store-allocated `StoreExnObject`s (kept alive while Store lives, traced during GC).
    pub(crate) exn_objects: Vec<StoreExnBox>,
    pub(crate) exn_by_ptr: HashMap<usize, usize>,
    /// Conservative Minor-GC dirty flags cleared whenever a collection or snapshot restore
    /// guarantees all pointers in the corresponding root set live in Old Space (or are immediates).
    pub(crate) host_roots_may_have_young: bool,
    pub(crate) weak_refs_may_have_young: bool,
    pub(crate) ephemerons_may_have_young: bool,
    pub(crate) exn_objects_may_have_young: bool,
    // ---- Incremental Tri-Color SATB Major GC Marking & Lazy Sweeping State ----
    /// Current phase of the incremental Major GC state machine (`Idle`, `Marking`, `Sweeping`).
    pub(crate) inc_phase: IncrementalPhase,
    /// `true` while `inc_phase == IncrementalPhase::Marking` (kept as a fast boolean for write barriers).
    pub(crate) mark_phase_active: bool,
    /// Active Old semi-space locked for the active incremental marking/sweeping cycle.
    pub(crate) inc_mark_old_is_b: bool,
    /// Current address cursor in active Old Space during `IncrementalPhase::Sweeping`.
    pub(crate) inc_sweep_cursor: u64,
    /// Fixed high-water mark captured at STW Remark (`[old_base .. inc_sweep_end)` is swept;
    /// objects bump-allocated at `>= inc_sweep_end` during sweeping are live and skipped).
    pub(crate) inc_sweep_end: u64,
    /// Lowest 512-byte card index whose pre-sweep `old_card_first_obj` entry has not yet been
    /// reset and rebuilt by the incremental sweeper.
    pub(crate) inc_sweep_card_cleared_upto: usize,
    /// Highest page-aligned Old Space address already reclaimed via `reset_private_pages` during
    /// the current incremental sweep cycle (avoids redundant resets when coalescing across slices).
    pub(crate) inc_sweep_reset_upto: usize,
    /// Total incremental sweep slices completed across the lifetime of this Store.
    pub(crate) inc_sweep_slices_completed: u64,
    /// Tri-color gray worklist of marked Old-gen objects awaiting field scanning.
    pub(crate) inc_mark_stack: Vec<u64>,
    /// SATB pre-write buffer capturing overwritten Old-gen/extern references during active marking.
    pub(crate) satb_buffer: Vec<u64>,
    /// Old-gen card indices dirtied/cleared while incremental marking is active (rescanned at Remark).
    pub(crate) inc_dirty_cards: Vec<usize>,
    /// WeakMap tables discovered live during the active incremental marking cycle.
    pub(crate) inc_live_weak_tables: Vec<u64>,
    pub(crate) inc_live_weak_table_set: HashSet<u64>,
    /// `ExternRef` liveness flags accumulated during the active incremental marking cycle.
    pub(crate) inc_extern_live: Vec<bool>,
    /// Active hardware write-watch slot in `signal::GC_WRITE_WATCH_SLOTS` (`None` if inactive).
    pub(crate) inc_write_watch_slot: Option<usize>,
    /// Byte length of active Old Space prefix protected by `inc_write_watch_slot`.
    pub(crate) inc_write_watch_len: usize,
    /// Conservative fallback flag forcing STW Remark to rescan all Old cards if write-watch slots
    /// were exhausted or an `InterruptHandle` altered Old Space protections mid-mark.
    pub(crate) inc_dirty_all_cards: bool,
    /// Snapshot of `InterruptHandle::prot_change_count()` captured under lock when the incremental
    /// mark cycle started.
    pub(crate) inc_prot_change_count: u64,
    /// Active Old Space bump pointer captured at `start_incremental_mark`; objects at addresses
    /// `>= inc_initial_old_alloc` did not exist in the mark-start snapshot.
    pub(crate) inc_initial_old_alloc: u64,
    /// `extern_arena.len()` captured at `start_incremental_mark` for conservative overflow fallback.
    pub(crate) inc_initial_extern_len: usize,
    /// Addresses inside `[old_base .. inc_initial_old_alloc)` allocated out of `old_free_lists`
    /// AFTER `start_incremental_mark` (must be skipped when replaying mark-start page backups).
    pub(crate) inc_newly_allocated_old: HashSet<u64>,
    /// Host OS page size captured for the active incremental SATB page-backup buffer.
    pub(crate) inc_backup_page_sz: usize,
    /// Atomic 1-bit-per-page bitmap recording which watched Old pages have been snapshotted once.
    pub(crate) inc_page_saved_bitmap: Vec<AtomicU64>,
    /// Pre-allocated pre-write Old page backup storage (`backup_capacity * inc_backup_page_sz`).
    pub(crate) inc_backup_buf: Vec<u8>,
    /// Pre-allocated page base address table paired 1:1 with slots in `inc_backup_buf`.
    pub(crate) inc_saved_page_addrs: Vec<AtomicUsize>,
    /// Lowest backup slot index whose recorded Nursery pointers are still valid (advanced across
    /// Minor GCs after evacuating any pre-write Nursery references from earlier backup pages).
    pub(crate) inc_backup_nursery_valid_from: usize,
    /// Total incremental marking slices completed across the lifetime of this Store.
    pub(crate) inc_slices_completed: u64,
    /// Total Old-gen objects scanned during incremental marking slices.
    pub(crate) inc_objects_marked: u64,
    /// Test-only fault-injection hook forcing the next `ensure_old_committed` call to fail.
    #[cfg(test)]
    pub(crate) fail_next_old_commit: bool,
}

// =========================================================================
// Generational Copying Garbage Collector
// (Young Nursery Minor GC with 512 B Old Card Table + Full Semi-Space Major GC)
// =========================================================================

/// Performs either a fast Young-Nursery Minor GC or a full Old+Nursery Major GC for `store`,
/// ensuring at least `req_bytes` of free bump-allocation space in the Young Nursery.
///
/// When `reclaim_old` is `true` (explicit host `Store::gc()`), ALWAYS runs a Major GC so that
/// unreachable `ExternRef` payloads are swept, dead Old weak/ephemeron entries are retired,
/// Old Space is compacted and flipped (`OLD_A <-> OLD_B`), and inactive Old + empty Nursery
/// physical pages are immediately returned to the OS.
///
/// When `reclaim_old` is `false` (automatic bump-alloc GC during active execution), runs a
/// zero-syscall Minor GC whenever the Nursery can safely promote into already-committed active
/// Old Space headroom (`old_used + nursery_used <= old_cap`), scanning only dirty 512-byte Old
/// cards instead of copying the entire Old Space heap.
///
/// Returns `Ok(())` on success, or `Err(GcHeapOutOfMemory)` if `live_bytes + req_bytes > heap_cap`.
pub(crate) unsafe fn collect_store_gc(
    store: &mut StoreInner,
    req_bytes: u64,
    gc_call_ret_rsp: u64,
    reclaim_old: bool,
) -> std::result::Result<(), GcHeapOutOfMemory<()>> {
    if req_bytes > store.gc.heap_cap.min(NURSERY_RESERVE_BYTES - 4096) as u64 {
        return Err(GcHeapOutOfMemory::new((), req_bytes));
    }

    // Free any `OwnedRooted<T>` handles dropped since the last GC before tracing roots.
    store.drain_dropped_owned_roots();

    if store.gc.arena_base == 0 {
        if req_bytes == 0 {
            return Ok(());
        }
        store
            .ensure_gc_initialized()
            .map_err(|_| GcHeapOutOfMemory::new((), req_bytes))?;
        if store.state.gc_alloc_ptr.saturating_add(req_bytes) <= store.state.gc_alloc_limit {
            return Ok(());
        }
    }

    // Ensure GC arena pages are writable before copying (O(1) atomic fast-path when un-interrupted).
    store.interrupt.restore_all_rw();

    let old_base = store.gc.active_old_base();
    let old_span = (store.gc.old_alloc_ptr - old_base) as usize;
    let nursery_base = store.gc.nursery_base();
    let nursery_used = (store.state.gc_alloc_ptr - nursery_base) as usize;
    let req_usize = usize::try_from(req_bytes).unwrap_or(usize::MAX);

    let mut minor_reserve_cap: Option<usize> = None;
    if !reclaim_old
        && nursery_used > 0
        && req_usize <= store.gc.nursery_cap
        && store
            .gc
            .old_live_bytes
            .saturating_add(nursery_used)
            .saturating_add(req_usize)
            <= store.gc.heap_cap
        && old_span.saturating_add(nursery_used) <= store.gc.heap_cap
    {
        let worst_case_old = old_span.saturating_add(nursery_used);
        if worst_case_old <= store.gc.old_cap {
            minor_reserve_cap = Some(store.gc.old_cap);
        } else if store.gc.nursery_survival_ema <= 200 && store.gc.minor_headroom_bumps < 2 {
            // Low-survival workloads approaching `old_cap` can safely avoid a full Major GC
            // when expected survivors fit within `old_cap` AND we pre-commit the full worst-case
            // evacuation footprint (`old_span + nursery_used <= heap_cap`) before copying.
            let est_survivors =
                ((nursery_used as u128 * u128::from(store.gc.nursery_survival_ema)) / 500) as usize;
            let est_survivors = est_survivors.max(16 * 1024);
            let reserve = ((worst_case_old + 4095) & !4095).min(store.gc.heap_cap);
            if old_span.saturating_add(est_survivors) <= store.gc.old_cap
                && reserve >= worst_case_old
                && reserve <= store.gc.heap_cap
                && store
                    .gc
                    .ensure_old_committed(store.gc.old_active_is_b, reserve)
            {
                minor_reserve_cap = Some(reserve);
            }
        }
    }

    let res = if let Some(to_cap) = minor_reserve_cap {
        unsafe { collect_minor_gc(store, req_usize, gc_call_ret_rsp, to_cap) };
        Ok(())
    } else {
        unsafe { collect_major_mark_sweep(store, req_bytes, gc_call_ret_rsp, reclaim_old, false) }
    };
    if res.is_ok() {
        assert!(
            store.state.gc_alloc_ptr.saturating_add(req_bytes) <= store.state.gc_alloc_limit
                && store.gc.nursery_commit >= SPACE_START_PAD + store.gc.nursery_cap,
            "collect_store_gc returned Ok without committed nursery headroom for req_bytes={req_bytes}"
        );
    }
    res
}

/// Allocates a large object (`>= LARGE_OBJECT_THRESHOLD`) directly in Old Space without inflating
/// or copying through the Young Nursery, returning `(ptr, dirty_end_addr)`.
unsafe fn gc_alloc_old_direct(
    store: &mut StoreInner,
    size_bytes: u64,
) -> std::result::Result<(u64, u64), GcHeapOutOfMemory<()>> {
    let max_obj = store
        .gc
        .heap_cap
        .min(SEMI_SPACE_RESERVE_BYTES - SPACE_START_PAD) as u64;
    if size_bytes > max_obj {
        return Err(GcHeapOutOfMemory::new((), size_bytes));
    }
    let size_usize = size_bytes as usize;
    store.interrupt.restore_all_rw();

    for attempt in 0..2 {
        let nursery_used = (store.state.gc_alloc_ptr - store.gc.nursery_base()) as usize;
        let within_heap_cap = store
            .gc
            .old_live_bytes
            .saturating_add(nursery_used)
            .saturating_add(size_usize)
            <= store.gc.heap_cap;
        let old_is_b = store.gc.old_active_is_b;
        let old_space_start = store.gc.old_space_start(old_is_b);
        let old_base = store.gc.old_base(old_is_b);

        if within_heap_cap {
            let ww_view = store.gc.active_write_watch_view();
            // 1. Prefer reusing an existing coalesced free-list block inside `old_cap`.
            if store.gc.old_live_bytes.saturating_add(size_usize) <= store.gc.old_cap
                && let Some(ptr) = store.gc.old_free_lists.alloc(
                    size_usize,
                    &mut store.gc.old_card_first_obj,
                    old_space_start,
                    ww_view,
                )
            {
                store.gc.old_live_bytes += size_usize;
                record_card_first_obj_min(&mut store.gc.old_card_first_obj, old_space_start, ptr);
                let end_dirty = page_extent((ptr + size_bytes) as usize - old_space_start);
                let dirty_slot = store.gc.old_dirty_mut(old_is_b);
                if end_dirty > *dirty_slot {
                    *dirty_slot = end_dirty;
                }
                if store.gc.mark_phase_active {
                    if ptr < store.gc.inc_initial_old_alloc {
                        store.gc.inc_newly_allocated_old.insert(ptr);
                    }
                    store.gc.prepare_old_write_for_incremental(ptr, size_usize);
                    store.gc.mark_old_for_incremental(ptr, size_usize);
                }
                store.state.gc_alloc_limit = store.gc.nursery_limit();
                // Reused free-list blocks may contain stale bytes, so require zeroing if zero-init.
                return Ok((ptr, ptr + size_bytes));
            }

            // 2. Otherwise bump-allocate inside committed active Old Space (`old_cap`).
            let old_alloc = store.gc.old_alloc_ptr;
            let new_end = old_alloc + size_bytes;
            let new_span = (new_end - old_base) as usize;
            if new_span <= store.gc.old_cap {
                let prev_dirty = *store.gc.old_dirty_mut(old_is_b);
                let dirty_end_addr = (old_space_start + prev_dirty) as u64;
                let end_dirty = page_extent(new_end as usize - old_space_start);
                let dirty_slot = store.gc.old_dirty_mut(old_is_b);
                if end_dirty > *dirty_slot {
                    *dirty_slot = end_dirty;
                }
                store.gc.old_alloc_ptr = new_end;
                store.gc.old_live_bytes += size_usize;
                record_card_first_obj_min(
                    &mut store.gc.old_card_first_obj,
                    old_space_start,
                    old_alloc,
                );
                if store.gc.mark_phase_active {
                    store
                        .gc
                        .prepare_old_write_for_incremental(old_alloc, size_usize);
                    store.gc.mark_old_for_incremental(old_alloc, size_usize);
                }
                store.state.gc_alloc_limit = store.gc.nursery_limit();
                return Ok((old_alloc, dirty_end_addr));
            }
        }

        if attempt == 1 {
            return Err(GcHeapOutOfMemory::new((), size_bytes));
        }

        // Sweep dead Old objects in place (and grow `old_cap` within `heap_cap` if needed)
        // without inflating the Young Nursery.
        store.drain_dropped_owned_roots();
        unsafe { collect_major_mark_sweep(store, size_bytes, 0, false, true)? };
    }
    Err(GcHeapOutOfMemory::new((), size_bytes))
}

/// Allocates `size_bytes` (8-byte aligned), routing large objects (`>= LARGE_OBJECT_THRESHOLD`)
/// directly to Old Space and small objects to the Young Nursery. Returns `(ptr, dirty_end_addr)`
/// where pages strictly at/above `dirty_end_addr` are guaranteed OS-zeroed.
pub(crate) unsafe fn gc_alloc_object(
    store: &mut StoreInner,
    size_bytes: u64,
) -> std::result::Result<(u64, u64), GcHeapOutOfMemory<()>> {
    debug_assert!((size_bytes & 7) == 0 && size_bytes >= 8);
    if store.gc.arena_base == 0 {
        store
            .ensure_gc_initialized()
            .map_err(|_| GcHeapOutOfMemory::new((), size_bytes))?;
    }
    if size_bytes >= LARGE_OBJECT_THRESHOLD as u64 {
        return unsafe { gc_alloc_old_direct(store, size_bytes) };
    }
    if store.state.gc_alloc_ptr.saturating_add(size_bytes) > store.state.gc_alloc_limit {
        unsafe { collect_store_gc(store, size_bytes, 0, false)? };
    }
    let ptr = store.state.gc_alloc_ptr;
    store.state.gc_alloc_ptr = ptr + size_bytes;
    let dirty_end_addr = (store.gc.nursery_start() + store.gc.nursery_dirty) as u64;
    Ok((ptr, dirty_end_addr))
}

/// Allocates `size_bytes` (8-byte aligned) in the Store's GC heap, triggering GC
/// if necessary and returning `Err(GcHeapOutOfMemory)` on recoverable OOM.
pub(crate) unsafe fn gc_bump_alloc(
    store: &mut StoreInner,
    size_bytes: u64,
) -> std::result::Result<u64, GcHeapOutOfMemory<()>> {
    unsafe { gc_alloc_object(store, size_bytes).map(|(ptr, _)| ptr) }
}

// =========================================================================
// Public Rooted GC Reference Types (`RootScope`, `Rooted<T>`, `OwnedRooted<T>`, ...)
// =========================================================================

pub trait GcRefType: Copy + 'static {}

#[derive(Clone, Copy, Debug)]
pub struct AnyRef;
#[derive(Clone, Copy, Debug)]
pub struct EqRef;
#[derive(Clone, Copy, Debug)]
pub struct StructRef;
#[derive(Clone, Copy, Debug)]
pub struct ArrayRef;
#[derive(Clone, Copy, Debug)]
pub struct ExternRef;
#[derive(Clone, Copy, Debug)]
pub struct ExnRef;

/// A GC reference rooted for the lifetime of the enclosing `RootScope` (or `Store` if created outside a scope).
#[derive(Debug)]
pub struct Rooted<T: GcRefType> {
    pub(crate) store_id: u64,
    pub(crate) slot_idx: u32,
    pub(crate) generation: u32,
    pub(crate) _marker: PhantomData<T>,
}

struct OwnedRootToken {
    slot_idx: u32,
    generation: u32,
    cleanup: Arc<std::sync::Mutex<Vec<(u32, u32)>>>,
}

/// An owned GC root that stays alive across `RootScope`s until all clones are dropped.
pub struct OwnedRooted<T: GcRefType> {
    pub(crate) store_id: u64,
    token: Arc<OwnedRootToken>,
    pub(crate) _marker: PhantomData<T>,
}

/// Trait allowing `Rooted::ref_eq` and `WeakAnyRef::new` to accept both `Rooted<T>` and `OwnedRooted<T>`.
pub trait RootedRef<T: GcRefType> {
    fn root_handle(&self) -> (u64, u32, u32);
}

/// Lexically scoped GC root frame: frees all `Rooted<T>` created inside it on `Drop`.
pub struct RootScope<'a, S: AsContextMut> {
    pub(crate) store: &'a mut S,
}

/// Pre-validated struct allocator (`StructRefPre`).
#[derive(Clone, Debug)]
pub struct StructRefPre {
    pub(crate) ty: StructType,
    fields: Arc<[(u32, GcStorageKind, wtime_types::StorageType)]>,
    total_bytes: u32,
    descriptor_cid: Option<u32>,
}

/// Pre-validated array allocator (`ArrayRefPre`).
#[derive(Clone, Debug)]
pub struct ArrayRefPre {
    pub(crate) ty: ArrayType,
}

/// Pre-validated exception allocator (`ExnRefPre`).
#[derive(Clone, Debug)]
pub struct ExnRefPre {
    pub(crate) ty: ExnType,
}

// =========================================================================
// `WeakAnyRef` and `GcEphemeron` + `RawGcEphemerons`
// =========================================================================

/// Weak reference to a GC heap object owned by an `owner` object; clears if either dies.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct WeakAnyRef {
    pub(crate) store_id: u64,
    pub(crate) slot_idx: u32,
    pub(crate) generation: u32,
}

/// Outcome of `RawGcEphemerons::set_value_if_matches_raw`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum GcEphemeronUpdate {
    Updated,
    Mismatch,
    Retired,
}

/// Collector-managed ephemeron edge `(owner, key) -> Option<value>`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct GcEphemeron {
    pub(crate) store_id: u64,
    pub(crate) slot_idx: u32,
    pub(crate) generation: u32,
}

/// Borrowed non-collecting view of a Store's ephemeron table (passed to `GcEphemeron::with_raw_access`).
pub struct RawGcEphemerons<'a> {
    store_id: u64,
    gc: &'a mut GcHeap,
    state: &'a StoreState,
}

// =========================================================================
// Dynamic `Val` Enum + GC Storage Helpers
// =========================================================================

/// Opaque handle to a WebAssembly `stack-switching` continuation belonging to a specific [`crate::Store`].
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct ContRef {
    pub(crate) store_id: u64,
    pub(crate) handle: u64,
    pub(crate) cont_cid: u32,
}

impl ContRef {
    /// Returns the underlying Store-local generational continuation handle word.
    #[inline]
    pub const fn raw_handle(&self) -> u64 {
        self.handle
    }
}

impl<T> crate::Store<T> {
    /// Returns `true` while an incremental Major GC cycle is active (in either marking or
    /// incremental Old-gen sweeping phase).
    #[inline]
    pub fn gc_incremental_active(&self) -> bool {
        self.inner.gc.is_incremental_active()
    }
}

impl<T> crate::StoreContext<'_, T> {
    /// Returns `true` while an incremental Major GC cycle is active (in either marking or
    /// incremental Old-gen sweeping phase).
    #[inline]
    pub fn gc_incremental_active(&self) -> bool {
        self.inner.gc.is_incremental_active()
    }
}

impl<T> crate::StoreContextMut<'_, T> {
    /// Returns `true` while an incremental Major GC cycle is active (in either marking or
    /// incremental Old-gen sweeping phase).
    #[inline]
    pub fn gc_incremental_active(&self) -> bool {
        self.inner.gc.is_incremental_active()
    }
}

#[derive(Clone, Copy, Debug)]
pub enum Val {
    I32(i32),
    I64(i64),
    F32(u32),
    F64(u64),
    V128(u128),
    FuncRef(Option<crate::instance::Func>),
    ExternRef(Option<Rooted<ExternRef>>),
    AnyRef(Option<Rooted<AnyRef>>),
    ExnRef(Option<Rooted<ExnRef>>),
    ContRef(Option<ContRef>),
}
