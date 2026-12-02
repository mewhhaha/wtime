//! Cheney semi-space copying GC, multi-module return-address stack walker,
//! `WeakAnyRef`, `GcEphemeron` + registered WeakMap tables, `ExternRef` finalization sweep,
//! and rooted GC reference API (`RootScope`, `Rooted`, `OwnedRooted`, `AnyRef`, `EqRef`,
//! `StructRef`, `ArrayRef`, `ExternRef`, `ExnRef`).

use std::any::Any;
use std::collections::{HashMap, HashSet};
use std::marker::PhantomData;
use std::sync::Arc;

use wtime_aot::x64::gc_rt::{
    STORE_COMPACT_SAFEPOINTS, STORE_COMPACT_SAFEPOINTS_V2, STORE_COMPACT_SAFEPOINTS_V3,
    STORE_COMPACT_SAFEPOINTS_V3_HEADER_LEN, STORE_COMPACT_SAFEPOINTS_V3_SENTINEL,
    STORE_WIDE_SAFEPOINTS_V2,
};
use wtime_aot::x64::module::{
    GC_EXT_I31_TAG_HI, GC_HDR_KIND_ARRAY, GC_HDR_KIND_INTERNAL_EXTERN, GC_HDR_KIND_STRUCT,
    GcStorageKind, MAX_TOTAL_RODATA_BYTES,
};

use crate::abi::{
    CompactSafepointEntry, GcStackChainNode, SafepointEntry, SafepointHeader, StoreState,
    decode_host_extern_slot, encode_host_extern_raw,
};
use crate::config::RegisteredCodeRange;
use crate::error::{Error, GcHeapOutOfMemory, Result, Trap};
use crate::signal::InterruptHandle;
use crate::store::{AsContext, AsContextMut, StoreInner};
use crate::types::{ArrayType, CanonComposite, CanonTypeInfo, ExnType, StructType, ValType};

/// Generational GC arena layout (16 GiB object address space + 26 MiB card table):
/// - `OLD_A`:      `[arena_base + 0 GiB + 64,    arena_base + 6.5 GiB)` (6.5 GiB Old semi-space A)
/// - `OLD_B`:      `[arena_base + 6.5 GiB + 64,  arena_base + 13 GiB)`  (6.5 GiB Old semi-space B)
/// - `NURSERY`:    `[arena_base + 13 GiB + 64,   arena_base + 16 GiB)`  (3 GiB young bump-alloc space)
/// - `CARD_TABLE`: `[arena_base + 16 GiB,        arena_base + 16 GiB + 26 MiB)` (1 B / 512 B Old card)
///
/// Skipping the first 64 bytes of each space guarantees every live 8-byte-aligned GC object pointer
/// `p` has an offset `off = p - arena_base` in `[64, 16 GiB)` with `off & 7 == 0`. Encoding its
/// 32-bit raw handle as `raw = (off >> 2) as u32` (decoded as `arena_base + ((raw as u64) << 2)`)
/// guarantees `raw != 0`, `raw & 1 == 0` (distinct from null `0` and `i31` `bit 0 == 1`).
/// `OLD_A`, `OLD_B`, and `NURSERY` occupy disjoint address ranges, so both Nursery promotion and
/// Major GC (`OLD_A <-> OLD_B`) always move every surviving object to a distinct raw handle.
pub const SEMI_SPACE_RESERVE_BYTES: usize = 13usize << 29; // 6.5 GiB per Old semi-space
const OLD_A_OFFSET: usize = 0;
const OLD_B_OFFSET: usize = SEMI_SPACE_RESERVE_BYTES; // 6.5 GiB
const NURSERY_OFFSET: usize = SEMI_SPACE_RESERVE_BYTES * 2; // 13 GiB
const NURSERY_RESERVE_BYTES: usize = 3usize << 30; // 3 GiB Young Nursery
const CARD_TABLE_OFFSET: usize = NURSERY_OFFSET + NURSERY_RESERVE_BYTES; // 16 GiB
const CARD_SHIFT: usize = 9; // 512 bytes per card
const CARD_BYTES: usize = 1usize << CARD_SHIFT;
const OLD_SPACE_CARDS_BYTES: usize = SEMI_SPACE_RESERVE_BYTES >> CARD_SHIFT; // 13 MiB per Old space
pub(crate) const GC_ADDR_RANGE_BYTES: usize = CARD_TABLE_OFFSET; // 16 GiB (OLD_A + OLD_B + NURSERY)
const ARENA_TOTAL_BYTES: usize = CARD_TABLE_OFFSET + OLD_SPACE_CARDS_BYTES * 2; // 16 GiB + 26 MiB
const SPACE_START_PAD: usize = 64;

pub(crate) fn page_extent(bytes: usize) -> usize {
    bytes.next_multiple_of(crate::memory::host_page_size())
}

/// A 31-bit signed integer stored unboxed in Wasm GC `i31ref` slots (`(val << 1) | 1`).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct I31(u32);

impl I31 {
    pub const fn wrapping_i32(v: i32) -> Self {
        Self((v as u32) & 0x7fff_ffff)
    }

    pub const fn wrapping_u32(v: u32) -> Self {
        Self(v & 0x7fff_ffff)
    }

    pub const fn new_i32(v: i32) -> Option<Self> {
        if v >= -(1 << 30) && v < (1 << 30) {
            Some(Self((v as u32) & 0x7fff_ffff))
        } else {
            None
        }
    }

    pub const fn new_u32(v: u32) -> Option<Self> {
        if v < (1 << 31) { Some(Self(v)) } else { None }
    }

    pub const fn get_i32(self) -> i32 {
        ((self.0 << 1) as i32) >> 1
    }

    pub const fn get_u32(self) -> u32 {
        self.0
    }

    #[inline]
    pub(crate) const fn to_abi_word(self) -> u64 {
        (((self.0 as u64) << 1) | 1) & 0xffff_ffff
    }

    #[inline]
    pub(crate) const fn from_abi_word(w: u64) -> Option<Self> {
        if (w & 1) != 0 {
            Some(Self(((w as u32) >> 1) & 0x7fff_ffff))
        } else {
            None
        }
    }
}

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

impl ValRaw {
    pub const fn i32(v: i32) -> Self {
        Self { i32: v }
    }
    pub const fn i64(v: i64) -> Self {
        Self { i64: v }
    }
    pub const fn f32(bits: u32) -> Self {
        Self { f32: bits }
    }
    pub const fn f64(bits: u64) -> Self {
        Self { f64: bits }
    }
    pub const fn v128(v: u128) -> Self {
        Self { v128: v }
    }
    pub const fn anyref(raw: u32) -> Self {
        Self { anyref: raw }
    }
    pub const fn externref(raw: u32) -> Self {
        Self { externref: raw }
    }
    pub const fn null() -> Self {
        Self { raw_u64: 0 }
    }
    pub fn get_i32(&self) -> i32 {
        unsafe { self.i32 }
    }
    pub fn get_i64(&self) -> i64 {
        unsafe { self.i64 }
    }
    pub fn get_f32(&self) -> u32 {
        unsafe { self.f32 }
    }
    pub fn get_f64(&self) -> u64 {
        unsafe { self.f64 }
    }
    pub fn get_v128(&self) -> u128 {
        unsafe { self.v128 }
    }
    pub fn get_anyref(&self) -> u32 {
        unsafe { self.anyref }
    }
    pub fn get_externref(&self) -> u32 {
        unsafe { self.externref }
    }
    pub fn get_u64(&self) -> u64 {
        unsafe { self.raw_u64 }
    }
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

impl Drop for StoreExnBox {
    fn drop(&mut self) {
        if !self.ptr.is_null() {
            unsafe {
                std::alloc::dealloc(self.ptr, self.layout);
            }
        }
    }
}

/// Per-`Store` generational GC heap (Young Nursery + dual-semi-space Old Space + 512 B card table)
/// plus root tables and Weak/Ephemeron/Extern arenas.
pub(crate) struct GcHeap {
    pub(crate) arena_base: usize,
    /// Which Old semi-space is currently active (`false` = `OLD_A` @ +0, `true` = `OLD_B` @ +4 GiB).
    pub(crate) old_active_is_b: bool,
    /// Initial committed bytes of Old Space (floor when shrinking back after bursts).
    pub(crate) init_cap: usize,
    /// Active Old Space capacity (4 KiB-aligned, bounded by `heap_cap`).
    pub(crate) old_cap: usize,
    /// Active Old Space bump pointer (`[active_old_base() .. active_old_base() + old_cap]`).
    pub(crate) old_alloc_ptr: u64,
    /// Hard cap for live heap + request bytes (bounded by `StoreLimits` & `SEMI_SPACE_RESERVE_BYTES - 4096`).
    pub(crate) heap_cap: usize,
    /// Currently committed RW prefix bytes (4 KiB-aligned) of `OLD_A` and `OLD_B`.
    pub(crate) old_a_commit: usize,
    pub(crate) old_b_commit: usize,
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
    /// Incremented whenever GC retires at least one `WeakAnyRef`.
    pub(crate) weak_retire_count: u64,
    /// Generational `GcEphemeron` table.
    pub(crate) ephemerons: Vec<EphemeronEntry>,
    pub(crate) ephemerons_free: Vec<u32>,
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
}

impl Drop for GcHeap {
    fn drop(&mut self) {
        if self.arena_base != 0 {
            self.interrupt.remove_region(self.old_space_start(false));
            self.interrupt.remove_region(self.old_space_start(true));
            self.interrupt.remove_region(self.nursery_start());
            unsafe {
                let _ = libc::munmap(self.arena_base as *mut libc::c_void, ARENA_TOTAL_BYTES);
            }
        }
    }
}

impl GcHeap {
    pub(crate) fn new(
        init_bytes: usize,
        heap_cap: usize,
        interrupt: InterruptHandle,
    ) -> Result<Self> {
        let max_allowed = SEMI_SPACE_RESERVE_BYTES - 4096;
        let heap_cap = heap_cap.clamp(64 * 1024, max_allowed);
        let init_cap = ((init_bytes.min(heap_cap) + 4095) & !4095).max(64 * 1024);
        let nursery_init_cap =
            (((init_cap / 2).clamp(32 * 1024, 1024 * 1024).min(heap_cap) + 4095) & !4095)
                .max(32 * 1024);

        let base = unsafe {
            libc::mmap(
                std::ptr::null_mut(),
                ARENA_TOTAL_BYTES,
                libc::PROT_NONE,
                libc::MAP_PRIVATE | libc::MAP_ANONYMOUS | libc::MAP_NORESERVE,
                -1,
                0,
            )
        };
        if base == libc::MAP_FAILED {
            return Err(Error::msg("failed to reserve 16 GiB GC virtual arena"));
        }
        let arena_base = base as usize;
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
        let nursery_commit = page_extent(SPACE_START_PAD + nursery_init_cap);
        let nursery_start = arena_base + NURSERY_OFFSET;
        let card_a_start = arena_base + CARD_TABLE_OFFSET;

        let rc1 = unsafe {
            libc::mprotect(
                arena_base as *mut libc::c_void,
                old_a_commit,
                libc::PROT_READ | libc::PROT_WRITE,
            )
        };
        let rc2 = unsafe {
            libc::mprotect(
                card_a_start as *mut libc::c_void,
                old_a_card_commit,
                libc::PROT_READ | libc::PROT_WRITE,
            )
        };
        let rc3 = unsafe {
            libc::mprotect(
                nursery_start as *mut libc::c_void,
                nursery_commit,
                libc::PROT_READ | libc::PROT_WRITE,
            )
        };
        if rc1 != 0 || rc2 != 0 || rc3 != 0 {
            unsafe {
                let _ = libc::munmap(base, ARENA_TOTAL_BYTES);
            }
            return Err(Error::msg(
                "failed to commit initial generational GC spaces",
            ));
        }
        interrupt.set_region(arena_base, old_a_commit);
        interrupt.set_region(nursery_start, nursery_commit);

        Ok(Self {
            arena_base,
            old_active_is_b: false,
            init_cap,
            old_cap: init_cap,
            old_alloc_ptr: (arena_base + OLD_A_OFFSET + SPACE_START_PAD) as u64,
            heap_cap,
            old_a_commit,
            old_b_commit: 0,
            old_a_card_commit,
            old_b_card_commit: 0,
            old_card_first_obj: Vec::new(),
            nursery_init_cap,
            nursery_cap: nursery_init_cap,
            nursery_commit,
            nursery_dirty: 0,
            minor_gc_count: 0,
            major_gc_count: 0,
            interrupt,
            host_roots: Vec::new(),
            host_roots_free: Vec::new(),
            scope_starts: Vec::new(),
            scoped_roots: Vec::new(),
            weak_refs: Vec::new(),
            weak_refs_free: Vec::new(),
            weak_retire_count: 0,
            ephemerons: Vec::new(),
            ephemerons_free: Vec::new(),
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
        })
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

    #[inline]
    pub(crate) fn heap_capacity(&self) -> usize {
        self.old_cap.max(self.nursery_cap)
    }

    #[inline]
    fn old_commit_mut(&mut self, is_b: bool) -> &mut usize {
        if is_b {
            &mut self.old_b_commit
        } else {
            &mut self.old_a_commit
        }
    }

    #[inline]
    fn old_card_commit_mut(&mut self, is_b: bool) -> &mut usize {
        if is_b {
            &mut self.old_b_card_commit
        } else {
            &mut self.old_a_card_commit
        }
    }

    /// Commits RW pages in Old Space `is_b` and its matching card table to cover `cap` bytes.
    pub(crate) fn ensure_old_committed(&mut self, is_b: bool, cap: usize) -> bool {
        let space_start = self.old_space_start(is_b);
        let commit_needed = page_extent(SPACE_START_PAD + cap);
        let prev_commit = *self.old_commit_mut(is_b);
        if commit_needed > prev_commit {
            let delta_ptr = (space_start + prev_commit) as *mut libc::c_void;
            let delta_len = commit_needed - prev_commit;
            let rc =
                unsafe { libc::mprotect(delta_ptr, delta_len, libc::PROT_READ | libc::PROT_WRITE) };
            if rc != 0 {
                return false;
            }
            *self.old_commit_mut(is_b) = commit_needed;
            self.interrupt.set_region(space_start, commit_needed);
        }
        let card_needed = page_extent(commit_needed >> CARD_SHIFT);
        let prev_card = *self.old_card_commit_mut(is_b);
        if card_needed > prev_card {
            let card_start = self.card_table_start(is_b);
            let delta_ptr = (card_start + prev_card) as *mut libc::c_void;
            let delta_len = card_needed - prev_card;
            let rc =
                unsafe { libc::mprotect(delta_ptr, delta_len, libc::PROT_READ | libc::PROT_WRITE) };
            if rc != 0 {
                return false;
            }
            *self.old_card_commit_mut(is_b) = card_needed;
        }
        true
    }

    /// Reclaims pages above `keep_commit` (or all pages if `keep_commit == 0`) from Old Space `is_b`
    /// and its card table by discarding and protecting their pages.
    pub(crate) fn shrink_old_space(&mut self, is_b: bool, keep_commit: usize) {
        let space_start = self.old_space_start(is_b);
        let cur_commit = *self.old_commit_mut(is_b);
        if cur_commit > keep_commit {
            if keep_commit == 0 {
                self.interrupt.remove_region(space_start);
            }
            let tail_ptr = (space_start + keep_commit) as *mut libc::c_void;
            let tail_len = cur_commit - keep_commit;
            unsafe {
                crate::memory::reset_private_pages(tail_ptr, tail_len);
                let _ = libc::mprotect(tail_ptr, tail_len, libc::PROT_NONE);
            }
            *self.old_commit_mut(is_b) = keep_commit;
            if keep_commit > 0 {
                self.interrupt.set_region(space_start, keep_commit);
            }
        }
        let keep_card = if keep_commit == 0 {
            0
        } else {
            page_extent(keep_commit >> CARD_SHIFT)
        };
        let cur_card = *self.old_card_commit_mut(is_b);
        let card_start = self.card_table_start(is_b);
        if cur_card > keep_card {
            let tail_ptr = (card_start + keep_card) as *mut libc::c_void;
            let tail_len = cur_card - keep_card;
            unsafe {
                crate::memory::reset_private_pages(tail_ptr, tail_len);
                let _ = libc::mprotect(tail_ptr, tail_len, libc::PROT_NONE);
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
            let delta_ptr = (start + self.nursery_commit) as *mut libc::c_void;
            let delta_len = needed - self.nursery_commit;
            let rc =
                unsafe { libc::mprotect(delta_ptr, delta_len, libc::PROT_READ | libc::PROT_WRITE) };
            if rc != 0 {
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
            let tail_ptr = (start + keep_commit) as *mut libc::c_void;
            let tail_len = self.nursery_commit - keep_commit;
            unsafe {
                crate::memory::reset_private_pages(tail_ptr, tail_len);
                let _ = libc::mprotect(tail_ptr, tail_len, libc::PROT_NONE);
            }
            self.nursery_commit = keep_commit;
            self.nursery_dirty = self.nursery_dirty.min(keep_commit);
            self.interrupt.set_region(start, keep_commit);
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
                crate::memory::reset_private_pages(
                    (active_start + used_aligned) as *mut libc::c_void,
                    active_commit - used_aligned,
                );
            }
        }
        if nursery_is_empty {
            self.shrink_nursery(self.nursery_init_cap);
            self.nursery_cap = self.nursery_init_cap;
            if self.nursery_dirty > 0 {
                let len = self.nursery_dirty.min(self.nursery_commit);
                unsafe {
                    crate::memory::reset_private_pages(
                        self.nursery_start() as *mut libc::c_void,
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

    #[inline]
    pub(crate) fn is_in_gc_arena(&self, ptr: u64) -> bool {
        let base = self.arena_base as u64;
        ptr >= base && ptr < base.wrapping_add(GC_ADDR_RANGE_BYTES as u64) && (ptr & 7) == 0
    }

    /// Converts an active-heap 64-bit GC pointer / i31 / null into a compact 32-bit raw handle.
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
            let raw = (off >> 2) as u32;
            debug_assert!(raw != 0 && (raw & 1) == 0);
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
            (self.arena_base as u64).wrapping_add(u64::from(raw) << 2)
        }
    }

    #[inline]
    pub(crate) fn is_valid_active_heap_ptr(&self, ptr: u64, state: &StoreState) -> bool {
        if ptr == 0 || (ptr & 7) != 0 {
            return false;
        }
        let old_base = self.active_old_base();
        let nursery_base = self.nursery_base();
        (ptr >= old_base && ptr < self.old_alloc_ptr)
            || (ptr >= nursery_base && ptr < state.gc_alloc_ptr)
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
    // Free any `OwnedRooted<T>` handles dropped since the last GC before tracing roots.
    store.drain_dropped_owned_roots();

    // Ensure GC arena pages are writable before copying (O(1) atomic fast-path when un-interrupted).
    store.interrupt.restore_all_rw();

    let old_base = store.gc.active_old_base();
    let old_used = (store.gc.old_alloc_ptr - old_base) as usize;
    let nursery_base = store.gc.nursery_base();
    let nursery_used = (store.state.gc_alloc_ptr - nursery_base) as usize;
    let req_usize = usize::try_from(req_bytes).unwrap_or(usize::MAX);

    let can_minor = !reclaim_old
        && nursery_used > 0
        && req_usize <= store.gc.nursery_cap
        && old_used.saturating_add(nursery_used) <= store.gc.old_cap
        && old_used
            .saturating_add(nursery_used)
            .saturating_add(req_usize)
            <= store.gc.heap_cap;

    let res = if can_minor {
        unsafe { collect_minor_gc(store, req_usize, gc_call_ret_rsp) };
        Ok(())
    } else {
        unsafe { collect_major_gc(store, req_bytes, gc_call_ret_rsp, reclaim_old) }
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
    oom: bool,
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

        if self.to_alloc + obj_bytes > self.to_limit {
            self.oom = true;
            return old_ptr;
        }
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
                let (total_bytes, gc_offs, ext_offs) = match &self.infos[cid as usize].composite {
                    CanonComposite::Struct {
                        total_bytes,
                        gc_ref_offs,
                        ext_ref_offs,
                        ..
                    } => (*total_bytes, gc_ref_offs, ext_ref_offs),
                    _ => unreachable!(),
                };
                for &off in gc_offs {
                    unsafe { self.trace_slot((obj + u64::from(off)) as *mut u64) };
                }
                for &off in ext_offs {
                    unsafe { self.trace_slot((obj + u64::from(off)) as *mut u64) };
                }
                u64::from(total_bytes)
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
        while self.to_scan < self.to_alloc && !self.oom {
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
        if tbl.is_traced && !tbl.desc.ptr.is_null() {
            for i in 0..tbl.desc.cur_len {
                unsafe { col.trace_slot(tbl.desc.ptr.add(i as usize)) };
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

/// Fast Young-Nursery Minor GC: evacuates only live Young Nursery objects into active Old Space,
/// scanning only dirty 512-byte Old Space cards (zero `mprotect`/`madvise` syscalls, zero copying
/// of Old Space objects, and NO `extern_arena` sweep).
unsafe fn collect_minor_gc(store: &mut StoreInner, req_usize: usize, gc_call_ret_rsp: u64) {
    store.sync_type_descs();
    let types_snap = Arc::clone(&store.types_snapshot);
    let code_ranges = store.sync_code_ranges();

    let old_is_b = store.gc.old_active_is_b;
    let old_space_start = store.gc.old_space_start(old_is_b);
    let old_base = store.gc.old_base(old_is_b);
    let old_alloc_before = store.gc.old_alloc_ptr;
    let old_limit = old_base + store.gc.old_cap as u64;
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
        oom: false,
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
            &code_ranges,
            gc_call_ret_rsp,
            true,
            scan_host_roots,
            scan_exn_objects,
        );
    }

    // 2. Scan dirty 512-byte Old Space cards (skipping 8 clean cards = 4 KiB per u64 check).
    if old_alloc_before > old_base {
        let num_cards =
            (((old_alloc_before as usize) - old_space_start) + CARD_BYTES - 1) >> CARD_SHIFT;
        let mut c = 0usize;
        while c < num_cards {
            if c + 8 <= num_cards {
                let word = unsafe { (card_base.add(c) as *const u64).read_unaligned() };
                if word == 0 {
                    c += 8;
                    continue;
                }
                let end_chunk = c + 8;
                while c < end_chunk {
                    if unsafe { *card_base.add(c) } != 0 {
                        unsafe { *card_base.add(c) = 0 };
                        let first_off = col.to_card_first_obj.get(c).copied().unwrap_or(u16::MAX);
                        if first_off != u16::MAX {
                            let card_start = (old_space_start + (c << CARD_SHIFT)) as u64;
                            let card_end = (card_start + CARD_BYTES as u64).min(old_alloc_before);
                            let mut p = card_start + u64::from(first_off);
                            while p < card_end {
                                p += unsafe { col.scan_object_fields(p) };
                            }
                        }
                    }
                    c += 1;
                }
            } else {
                if unsafe { *card_base.add(c) } != 0 {
                    unsafe { *card_base.add(c) = 0 };
                    let first_off = col.to_card_first_obj.get(c).copied().unwrap_or(u16::MAX);
                    if first_off != u16::MAX {
                        let card_start = (old_space_start + (c << CARD_SHIFT)) as u64;
                        let card_end = (card_start + CARD_BYTES as u64).min(old_alloc_before);
                        let mut p = card_start + u64::from(first_off);
                        while p < card_end {
                            p += unsafe { col.scan_object_fields(p) };
                        }
                    }
                }
                c += 1;
            }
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

    debug_assert!(!col.oom, "Minor GC headroom precondition violated");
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
    store.gc.host_roots_may_have_young = false;
    store.gc.weak_refs_may_have_young = false;
    store.gc.ephemerons_may_have_young = false;
    store.gc.exn_objects_may_have_young = false;

    // 6. Reset Young Nursery bump pointer, adapt nursery cap for large low-survival heaps,
    //    and update dirty watermark (zero syscalls in steady state).
    let nursery_used = nursery_end.saturating_sub(nursery_base) as usize;
    let promoted_bytes = final_old_alloc.saturating_sub(old_alloc_before) as usize;
    let old_used_after = final_old_alloc.saturating_sub(old_base) as usize;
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
        && promoted_bytes.saturating_mul(4) <= nursery_used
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
            || promoted_bytes.saturating_mul(2) > nursery_used
            || old_used_after.saturating_add(store.gc.nursery_cap) > store.gc.old_cap)
    {
        store.gc.shrink_nursery(min_needed_cap);
        store.gc.nursery_cap = min_needed_cap;
    }
    store.state.gc_alloc_ptr = nursery_base;
    store.state.gc_alloc_limit = nursery_base + store.gc.nursery_cap as u64;
    store.state.gc_count = store.state.gc_count.wrapping_add(1);
    store.gc.minor_gc_count = store.gc.minor_gc_count.wrapping_add(1);
}

/// Full stop-the-world Cheney Major GC: evacuates all live objects from BOTH active Old Space
/// and the Young Nursery into the inactive Old semi-space, sweeps unreachable `ExternRef`
/// host payloads, flips `OLD_A <-> OLD_B`, and resizes Old Space + Young Nursery.
unsafe fn collect_major_gc(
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
    let copy_cap = ((total_from_bytes as usize)
        .max(store.gc.old_cap)
        .max(64 * 1024)
        + 4095)
        & !4095;
    let target_cap = copy_cap.min(heap_cap as usize);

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
    let types_snap = Arc::clone(&store.types_snapshot);
    let code_ranges = store.sync_code_ranges();

    let mut extern_live = vec![false; store.gc.extern_arena.len()];
    let prev_old_weak_tables = std::mem::take(&mut store.gc.old_weak_tables);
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
        oom: false,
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
            &code_ranges,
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
    while progress && !col.oom {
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
        while ti < col.live_weak_tables.len() && !col.oom {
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

    // ---- 4. Finalize weak tables, ephemerons, weak refs, and check OOM ----
    if col.oom {
        let _ = col;
        store.gc.old_weak_tables = prev_old_weak_tables;
        store.gc.old_weak_table_set = prev_old_weak_table_set;
        store.gc.young_weak_tables = prev_young_weak_tables;
        store.gc.shrink_old_space(to_is_b, 0);
        return Err(GcHeapOutOfMemory::new((), req_bytes));
    }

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
        store.state.gc_alloc_limit = nursery_base + reset_cap as u64;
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
    store.state.gc_alloc_limit = nursery_base + store.gc.nursery_cap as u64;

    Ok(())
}

enum SafepointSlots<'a> {
    Wide(std::slice::Iter<'a, i32>),
    Compact {
        bytes: &'a [u8],
        remaining: u32,
        previous: i32,
    },
}

impl Iterator for SafepointSlots<'_> {
    type Item = i32;

    fn next(&mut self) -> Option<i32> {
        match self {
            Self::Wide(roots) => roots.next().copied(),
            Self::Compact {
                bytes,
                remaining,
                previous,
            } => {
                if *remaining == 0 {
                    return None;
                }
                // Mark the iterator exhausted if a malformed delta or escape
                // cannot be decoded. Successful decoding restores the count.
                let next_remaining = *remaining - 1;
                *remaining = 0;
                let (&first, rest) = bytes.split_first()?;
                if first == 255 {
                    let (absolute, tail) = rest.split_first_chunk::<4>()?;
                    *previous = i32::from_le_bytes(*absolute);
                    *bytes = tail;
                } else {
                    *previous = previous.checked_add(i32::from(first) * 8)?;
                    *bytes = rest;
                }
                *remaining = next_remaining;
                Some(*previous)
            }
        }
    }
}

struct SafepointHit<'a> {
    frame_caller_ret_off: u32,
    slots: SafepointSlots<'a>,
    live_callee_mask: u8,
    pushed_callee_mask: u8,
}

#[derive(Clone, Copy)]
struct SafepointPcCacheEntry {
    ret_pc: usize,
    range_idx: u32,
    entry_idx: u32,
}

fn safepoint_u32(bytes: &[u8], offset: usize) -> Option<u32> {
    Some(u32::from_le_bytes(*bytes.get(offset..)?.first_chunk()?))
}

struct SafepointsV3<'a> {
    entries: &'a [[u8; 12]],
    frames: &'a [[u8; 8]],
    counts: &'a [[u8; 8]],
    stream: &'a [u8],
}

impl<'a> SafepointsV3<'a> {
    fn parse(bytes: &'a [u8]) -> Option<Self> {
        let header_len = STORE_COMPACT_SAFEPOINTS_V3_HEADER_LEN;
        let (header, body) = bytes.split_at_checked(header_len)?;
        let entries = safepoint_u32(header, 0)? as usize;
        let frames = safepoint_u32(header, 20)? as usize;
        let counts = safepoint_u32(header, 24)? as usize;
        if safepoint_u32(header, 4)? != STORE_COMPACT_SAFEPOINTS_V3
            || safepoint_u32(header, 8)? as usize != header_len
            || safepoint_u32(header, 16)? as usize != bytes.len()
            || frames > entries
            || counts > entries
        {
            return None;
        }
        let (entries, body) = body.split_at_checked(entries.checked_mul(12)?)?;
        let (frames, body) = body.split_at_checked(frames.checked_mul(8)?)?;
        let (counts, root_section) = body.split_at_checked(counts.checked_mul(8)?)?;
        let (len, stream) = root_section.split_first_chunk::<4>()?;
        if safepoint_u32(header, 12)? as usize != bytes.len() - root_section.len()
            || u32::from_le_bytes(*len) as usize != stream.len()
        {
            return None;
        }
        Some(Self {
            entries: entries.as_chunks().0,
            frames: frames.as_chunks().0,
            counts: counts.as_chunks().0,
            stream,
        })
    }

    fn lookup(&self, rel_pc: u32) -> Option<usize> {
        self.entries
            .binary_search_by_key(&rel_pc, |entry| {
                u32::from_le_bytes([entry[0], entry[1], entry[2], entry[3]])
            })
            .ok()
    }

    fn decode(&self, entry_idx: usize) -> Option<SafepointHit<'a>> {
        fn overflow(records: &[[u8; 8]], entry_idx: usize) -> Option<u32> {
            let idx = u32::try_from(entry_idx).ok()?;
            let position = records
                .binary_search_by_key(&idx, |entry| {
                    u32::from_le_bytes([entry[0], entry[1], entry[2], entry[3]])
                })
                .ok()?;
            safepoint_u32(records.get(position)?, 4)
        }
        let entry = self.entries.get(entry_idx)?;
        let start = safepoint_u32(entry, 4)? as usize;
        let frame_word = u16::from_le_bytes([entry[8], entry[9]]);
        let slot_word = u16::from_le_bytes([entry[10], entry[11]]);
        let sentinel = STORE_COMPACT_SAFEPOINTS_V3_SENTINEL;
        let frame_caller_ret_off = match frame_word & sentinel {
            field if field == sentinel => overflow(self.frames, entry_idx)?,
            field => 8 + u32::from(field) * 16,
        };
        let num_slots = match slot_word & sentinel {
            field if field == sentinel => {
                let count = overflow(self.counts, entry_idx)?;
                if count < u32::from(sentinel) {
                    return None;
                }
                count
            }
            field => u32::from(field),
        };
        Some(SafepointHit {
            frame_caller_ret_off,
            slots: compact_safepoint_slots(self.stream, start, num_slots)?,
            live_callee_mask: (slot_word >> 11) as u8,
            pushed_callee_mask: (frame_word >> 11) as u8,
        })
    }
}

/// The registered range belongs to a compiler-produced Store image, whose
/// read-only data precedes the executable code without an unmapped gap.
/// Registration carries no exact rodata length, so also bound the declared
/// table extent by the start of guest code.
unsafe fn mapped_safepoints_v3(range: &RegisteredCodeRange) -> Option<SafepointsV3<'_>> {
    let ptr = range.safepoint_header.cast::<u8>();
    let available = range.code_start.checked_sub(ptr.addr())?;
    if available < STORE_COMPACT_SAFEPOINTS_V3_HEADER_LEN {
        return None;
    }
    let size = u32::from_le(unsafe { ptr.add(16).cast::<u32>().read() }) as usize;
    if !(STORE_COMPACT_SAFEPOINTS_V3_HEADER_LEN..=available.min(MAX_TOTAL_RODATA_BYTES))
        .contains(&size)
    {
        return None;
    }
    SafepointsV3::parse(unsafe { std::slice::from_raw_parts(ptr, size) })
}

fn compact_safepoint_slots(stream: &[u8], start: usize, count: u32) -> Option<SafepointSlots<'_>> {
    let bytes = stream.get(start..)?;
    if count as usize > bytes.len() {
        return None;
    }
    Some(SafepointSlots::Compact {
        bytes,
        remaining: count,
        previous: 0,
    })
}

unsafe fn mapped_legacy_entries<T>(
    range: &RegisteredCodeRange,
    hdr: SafepointHeader,
) -> Option<&[T]> {
    let start = usize::try_from(hdr.entries_rel_off).ok()?;
    let slots = usize::try_from(hdr.slots_rel_off).ok()?;
    let count = hdr.num_entries as usize;
    let end = start.checked_add(count.checked_mul(std::mem::size_of::<T>())?)?;
    if start < std::mem::size_of::<SafepointHeader>()
        || !start.is_multiple_of(std::mem::align_of::<T>())
        || !slots.is_multiple_of(4)
        || end > slots
        || slots > MAX_TOTAL_RODATA_BYTES
    {
        return None;
    }
    let entries = unsafe { range.safepoint_header.cast::<u8>().add(start).cast::<T>() };
    Some(unsafe { std::slice::from_raw_parts(entries, count) })
}

#[inline]
unsafe fn decode_legacy_safepoint_entry(
    range: &RegisteredCodeRange,
    hdr: SafepointHeader,
    entry_idx: usize,
) -> Option<SafepointHit<'_>> {
    let hdr_bytes = range.safepoint_header.cast::<u8>();
    if matches!(
        hdr.encoding,
        STORE_COMPACT_SAFEPOINTS | STORE_COMPACT_SAFEPOINTS_V2
    ) {
        let entries = unsafe { mapped_legacy_entries::<CompactSafepointEntry>(range, hdr)? };
        let e = entries.get(entry_idx)?;
        let start = hdr.slots_rel_off as usize;
        if start.checked_add(4)? > MAX_TOTAL_RODATA_BYTES {
            return None;
        }
        let slots = unsafe { hdr_bytes.add(start) };
        let len = unsafe { slots.cast::<u32>().read() } as usize;
        if (start + 4).checked_add(len)? > MAX_TOTAL_RODATA_BYTES {
            return None;
        }
        let stream = unsafe { std::slice::from_raw_parts(slots.add(4), len) };
        let (frame_words, num_slots, live_callee_mask, pushed_callee_mask) =
            if hdr.encoding == STORE_COMPACT_SAFEPOINTS_V2 {
                (
                    e.frame_words & 0x07ff,
                    e.num_slots & 0x07ff,
                    (e.num_slots >> 11) as u8,
                    (e.frame_words >> 11) as u8,
                )
            } else {
                (e.frame_words, e.num_slots, 0, 0)
            };
        return Some(SafepointHit {
            frame_caller_ret_off: u32::from(frame_words) * 8,
            slots: compact_safepoint_slots(stream, e.first_byte as usize, u32::from(num_slots))?,
            live_callee_mask,
            pushed_callee_mask,
        });
    }
    if !matches!(hdr.encoding, 0 | STORE_WIDE_SAFEPOINTS_V2) {
        return None;
    }
    let entries = unsafe { mapped_legacy_entries::<SafepointEntry>(range, hdr)? };
    let e = entries.get(entry_idx)?;
    let (num_slots, live_callee_mask, pushed_callee_mask) =
        if hdr.encoding == STORE_WIDE_SAFEPOINTS_V2 {
            (
                (e.num_slots & 0x003f_ffff) as usize,
                ((e.num_slots >> 22) & 0x1f) as u8,
                ((e.num_slots >> 27) & 0x1f) as u8,
            )
        } else {
            (e.num_slots as usize, 0, 0)
        };
    let start =
        (hdr.slots_rel_off as usize).checked_add((e.first_slot_idx as usize).checked_mul(4)?)?;
    if start.checked_add(num_slots.checked_mul(4)?)? > MAX_TOTAL_RODATA_BYTES {
        return None;
    }
    let roots =
        unsafe { std::slice::from_raw_parts(hdr_bytes.add(start).cast::<i32>(), num_slots) };
    Some(SafepointHit {
        frame_caller_ret_off: e.frame_caller_ret_off,
        slots: SafepointSlots::Wide(roots.iter()),
        live_callee_mask,
        pushed_callee_mask,
    })
}

#[inline]
fn lookup_safepoint_indexed(
    ranges: &[RegisteredCodeRange],
    ret_pc: usize,
) -> Option<(usize, usize, SafepointHit<'_>)> {
    let idx = ranges.partition_point(|r| r.code_end <= ret_pc);
    let range = ranges.get(idx)?;
    if ret_pc < range.code_start || ret_pc >= range.code_end || range.safepoint_header.is_null() {
        return None;
    }
    let rel_pc = u32::try_from(ret_pc - range.code_start).ok()?;
    let hdr = unsafe { *range.safepoint_header };
    if hdr.num_entries == 0 {
        return None;
    }
    // The registered native module owns these immutable, compiler-produced
    // rodata ranges. No index or slot data is copied into a worker's heap.
    if hdr.encoding == STORE_COMPACT_SAFEPOINTS_V3 {
        let table = unsafe { mapped_safepoints_v3(range)? };
        let entry_idx = table.lookup(rel_pc)?;
        return Some((idx, entry_idx, table.decode(entry_idx)?));
    }
    let entry_idx = match hdr.encoding {
        STORE_COMPACT_SAFEPOINTS | STORE_COMPACT_SAFEPOINTS_V2 => {
            let entries = unsafe { mapped_legacy_entries::<CompactSafepointEntry>(range, hdr)? };
            entries
                .binary_search_by_key(&rel_pc, |e| e.ret_pc_rel)
                .ok()?
        }
        0 | STORE_WIDE_SAFEPOINTS_V2 => {
            let entries = unsafe { mapped_legacy_entries::<SafepointEntry>(range, hdr)? };
            entries
                .binary_search_by_key(&rel_pc, |e| e.ret_pc_rel)
                .ok()?
        }
        _ => return None,
    };
    let hit = unsafe { decode_legacy_safepoint_entry(range, hdr, entry_idx)? };
    Some((idx, entry_idx, hit))
}

#[inline]
fn lookup_safepoint_cached<'a>(
    ranges: &'a [RegisteredCodeRange],
    pc_cache: &mut [SafepointPcCacheEntry; 64],
    ret_pc: usize,
) -> Option<SafepointHit<'a>> {
    if ret_pc != 0 {
        let slot = ((ret_pc >> 2) ^ (ret_pc >> 8)) & 63;
        let ce = pc_cache[slot];
        if ce.ret_pc == ret_pc {
            let range = ranges.get(ce.range_idx as usize)?;
            let entry_idx = ce.entry_idx as usize;
            let hdr = unsafe { *range.safepoint_header };
            if hdr.encoding == STORE_COMPACT_SAFEPOINTS_V3 {
                return unsafe { mapped_safepoints_v3(range)? }.decode(entry_idx);
            }
            return unsafe { decode_legacy_safepoint_entry(range, hdr, entry_idx) };
        }
        let (range_idx, entry_idx, hit) = lookup_safepoint_indexed(ranges, ret_pc)?;
        if let (Ok(range_idx), Ok(entry_idx)) = (u32::try_from(range_idx), u32::try_from(entry_idx))
        {
            pc_cache[slot] = SafepointPcCacheEntry {
                ret_pc,
                range_idx,
                entry_idx,
            };
        }
        return Some(hit);
    }
    None
}

#[cfg(test)]
#[inline]
fn lookup_safepoint(ranges: &[RegisteredCodeRange], ret_pc: usize) -> Option<SafepointHit<'_>> {
    lookup_safepoint_indexed(ranges, ret_pc).map(|(_, _, h)| h)
}

#[cfg(test)]
#[test]
fn mapped_safepoints_preserve_prefixes_escapes_and_wide_frames() {
    use wtime_aot::x64::{
        asm::{Asm, SafepointRecord},
        gc_rt::build_safepoint_table,
    };
    let slots = [-16, 0, 8, 3000, 3021];
    for (store, frame, live_mask, pushed_mask, expected_encoding) in [
        (false, 32, 0u8, 0u8, 0u32),
        (true, 32, 0, 0, 1),
        (true, 524288, 0, 0, 0),
        (true, 32, 0b10101, 0b11011, 2),
        (true, 20000, 0b01011, 0b11111, 3),
    ] {
        let mut asm = Asm::new();
        for (i, n) in [0, 1, 3, 4, 5, 4].into_iter().enumerate() {
            asm.safepoints.push(SafepointRecord {
                code_off: 2 * i as u32,
                frame_caller_ret_off: frame,
                gc_slots: slots[..n].to_vec(),
                ext_slots: slots[..n.min(1)].to_vec(),
                live_callee_mask: live_mask,
                pushed_callee_mask: pushed_mask,
            });
        }
        let table = build_safepoint_table(&[asm], &[16], 0, 16, store).unwrap();
        // Simulate mapped rodata with the alignment guaranteed by the ELF emitter.
        let mut mapped = vec![0u32; table.len().div_ceil(4)];
        for (dst, bytes) in mapped.iter_mut().zip(table.chunks(4)) {
            let mut word = [0; 4];
            word[..bytes.len()].copy_from_slice(bytes);
            *dst = u32::from_le_bytes(word);
        }
        assert_eq!(mapped[1], expected_encoding);
        let ranges = [RegisteredCodeRange {
            code_start: 100,
            code_end: 112,
            safepoint_header: mapped.as_ptr().cast(),
        }];
        for (i, n) in [0, 1, 3, 4, 5, 4].into_iter().enumerate() {
            let pc = 100 + i * 2;
            let hit = lookup_safepoint(&ranges, pc).unwrap();
            assert_eq!(hit.frame_caller_ret_off, frame);
            assert_eq!(hit.live_callee_mask, live_mask);
            assert_eq!(hit.pushed_callee_mask, pushed_mask);
            assert_eq!(hit.slots.collect::<Vec<_>>(), slots[..n]);
            assert!(lookup_safepoint(&ranges, pc + 1).is_none());
        }
        for pc in [99, 112] {
            assert!(lookup_safepoint(&ranges, pc).is_none());
        }
    }
}

#[cfg(test)]
type V3SafepointCase = (u32, usize, u8, u8);

#[cfg(test)]
fn v3_safepoint_fixture() -> (Vec<u8>, Vec<i32>, Vec<V3SafepointCase>) {
    use wtime_aot::x64::{
        asm::{Asm, SafepointRecord},
        gc_rt::build_safepoint_table,
    };

    let slots: Vec<i32> = [-16, 0]
        .into_iter()
        .chain((1..70_000).map(|i| i * 8))
        .collect();
    let cases = vec![
        (20_184, 3, 0b10101, 0b11011),
        (40_008, 2047, 0b00111, 0b10001),
        (16_384, 2046, 0b11111, 0b01010),
        (32_744, slots.len(), 0b10000, 0b01101),
        (u32::MAX, 0, 0b01100, 0b00001),
    ];
    let mut asm = Asm::new();
    for (i, &(frame, count, live, pushed)) in cases.iter().enumerate().rev() {
        asm.safepoints.push(SafepointRecord {
            code_off: 2 * i as u32,
            frame_caller_ret_off: frame,
            gc_slots: slots[..count].to_vec(),
            ext_slots: slots[..count.min(1)].to_vec(),
            live_callee_mask: live,
            pushed_callee_mask: pushed,
        });
    }
    let bytes = build_safepoint_table(&[asm], &[0], 0, 0, true).unwrap();
    (bytes, slots, cases)
}

#[cfg(test)]
#[test]
fn mapped_v3_safepoints_preserve_large_frames_counts_and_masks() {
    let (bytes, slots, cases) = v3_safepoint_fixture();
    assert_eq!(safepoint_u32(&bytes, 4), Some(STORE_COMPACT_SAFEPOINTS_V3));
    let v3 = SafepointsV3::parse(&bytes).unwrap();
    assert_eq!(
        v3.frames
            .iter()
            .map(|record| safepoint_u32(record, 0).unwrap())
            .collect::<Vec<_>>(),
        [1, 2, 4]
    );
    assert_eq!(
        v3.counts
            .iter()
            .map(|record| safepoint_u32(record, 0).unwrap())
            .collect::<Vec<_>>(),
        [1, 3]
    );
    assert_eq!(
        v3.stream.len(),
        slots.len() + 4,
        "all prefixes share one stream and one escape"
    );
    assert_eq!(
        v3.entries[0][8] as u32 | ((v3.entries[0][9] as u32 & 7) << 8),
        (20_184 - 8) / 16
    );
    assert_eq!(
        bytes.len(),
        28 + 12 * cases.len() + 8 * 5 + 4 + v3.stream.len()
    );

    let mut mapped = vec![0u32; bytes.len().div_ceil(4)];
    for (dst, src) in mapped.iter_mut().zip(bytes.chunks(4)) {
        let mut word = [0; 4];
        word[..src.len()].copy_from_slice(src);
        *dst = u32::from_le_bytes(word);
    }
    let code_start = mapped.as_ptr().addr() + bytes.len();
    let ranges = [RegisteredCodeRange {
        code_start,
        code_end: code_start + 2 * cases.len(),
        safepoint_header: mapped.as_ptr().cast(),
    }];
    let mut cache = [SafepointPcCacheEntry {
        ret_pc: 0,
        range_idx: 0,
        entry_idx: 0,
    }; 64];
    for (i, (frame, count, live, pushed)) in cases.into_iter().enumerate() {
        let pc = code_start + 2 * i;
        for _ in 0..2 {
            let hit = lookup_safepoint_cached(&ranges, &mut cache, pc).unwrap();
            assert_eq!(hit.frame_caller_ret_off, frame);
            assert_eq!(hit.live_callee_mask, live);
            assert_eq!(hit.pushed_callee_mask, pushed);
            assert!(hit.slots.eq(slots[..count].iter().copied()));
        }
        assert!(lookup_safepoint(&ranges, pc + 1).is_none());
    }
}

#[cfg(test)]
#[test]
fn v3_safepoints_check_truncation_overflow_records_and_slot_decoding() {
    let (bytes, _, _) = v3_safepoint_fixture();
    let entries_end = 28 + 12 * 5;
    let counts_start = entries_end + 8 * 3;
    let stream_start = counts_start + 8 * 2 + 4;
    for offset in [0, 8, 12, 16, 20, 24, stream_start - 4] {
        let mut malformed = bytes.clone();
        malformed[offset..offset + 4].copy_from_slice(&u32::MAX.to_le_bytes());
        assert!(SafepointsV3::parse(&malformed).is_none(), "offset {offset}");
    }
    for end in [
        0,
        27,
        entries_end - 1,
        counts_start,
        stream_start,
        bytes.len() - 1,
    ] {
        assert!(SafepointsV3::parse(&bytes[..end]).is_none());
    }
    for (offset, value, entry) in [
        (28 + 4, u32::MAX, 0),           // invalid stream offset
        (entries_end, 0, 1),             // missing frame overflow entry
        (counts_start, 0, 1),            // missing slot-count overflow entry
        (counts_start + 4, u32::MAX, 1), // slot count exceeds available stream
        (counts_start + 4, 2046, 1),     // overflow count below sentinel
    ] {
        let mut malformed = bytes.clone();
        malformed[offset..offset + 4].copy_from_slice(&value.to_le_bytes());
        assert!(
            SafepointsV3::parse(&malformed)
                .unwrap()
                .decode(entry)
                .is_none()
        );
    }
    let mut slots = compact_safepoint_slots(&[255, 0], 0, 1).unwrap();
    assert_eq!(slots.next(), None);
    assert_eq!(slots.next(), None);

    let mut stream = vec![255];
    stream.extend_from_slice(&i32::MAX.to_le_bytes());
    stream.push(1);
    let mut slots = compact_safepoint_slots(&stream, 0, 2).unwrap();
    assert_eq!(slots.next(), Some(i32::MAX));
    assert_eq!(slots.next(), None);
    assert_eq!(slots.next(), None);
}

/// Allocates `size_bytes` (8-byte aligned) in the Store's active GC semi-space, triggering GC
/// if necessary and returning `Err(GcHeapOutOfMemory)` on recoverable OOM.
pub(crate) unsafe fn gc_bump_alloc(
    store: &mut StoreInner,
    size_bytes: u64,
) -> std::result::Result<u64, GcHeapOutOfMemory<()>> {
    debug_assert!((size_bytes & 7) == 0 && size_bytes >= 8);
    if store.state.gc_alloc_ptr.saturating_add(size_bytes) > store.state.gc_alloc_limit {
        unsafe { collect_store_gc(store, size_bytes, 0, false)? };
    }
    let ptr = store.state.gc_alloc_ptr;
    store.state.gc_alloc_ptr = ptr + size_bytes;
    Ok(ptr)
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

impl GcRefType for AnyRef {}
impl GcRefType for EqRef {}
impl GcRefType for StructRef {}
impl GcRefType for ArrayRef {}
impl GcRefType for ExternRef {}
impl GcRefType for ExnRef {}

/// A GC reference rooted for the lifetime of the enclosing `RootScope` (or `Store` if created outside a scope).
#[derive(Debug)]
pub struct Rooted<T: GcRefType> {
    pub(crate) store_id: u64,
    pub(crate) slot_idx: u32,
    pub(crate) generation: u32,
    pub(crate) _marker: PhantomData<T>,
}

impl<T: GcRefType> Clone for Rooted<T> {
    fn clone(&self) -> Self {
        *self
    }
}
impl<T: GcRefType> Copy for Rooted<T> {}

struct OwnedRootToken {
    slot_idx: u32,
    generation: u32,
    cleanup: Arc<std::sync::Mutex<Vec<(u32, u32)>>>,
}

impl Drop for OwnedRootToken {
    fn drop(&mut self) {
        self.cleanup
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .push((self.slot_idx, self.generation));
    }
}

/// An owned GC root that stays alive across `RootScope`s until all clones are dropped.
pub struct OwnedRooted<T: GcRefType> {
    pub(crate) store_id: u64,
    token: Arc<OwnedRootToken>,
    pub(crate) _marker: PhantomData<T>,
}

impl<T: GcRefType> Clone for OwnedRooted<T> {
    fn clone(&self) -> Self {
        Self {
            store_id: self.store_id,
            token: Arc::clone(&self.token),
            _marker: PhantomData,
        }
    }
}

impl<T: GcRefType> std::fmt::Debug for OwnedRooted<T> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("OwnedRooted")
            .field("store_id", &self.store_id)
            .field("slot_idx", &self.token.slot_idx)
            .field("generation", &self.token.generation)
            .finish()
    }
}

impl<T: GcRefType> OwnedRooted<T> {
    pub(crate) fn from_abi_word(
        store: &mut StoreInner,
        word: u64,
        is_extern: bool,
        is_exn: bool,
    ) -> Self {
        let (idx, gen_id) = store.gc.alloc_host_root(word, is_extern, is_exn, true);
        Self {
            store_id: store.id,
            token: Arc::new(OwnedRootToken {
                slot_idx: idx,
                generation: gen_id,
                cleanup: Arc::clone(&store.dropped_owned_roots),
            }),
            _marker: PhantomData,
        }
    }

    pub fn to_rooted(&self, mut store: impl AsContextMut) -> Rooted<T> {
        let inner = store.as_store_inner_mut();
        assert_eq!(
            inner.id, self.store_id,
            "OwnedRooted belongs to another Store"
        );
        let val = inner
            .gc
            .read_host_root(self.token.slot_idx, self.token.generation)
            .expect("live OwnedRooted");
        let slot = &inner.gc.host_roots[self.token.slot_idx as usize];
        let (is_ext, is_exn) = (slot.is_extern, slot.is_exn);
        let (idx, gen_id) = inner.gc.alloc_host_root(val, is_ext, is_exn, false);
        Rooted {
            store_id: self.store_id,
            slot_idx: idx,
            generation: gen_id,
            _marker: PhantomData,
        }
    }

    pub fn to_raw(&self, mut store: impl AsContextMut) -> Result<u32> {
        let inner = store.as_store_inner_mut();
        if inner.id != self.store_id {
            return Err(Error::msg("OwnedRooted belongs to another Store"));
        }
        let val = inner
            .gc
            .read_host_root(self.token.slot_idx, self.token.generation)?;
        Ok(inner.gc.abi_word_to_raw_u32(val))
    }
}

/// Trait allowing `Rooted::ref_eq` and `WeakAnyRef::new` to accept both `Rooted<T>` and `OwnedRooted<T>`.
pub trait RootedRef<T: GcRefType> {
    fn root_handle(&self) -> (u64, u32, u32);
}

impl<T: GcRefType> RootedRef<T> for Rooted<T> {
    fn root_handle(&self) -> (u64, u32, u32) {
        (self.store_id, self.slot_idx, self.generation)
    }
}

impl<T: GcRefType> RootedRef<T> for OwnedRooted<T> {
    fn root_handle(&self) -> (u64, u32, u32) {
        (self.store_id, self.token.slot_idx, self.token.generation)
    }
}

impl<T: GcRefType, R: RootedRef<T> + ?Sized> RootedRef<T> for &R {
    fn root_handle(&self) -> (u64, u32, u32) {
        (**self).root_handle()
    }
}

/// Lexically scoped GC root frame: frees all `Rooted<T>` created inside it on `Drop`.
pub struct RootScope<'a, S: AsContextMut> {
    pub(crate) store: &'a mut S,
}

impl<'a, S: AsContextMut> RootScope<'a, S> {
    pub fn new(store: &'a mut S) -> Self {
        store.as_store_inner_mut().gc.push_root_scope();
        Self { store }
    }
}

impl<S: AsContextMut> Drop for RootScope<'_, S> {
    fn drop(&mut self) {
        let inner = self.store.as_store_inner_mut();
        inner.gc.pop_root_scope();
    }
}

impl<S: AsContextMut> AsContext for RootScope<'_, S> {
    type Data = S::Data;
    fn as_context(&self) -> crate::store::StoreContext<'_, Self::Data> {
        self.store.as_context()
    }
    fn as_store_inner(&self) -> &StoreInner {
        self.store.as_store_inner()
    }
}

impl<S: AsContextMut> AsContextMut for RootScope<'_, S> {
    fn as_context_mut(&mut self) -> crate::store::StoreContextMut<'_, Self::Data> {
        self.store.as_context_mut()
    }
    fn as_store_inner_mut(&mut self) -> &mut StoreInner {
        self.store.as_store_inner_mut()
    }
}

impl<T: GcRefType> Rooted<T> {
    pub fn ref_eq(
        store: impl AsContext,
        a: &impl RootedRef<T>,
        b: &impl RootedRef<T>,
    ) -> Result<bool> {
        let inner = store.as_store_inner();
        let (sid_a, idx_a, gen_a) = a.root_handle();
        let (sid_b, idx_b, gen_b) = b.root_handle();
        if sid_a != inner.id || sid_b != inner.id {
            return Err(Error::msg(
                "Rooted::ref_eq called with handle from another Store",
            ));
        }
        let va = inner.gc.read_host_root(idx_a, gen_a)?;
        let vb = inner.gc.read_host_root(idx_b, gen_b)?;
        Ok(va == vb)
    }

    pub fn to_owned_rooted(&self, mut store: impl AsContextMut) -> Result<OwnedRooted<T>> {
        let inner = store.as_store_inner_mut();
        if inner.id != self.store_id {
            return Err(Error::msg("Rooted belongs to another Store"));
        }
        let val = inner.gc.read_host_root(self.slot_idx, self.generation)?;
        let slot = &inner.gc.host_roots[self.slot_idx as usize];
        let (is_ext, is_exn) = (slot.is_extern, slot.is_exn);
        let (idx, gen_id) = inner.gc.alloc_host_root(val, is_ext, is_exn, true);
        Ok(OwnedRooted {
            store_id: self.store_id,
            token: Arc::new(OwnedRootToken {
                slot_idx: idx,
                generation: gen_id,
                cleanup: Arc::clone(&inner.dropped_owned_roots),
            }),
            _marker: PhantomData,
        })
    }

    pub fn to_raw(&self, mut store: impl AsContextMut) -> Result<u32> {
        let inner = store.as_store_inner_mut();
        if inner.id != self.store_id {
            return Err(Error::msg("Rooted belongs to another Store"));
        }
        let val = inner.gc.read_host_root(self.slot_idx, self.generation)?;
        Ok(inner.gc.abi_word_to_raw_u32(val))
    }

    pub(crate) fn read_abi_word(&self, store: &StoreInner) -> Result<u64> {
        if store.id != self.store_id {
            return Err(Error::msg("Rooted belongs to another Store"));
        }
        store.gc.read_host_root(self.slot_idx, self.generation)
    }

    pub(crate) fn from_abi_word(
        store: &mut StoreInner,
        word: u64,
        is_extern: bool,
        is_exn: bool,
    ) -> Self {
        let (idx, gen_id) = store.gc.alloc_host_root(word, is_extern, is_exn, false);
        Self {
            store_id: store.id,
            slot_idx: idx,
            generation: gen_id,
            _marker: PhantomData,
        }
    }
}

// ---- Reference conversions & downcasts ----

impl Rooted<EqRef> {
    pub fn to_anyref(self) -> Rooted<AnyRef> {
        Rooted {
            store_id: self.store_id,
            slot_idx: self.slot_idx,
            generation: self.generation,
            _marker: PhantomData,
        }
    }

    pub fn ty(&self, store: impl AsContext) -> Result<crate::types::HeapType> {
        self.to_anyref().ty(store)
    }

    pub fn matches_ty(
        &self,
        store: impl AsContext,
        expected: &crate::types::HeapType,
    ) -> Result<bool> {
        Ok(self.ty(store)?.matches(expected))
    }

    pub fn as_struct(&self, store: impl AsContext) -> Result<Option<Rooted<StructRef>>> {
        self.to_anyref().as_struct(store)
    }

    pub fn as_array(&self, store: impl AsContext) -> Result<Option<Rooted<ArrayRef>>> {
        self.to_anyref().as_array(store)
    }

    pub fn as_i31(&self, store: impl AsContext) -> Result<Option<I31>> {
        self.to_anyref().as_i31(store)
    }
}

impl Rooted<StructRef> {
    pub fn to_anyref(self) -> Rooted<AnyRef> {
        Rooted {
            store_id: self.store_id,
            slot_idx: self.slot_idx,
            generation: self.generation,
            _marker: PhantomData,
        }
    }

    pub fn to_eqref(self) -> Rooted<EqRef> {
        Rooted {
            store_id: self.store_id,
            slot_idx: self.slot_idx,
            generation: self.generation,
            _marker: PhantomData,
        }
    }

    pub fn ty(&self, store: impl AsContext) -> Result<StructType> {
        let inner = store.as_store_inner();
        let word = self.read_abi_word(inner)?;
        if word == 0 || (word & 1) != 0 {
            return Err(Error::msg("StructRef is null or i31"));
        }
        let hdr = unsafe { *(word as *const u64) };
        if (hdr as u32 & 6) != GC_HDR_KIND_STRUCT {
            return Err(Error::msg("GC object is not a struct"));
        }
        let cid = (hdr as u32) >> 3;
        Ok(StructType::from_canon(Arc::clone(&inner.engine.inner), cid))
    }

    pub fn matches_ty(&self, store: impl AsContext, expected: &StructType) -> Result<bool> {
        Ok(self.ty(store)?.matches(expected))
    }

    pub fn field(&self, mut store: impl AsContextMut, index: usize) -> Result<Val> {
        let inner = store.as_store_inner_mut();
        let word = self.read_abi_word(inner)?;
        if word == 0 || (word & 1) != 0 {
            return Err(Error::msg("StructRef is null or i31"));
        }
        let hdr = unsafe { *(word as *const u64) };
        let cid = (hdr as u32) >> 3;
        let (offset, storage) = {
            let CanonComposite::Struct { fields, .. } = &inner.ensure_type_info(cid).composite
            else {
                return Err(Error::msg("GC object is not a struct"));
            };
            let f = fields
                .get(index)
                .ok_or_else(|| Error::msg("struct field index out of bounds"))?;
            (f.offset, f.storage)
        };
        unsafe { read_gc_storage(inner, (word + u64::from(offset)) as *const u8, storage) }
    }

    pub fn set_field(&self, mut store: impl AsContextMut, index: usize, val: Val) -> Result<()> {
        let inner = store.as_store_inner_mut();
        let word = self.read_abi_word(inner)?;
        if word == 0 || (word & 1) != 0 {
            return Err(Error::msg("StructRef is null or i31"));
        }
        let hdr = unsafe { *(word as *const u64) };
        let cid = (hdr as u32) >> 3;
        let (offset, storage, mutable) = {
            let CanonComposite::Struct { fields, .. } = &inner.ensure_type_info(cid).composite
            else {
                return Err(Error::msg("GC object is not a struct"));
            };
            let f = fields
                .get(index)
                .ok_or_else(|| Error::msg("struct field index out of bounds"))?;
            (f.offset, f.storage, f.mutable)
        };
        if !mutable {
            return Err(Error::msg("cannot mutate immutable struct field"));
        }
        unsafe {
            write_gc_storage(
                inner,
                word,
                (word + u64::from(offset)) as *mut u8,
                storage,
                &val,
            )
        }
    }
}

impl Rooted<ArrayRef> {
    pub fn to_anyref(self) -> Rooted<AnyRef> {
        Rooted {
            store_id: self.store_id,
            slot_idx: self.slot_idx,
            generation: self.generation,
            _marker: PhantomData,
        }
    }

    pub fn to_eqref(self) -> Rooted<EqRef> {
        Rooted {
            store_id: self.store_id,
            slot_idx: self.slot_idx,
            generation: self.generation,
            _marker: PhantomData,
        }
    }

    pub fn ty(&self, store: impl AsContext) -> Result<ArrayType> {
        let inner = store.as_store_inner();
        let word = self.read_abi_word(inner)?;
        let hdr = unsafe { *(word as *const u64) };
        if (hdr as u32 & 6) != GC_HDR_KIND_ARRAY {
            return Err(Error::msg("GC object is not an array"));
        }
        let cid = (hdr as u32) >> 3;
        Ok(ArrayType::from_canon(Arc::clone(&inner.engine.inner), cid))
    }

    pub fn matches_ty(&self, store: impl AsContext, expected: &ArrayType) -> Result<bool> {
        Ok(self.ty(store)?.matches(expected))
    }

    pub fn elems(&self, mut store: impl AsContextMut) -> Result<std::vec::IntoIter<Val>> {
        let inner = store.as_store_inner_mut();
        let word = self.read_abi_word(inner)?;
        let len = unsafe { *((word + 4) as *const u32) };
        let hdr = unsafe { *(word as *const u64) };
        let cid = (hdr as u32) >> 3;
        let CanonComposite::Array { elem, .. } = &inner.ensure_type_info(cid).composite else {
            return Err(Error::msg("GC object is not an array"));
        };
        let elem = *elem;
        let elem_sz = u64::from(elem.byte_size());
        let mut out = Vec::with_capacity(len as usize);
        for i in 0..len {
            let off = 8u64 + u64::from(i) * elem_sz;
            out.push(unsafe { read_gc_storage(inner, (word + off) as *const u8, elem)? });
        }
        Ok(out.into_iter())
    }

    pub fn len(&self, store: impl AsContext) -> Result<u32> {
        let inner = store.as_store_inner();
        let word = self.read_abi_word(inner)?;
        Ok(unsafe { *((word + 4) as *const u32) })
    }

    pub fn is_empty(&self, store: impl AsContext) -> Result<bool> {
        Ok(self.len(store)? == 0)
    }

    pub fn get(&self, mut store: impl AsContextMut, index: u32) -> Result<Val> {
        let inner = store.as_store_inner_mut();
        let word = self.read_abi_word(inner)?;
        let len = unsafe { *((word + 4) as *const u32) };
        if index >= len {
            return Err(Trap::ArrayOutOfBounds.into());
        }
        let hdr = unsafe { *(word as *const u64) };
        let cid = (hdr as u32) >> 3;
        let CanonComposite::Array { elem, .. } = &inner.ensure_type_info(cid).composite else {
            return Err(Error::msg("GC object is not an array"));
        };
        let elem = *elem;
        let off = 8u64 + u64::from(index) * u64::from(elem.byte_size());
        unsafe { read_gc_storage(inner, (word + off) as *const u8, elem) }
    }

    pub fn set(&self, mut store: impl AsContextMut, index: u32, val: Val) -> Result<()> {
        let inner = store.as_store_inner_mut();
        let word = self.read_abi_word(inner)?;
        let len = unsafe { *((word + 4) as *const u32) };
        if index >= len {
            return Err(Trap::ArrayOutOfBounds.into());
        }
        let hdr = unsafe { *(word as *const u64) };
        let cid = (hdr as u32) >> 3;
        let CanonComposite::Array { elem, mutable, .. } = &inner.ensure_type_info(cid).composite
        else {
            return Err(Error::msg("GC object is not an array"));
        };
        let (elem, mutable) = (*elem, *mutable);
        if !mutable {
            return Err(Error::msg("cannot mutate immutable array element"));
        }
        let off = 8u64 + u64::from(index) * u64::from(elem.byte_size());
        unsafe { write_gc_storage(inner, word, (word + off) as *mut u8, elem, &val) }
    }

    /// Bulk-copies `[start..start + dst.len()]` of an `i8`-packed GC array into `dst`.
    pub fn copy_i8_range_to_slice(
        &self,
        mut store: impl AsContextMut,
        start: u32,
        dst: &mut [u8],
    ) -> Result<()> {
        let inner = store.as_store_inner_mut();
        let word = self.read_abi_word(inner)?;
        let hdr = unsafe { *(word as *const u64) };
        let cid = (hdr as u32) >> 3;
        let is_i8 = matches!(
            &inner.ensure_type_info(cid).composite,
            CanonComposite::Array {
                elem: GcStorageKind::I8,
                ..
            }
        );
        if !is_i8 {
            return Err(Error::msg("copy_i8_range_to_slice requires an i8 array"));
        }
        let len = unsafe { *((word + 4) as *const u32) } as usize;
        let start = start as usize;
        let end = start
            .checked_add(dst.len())
            .filter(|&e| e <= len)
            .ok_or(Trap::ArrayOutOfBounds)?;
        let _ = end;
        if !dst.is_empty() {
            unsafe {
                std::ptr::copy_nonoverlapping(
                    (word + 8 + start as u64) as *const u8,
                    dst.as_mut_ptr(),
                    dst.len(),
                );
            }
        }
        Ok(())
    }

    /// Bulk-copies all bytes of an `i8`-packed GC array directly into `dst` (zero per-element overhead!).
    pub fn copy_to_i8_slice(&self, mut store: impl AsContextMut, dst: &mut [u8]) -> Result<()> {
        let inner = store.as_store_inner_mut();
        let word = self.read_abi_word(inner)?;
        let hdr = unsafe { *(word as *const u64) };
        let cid = (hdr as u32) >> 3;
        let is_i8 = matches!(
            &inner.ensure_type_info(cid).composite,
            CanonComposite::Array {
                elem: GcStorageKind::I8,
                ..
            }
        );
        if !is_i8 {
            return Err(Error::msg("copy_to_i8_slice requires an i8 array"));
        }
        let len = unsafe { *((word + 4) as *const u32) } as usize;
        if dst.len() != len {
            return Err(Trap::ArrayOutOfBounds.into());
        }
        if len > 0 {
            unsafe {
                std::ptr::copy_nonoverlapping((word + 8) as *const u8, dst.as_mut_ptr(), len);
            }
        }
        Ok(())
    }

    /// Reads the packed code units of an `i16` array without copying.
    ///
    /// The temporary slice is valid only inside `read`. An exclusive Store
    /// borrow prevents guest execution, mutation, and moving collection.
    pub fn with_i16_slice<T>(
        &self,
        mut store: impl AsContextMut,
        read: impl FnOnce(&[u16]) -> T,
    ) -> Result<T> {
        let inner = store.as_store_inner_mut();
        let word = self.read_abi_word(inner)?;
        let hdr = unsafe { *(word as *const u64) };
        let cid = (hdr as u32) >> 3;
        let is_i16 = matches!(
            &inner.ensure_type_info(cid).composite,
            CanonComposite::Array {
                elem: GcStorageKind::I16,
                ..
            }
        );
        if !is_i16 {
            return Err(Error::msg("with_i16_slice requires an i16 array"));
        }
        let len = unsafe { *((word + 4) as *const u32) } as usize;
        if len > (isize::MAX as usize) / size_of::<u16>() {
            return Err(Error::msg("i16 array exceeds the maximum slice size"));
        }
        // SAFETY: The Store owns this checked, rooted i16 array. The aligned
        // eight-byte header is followed by `len` initialized packed elements.
        // The exclusive Store borrow stays alive until `read` returns and the
        // callback's output lifetime is independent of that of the slice.
        let units = unsafe { std::slice::from_raw_parts((word + 8) as *const u16, len) };
        Ok(read(units))
    }

    /// Bulk-copies all UTF-16 code units of an `i16`-packed GC array directly into `dst`.
    pub fn copy_to_i16_slice(&self, store: impl AsContextMut, dst: &mut [u16]) -> Result<()> {
        self.with_i16_slice(store, |units| {
            if dst.len() != units.len() {
                return Err(Trap::ArrayOutOfBounds.into());
            }
            dst.copy_from_slice(units);
            Ok(())
        })?
    }
}

impl Rooted<AnyRef> {
    pub fn ty(&self, store: impl AsContext) -> Result<crate::types::HeapType> {
        let inner = store.as_store_inner();
        let word = self.read_abi_word(inner)?;
        if word == 0 {
            return Ok(crate::types::HeapType::None);
        }
        if (word & 1) != 0 {
            return Ok(crate::types::HeapType::I31);
        }
        let hdr = unsafe { *(word as *const u64) };
        let kind = hdr as u32 & 6;
        let cid = (hdr as u32) >> 3;
        match kind {
            GC_HDR_KIND_STRUCT => Ok(crate::types::HeapType::ConcreteStruct(
                StructType::from_canon(Arc::clone(&inner.engine.inner), cid),
            )),
            GC_HDR_KIND_ARRAY => Ok(crate::types::HeapType::ConcreteArray(
                ArrayType::from_canon(Arc::clone(&inner.engine.inner), cid),
            )),
            _ => Ok(crate::types::HeapType::Any),
        }
    }

    pub fn matches_ty(
        &self,
        store: impl AsContext,
        expected: &crate::types::HeapType,
    ) -> Result<bool> {
        Ok(self.ty(store)?.matches(expected))
    }

    pub fn as_i31(&self, store: impl AsContext) -> Result<Option<I31>> {
        let inner = store.as_store_inner();
        let word = self.read_abi_word(inner)?;
        Ok(I31::from_abi_word(word))
    }

    pub fn as_eqref(&self, store: impl AsContext) -> Result<Option<Rooted<EqRef>>> {
        let inner = store.as_store_inner();
        let word = self.read_abi_word(inner)?;
        if word == 0 {
            return Ok(None);
        }
        if (word & 1) != 0 {
            return Ok(Some(Rooted {
                store_id: self.store_id,
                slot_idx: self.slot_idx,
                generation: self.generation,
                _marker: PhantomData,
            }));
        }
        let hdr = unsafe { *(word as *const u64) };
        if (hdr as u32 & 6) == GC_HDR_KIND_INTERNAL_EXTERN {
            Ok(None)
        } else {
            Ok(Some(Rooted {
                store_id: self.store_id,
                slot_idx: self.slot_idx,
                generation: self.generation,
                _marker: PhantomData,
            }))
        }
    }

    pub fn as_struct(&self, store: impl AsContext) -> Result<Option<Rooted<StructRef>>> {
        let inner = store.as_store_inner();
        let word = self.read_abi_word(inner)?;
        if word == 0 || (word & 1) != 0 {
            return Ok(None);
        }
        let hdr = unsafe { *(word as *const u64) };
        if (hdr as u32 & 6) == GC_HDR_KIND_STRUCT {
            Ok(Some(Rooted {
                store_id: self.store_id,
                slot_idx: self.slot_idx,
                generation: self.generation,
                _marker: PhantomData,
            }))
        } else {
            Ok(None)
        }
    }

    pub fn as_array(&self, store: impl AsContext) -> Result<Option<Rooted<ArrayRef>>> {
        let inner = store.as_store_inner();
        let word = self.read_abi_word(inner)?;
        if word == 0 || (word & 1) != 0 {
            return Ok(None);
        }
        let hdr = unsafe { *(word as *const u64) };
        if (hdr as u32 & 6) == GC_HDR_KIND_ARRAY {
            Ok(Some(Rooted {
                store_id: self.store_id,
                slot_idx: self.slot_idx,
                generation: self.generation,
                _marker: PhantomData,
            }))
        } else {
            Ok(None)
        }
    }
}

impl AnyRef {
    pub fn from_i31(mut store: impl AsContextMut, val: I31) -> Rooted<AnyRef> {
        let inner = store.as_store_inner_mut();
        Rooted::from_abi_word(inner, val.to_abi_word(), false, false)
    }

    pub fn convert_extern(
        mut store: impl AsContextMut,
        extern_ref: Rooted<ExternRef>,
    ) -> Result<Rooted<AnyRef>> {
        let inner = store.as_store_inner_mut();
        let word = extern_ref.read_abi_word(inner)?;
        if word == 0 {
            return Err(Error::msg(
                "null externref cannot be converted to non-null anyref",
            ));
        }
        if (word & 0xffff_ffff_0000_0000) == GC_EXT_I31_TAG_HI {
            return Ok(Rooted::from_abi_word(
                inner,
                word & 0xffff_ffff,
                false,
                false,
            ));
        }
        if inner.gc.is_in_gc_arena(word) {
            return Ok(Rooted::from_abi_word(inner, word, false, false));
        }
        // Box host externref into a 16-byte `InternalExternBox` on the GC heap!
        let box_ptr = unsafe { gc_bump_alloc(inner, 16) }.map_err(Error::from)?;
        // Re-read `extern_ref` in case `gc_bump_alloc` collected (host externref word doesn't move,
        // and its slot stays marked live because `extern_ref` is rooted in `host_roots`).
        let word = extern_ref.read_abi_word(inner)?;
        unsafe {
            *(box_ptr as *mut u64) = u64::from(GC_HDR_KIND_INTERNAL_EXTERN);
            *((box_ptr + 8) as *mut u64) = word;
        }
        Ok(Rooted::from_abi_word(inner, box_ptr, false, false))
    }
}

impl ExternRef {
    pub fn new<T: Any + Send + Sync + 'static>(
        mut store: impl AsContextMut,
        data: T,
    ) -> Result<Rooted<ExternRef>> {
        let inner = store.as_store_inner_mut();
        let word = inner.gc.alloc_extern_data(Box::new(data));
        Ok(Rooted::from_abi_word(inner, word, true, false))
    }

    pub fn convert_any(
        mut store: impl AsContextMut,
        any_ref: Rooted<AnyRef>,
    ) -> Result<Rooted<ExternRef>> {
        let inner = store.as_store_inner_mut();
        let word = any_ref.read_abi_word(inner)?;
        let ext_word = if word == 0 {
            0
        } else if (word & 1) != 0 {
            GC_EXT_I31_TAG_HI | (word & 0xffff_ffff)
        } else {
            let hdr = unsafe { *(word as *const u64) };
            if (hdr as u32 & 6) == GC_HDR_KIND_INTERNAL_EXTERN {
                unsafe { *((word + 8) as *const u64) }
            } else {
                word
            }
        };
        Ok(Rooted::from_abi_word(inner, ext_word, true, false))
    }
}

impl Rooted<ExternRef> {
    /// Returns a reference to the host payload stored inside this `ExternRef`.
    pub fn data<'a, T: 'static>(
        &self,
        store: impl Into<crate::store::StoreContext<'a, T>>,
    ) -> Result<Option<&'a (dyn Any + Send + Sync)>> {
        let ctx: crate::store::StoreContext<'a, T> = store.into();
        let word = self.read_abi_word(ctx.inner)?;
        Ok(ctx.inner.gc.get_extern_data(word))
    }
}

/// Pre-validated struct allocator (`StructRefPre`).
#[derive(Clone, Debug)]
pub struct StructRefPre {
    pub(crate) ty: StructType,
    fields: Arc<[(u32, GcStorageKind)]>,
    total_bytes: u32,
}

impl StructRefPre {
    pub fn new(_store: impl AsContext, ty: StructType) -> Self {
        let (fields, total_bytes) = {
            let registry = ty.engine.types.read().unwrap_or_else(|e| e.into_inner());
            let CanonComposite::Struct {
                fields,
                total_bytes,
                ..
            } = &registry.infos[ty.canon_id as usize].composite
            else {
                unreachable!("StructType refers to a canonical struct");
            };
            (
                fields
                    .iter()
                    .map(|field| (field.offset, field.storage))
                    .collect(),
                *total_bytes,
            )
        };
        Self {
            ty,
            fields,
            total_bytes,
        }
    }
}

impl StructRef {
    pub fn new(
        mut store: impl AsContextMut,
        pre: &StructRefPre,
        fields: &[Val],
    ) -> Result<Rooted<StructRef>> {
        let inner = store.as_store_inner_mut();
        if inner.engine.inner.id != pre.ty.engine.id {
            return Err(Error::msg("StructRefPre belongs to another Engine"));
        }
        if fields.len() != pre.fields.len() {
            return Err(Error::msg("StructRef::new field count mismatch"));
        }
        let cid = pre.ty.canon_id;
        // A prevalidated layout may come from another Store on this Engine.
        inner.ensure_type_info(cid);
        let ptr =
            unsafe { gc_bump_alloc(inner, u64::from(pre.total_bytes)) }.map_err(Error::from)?;
        let hdr = u64::from((cid << 3) | GC_HDR_KIND_STRUCT);
        unsafe {
            std::ptr::write_bytes(ptr as *mut u8, 0, pre.total_bytes as usize);
            *(ptr as *mut u64) = hdr;
        }
        // Values are already rooted. Read the fields after allocation so a
        // collection during allocation can move references safely.
        for (&(off, sk), val) in pre.fields.iter().zip(fields) {
            unsafe { write_gc_storage(inner, ptr, (ptr + u64::from(off)) as *mut u8, sk, val)? };
        }
        Ok(Rooted::from_abi_word(inner, ptr, false, false))
    }
}

/// Pre-validated array allocator (`ArrayRefPre`).
#[derive(Clone, Debug)]
pub struct ArrayRefPre {
    pub(crate) ty: ArrayType,
}

impl ArrayRefPre {
    pub fn new(_store: impl AsContext, ty: ArrayType) -> Self {
        Self { ty }
    }
}

impl ArrayRef {
    pub fn new(
        mut store: impl AsContextMut,
        pre: &ArrayRefPre,
        init: &Val,
        len: u32,
    ) -> Result<Rooted<ArrayRef>> {
        let inner = store.as_store_inner_mut();
        let cid = pre.ty.canon_id;
        let elem = {
            let CanonComposite::Array { elem, .. } = &inner.ensure_type_info(cid).composite else {
                return Err(Error::msg("ArrayRefPre is not an array type"));
            };
            *elem
        };
        let elem_sz = u64::from(elem.byte_size());
        let data_bytes = u64::from(len)
            .checked_mul(elem_sz)
            .ok_or_else(|| Error::from(GcHeapOutOfMemory::new((), u64::MAX)))?;
        let total_bytes = 8u64
            .checked_add(data_bytes)
            .and_then(|v| v.checked_add(7))
            .map(|v| v & !7)
            .ok_or_else(|| Error::from(GcHeapOutOfMemory::new((), u64::MAX)))?;

        let ptr = unsafe { gc_bump_alloc(inner, total_bytes) }.map_err(Error::from)?;
        let hdr_u32 = (cid << 3) | GC_HDR_KIND_ARRAY;
        unsafe {
            *(ptr as *mut u32) = hdr_u32;
            *((ptr + 4) as *mut u32) = len;
        }
        if len > 0 {
            // Fast path for zero-filled byte/scalar arrays.
            if matches!(
                init,
                Val::I32(0)
                    | Val::I64(0)
                    | Val::AnyRef(None)
                    | Val::ExternRef(None)
                    | Val::FuncRef(None)
            ) {
                let data_start = ptr + 8;
                // Zero any bytes overlapping the current partial page OR this semi-space's
                // warm-reuse dirty watermark; pages strictly beyond both are freshly committed /
                // discarded anonymous memory guaranteed OS-zeroed (avoiding faulting
                // multi-GiB zero arrays while remaining sound across warm semi-space reuse).
                let active_dirty_addr = (inner.gc.nursery_start() + inner.gc.nursery_dirty) as u64;
                let first_page_end = page_extent(data_start as usize) as u64;
                let must_zero_end = first_page_end
                    .max(active_dirty_addr)
                    .min(data_start + data_bytes);
                let zero_len = must_zero_end.saturating_sub(data_start);
                if zero_len > 0 {
                    unsafe {
                        std::ptr::write_bytes(data_start as *mut u8, 0, zero_len as usize);
                    }
                }
            } else {
                for i in 0..len {
                    let off = 8u64 + u64::from(i) * elem_sz;
                    unsafe { write_gc_storage(inner, ptr, (ptr + off) as *mut u8, elem, init)? };
                }
            }
        }
        Ok(Rooted::from_abi_word(inner, ptr, false, false))
    }

    /// Allocates a GC array initialized with the given slice of element values.
    pub fn new_fixed(
        mut store: impl AsContextMut,
        pre: &ArrayRefPre,
        elems: &[Val],
    ) -> Result<Rooted<ArrayRef>> {
        let len = u32::try_from(elems.len())
            .map_err(|_| Error::from(GcHeapOutOfMemory::new((), elems.len() as u64)))?;
        let inner = store.as_store_inner_mut();
        let cid = pre.ty.canon_id;
        let elem = {
            let CanonComposite::Array { elem, .. } = &inner.ensure_type_info(cid).composite else {
                return Err(Error::msg("ArrayRefPre is not an array type"));
            };
            *elem
        };
        let elem_sz = u64::from(elem.byte_size());
        let data_bytes = u64::from(len)
            .checked_mul(elem_sz)
            .ok_or_else(|| Error::from(GcHeapOutOfMemory::new((), u64::MAX)))?;
        let total_bytes = 8u64
            .checked_add(data_bytes)
            .and_then(|v| v.checked_add(7))
            .map(|v| v & !7)
            .ok_or_else(|| Error::from(GcHeapOutOfMemory::new((), u64::MAX)))?;

        let ptr = unsafe { gc_bump_alloc(inner, total_bytes) }.map_err(Error::from)?;
        let hdr_u32 = (cid << 3) | GC_HDR_KIND_ARRAY;
        unsafe {
            *(ptr as *mut u32) = hdr_u32;
            *((ptr + 4) as *mut u32) = len;
        }
        for (i, val) in elems.iter().enumerate() {
            let off = 8u64 + (i as u64) * elem_sz;
            unsafe { write_gc_storage(inner, ptr, (ptr + off) as *mut u8, elem, val)? };
        }
        Ok(Rooted::from_abi_word(inner, ptr, false, false))
    }

    /// Allocates an `i8`-packed GC array initialized directly from `bytes` via bulk `memcpy`.
    pub fn new_from_i8_slice(
        store: impl AsContextMut,
        pre: &ArrayRefPre,
        bytes: &[u8],
    ) -> Result<Rooted<ArrayRef>> {
        let len = u32::try_from(bytes.len())
            .map_err(|_| Error::from(GcHeapOutOfMemory::new((), bytes.len() as u64)))?;
        Self::new_i8_slice_with_extent(store, pre, bytes, len)
    }

    /// Copies `bytes` into a fresh packed GC array, padding its length up to
    /// a multiple of eight with zeros. The caller retains the logical length.
    pub fn new_from_i8_slice_padded(
        store: impl AsContextMut,
        pre: &ArrayRefPre,
        bytes: &[u8],
    ) -> Result<Rooted<ArrayRef>> {
        let len = (bytes.len() as u64)
            .checked_add(7)
            .map(|len| len & !7)
            .and_then(|len| u32::try_from(len).ok())
            .ok_or_else(|| {
                Error::from(GcHeapOutOfMemory::new(
                    (),
                    (bytes.len() as u64).saturating_add(7),
                ))
            })?;
        Self::new_i8_slice_with_extent(store, pre, bytes, len)
    }

    fn new_i8_slice_with_extent(
        mut store: impl AsContextMut,
        pre: &ArrayRefPre,
        bytes: &[u8],
        len: u32,
    ) -> Result<Rooted<ArrayRef>> {
        let inner = store.as_store_inner_mut();
        let cid = pre.ty.canon_id;
        let is_i8 = matches!(
            &inner.ensure_type_info(cid).composite,
            CanonComposite::Array {
                elem: GcStorageKind::I8,
                ..
            }
        );
        if !is_i8 {
            return Err(Error::msg("new_from_i8_slice requires an i8 array type"));
        }
        let total_bytes = (8u64 + u64::from(len) + 7) & !7;
        let ptr = unsafe { gc_bump_alloc(inner, total_bytes) }.map_err(Error::from)?;
        let hdr_u32 = (cid << 3) | GC_HDR_KIND_ARRAY;
        unsafe {
            *(ptr as *mut u32) = hdr_u32;
            *((ptr + 4) as *mut u32) = len;
            if !bytes.is_empty() {
                std::ptr::copy_nonoverlapping(bytes.as_ptr(), (ptr + 8) as *mut u8, bytes.len());
            }
            let padding = len as usize - bytes.len();
            if padding != 0 {
                std::ptr::write_bytes((ptr + 8 + bytes.len() as u64) as *mut u8, 0, padding);
            }
        }
        Ok(Rooted::from_abi_word(inner, ptr, false, false))
    }

    /// Allocates an `i16`-packed GC array initialized directly from UTF-16 `units` via bulk `memcpy`.
    pub fn new_from_i16_slice(
        mut store: impl AsContextMut,
        pre: &ArrayRefPre,
        units: &[u16],
    ) -> Result<Rooted<ArrayRef>> {
        let len = u32::try_from(units.len())
            .map_err(|_| Error::from(GcHeapOutOfMemory::new((), units.len() as u64 * 2)))?;
        let inner = store.as_store_inner_mut();
        let cid = pre.ty.canon_id;
        let is_i16 = matches!(
            &inner.ensure_type_info(cid).composite,
            CanonComposite::Array {
                elem: GcStorageKind::I16,
                ..
            }
        );
        if !is_i16 {
            return Err(Error::msg("new_from_i16_slice requires an i16 array type"));
        }
        let data_bytes = u64::from(len) * 2;
        let total_bytes = (8u64 + data_bytes + 7) & !7;
        let ptr = unsafe { gc_bump_alloc(inner, total_bytes) }.map_err(Error::from)?;
        let hdr_u32 = (cid << 3) | GC_HDR_KIND_ARRAY;
        unsafe {
            *(ptr as *mut u32) = hdr_u32;
            *((ptr + 4) as *mut u32) = len;
            if !units.is_empty() {
                std::ptr::copy_nonoverlapping(
                    units.as_ptr().cast::<u8>(),
                    (ptr + 8) as *mut u8,
                    data_bytes as usize,
                );
            }
        }
        Ok(Rooted::from_abi_word(inner, ptr, false, false))
    }
}

/// Pre-validated exception allocator (`ExnRefPre`).
#[derive(Clone, Debug)]
pub struct ExnRefPre {
    pub(crate) ty: ExnType,
}

impl ExnRefPre {
    pub fn new(_store: impl AsContext, ty: ExnType) -> Self {
        Self { ty }
    }
}

impl ExnRef {
    pub fn new(
        mut store: impl AsContextMut,
        pre: &ExnRefPre,
        tag: &crate::instance::Tag,
        fields: &[Val],
    ) -> Result<Rooted<ExnRef>> {
        let inner = store.as_store_inner_mut();
        if tag.store_id != inner.id {
            return Err(Error::msg("ExnRef::new tag belongs to another Store"));
        }
        let param_tys: Vec<ValType> = pre.ty.tag_type().params().collect();
        if fields.len() != param_tys.len() {
            return Err(Error::msg("ExnRef::new field count mismatch"));
        }
        let tag_info = inner
            .tags
            .get(tag.index)
            .ok_or_else(|| Error::msg("invalid tag handle"))?
            .clone();
        let rec_size = tag_info.rec_size.max(8) as usize;
        let layout = std::alloc::Layout::from_size_align(rec_size, 16)
            .map_err(|_| Error::msg("invalid exception layout"))?;
        let ptr = unsafe { std::alloc::alloc_zeroed(layout) };
        if ptr.is_null() {
            return Err(Error::msg("exception allocation failed"));
        }
        unsafe {
            *(ptr as *mut u32) = tag_info.global_tag_id;
        }
        let mut traced_fields = Vec::new();
        for ((&(ty_code, foff, ref_kind), val), _vt) in tag_info
            .fields
            .iter()
            .zip(fields.iter())
            .zip(param_tys.iter())
        {
            if ref_kind == 1 || ref_kind == 2 {
                traced_fields.push((foff, ref_kind == 2));
            }
            let dst = unsafe { ptr.offset(foff as isize) };
            let raw_word = val.to_abi_word(inner)?;
            unsafe {
                match ty_code {
                    wtime_aot::x64::store_rt::TY_I32 | wtime_aot::x64::store_rt::TY_F32 => {
                        *(dst as *mut u32) = raw_word as u32;
                    }
                    wtime_aot::x64::store_rt::TY_I64 | wtime_aot::x64::store_rt::TY_F64 => {
                        *(dst as *mut u64) = raw_word;
                    }
                    wtime_aot::x64::store_rt::TY_V128 => {
                        let v128 = match val {
                            Val::V128(v) => *v,
                            _ => return Err(Error::msg("expected V128 exception payload")),
                        };
                        *(dst as *mut u128) = v128;
                    }
                    _ => return Err(Error::msg("invalid exception field type code")),
                }
            }
        }
        let has_traced = !traced_fields.is_empty();
        let obj_idx = inner.gc.exn_objects.len();
        inner.gc.exn_by_ptr.insert(ptr as usize, obj_idx);
        inner.gc.exn_objects.push(StoreExnBox {
            ptr,
            layout,
            global_tag_id: tag_info.global_tag_id,
            traced_fields,
        });
        if has_traced {
            inner.gc.exn_objects_may_have_young = true;
        }
        Ok(Rooted::from_abi_word(inner, ptr as u64, false, true))
    }
}

impl Rooted<ExnRef> {
    pub fn tag(&self, store: impl AsContext) -> Result<crate::instance::Tag> {
        let inner = store.as_store_inner();
        let ptr = self.read_abi_word(inner)? as usize;
        let &obj_idx = inner
            .gc
            .exn_by_ptr
            .get(&ptr)
            .ok_or_else(|| Error::msg("unknown ExnRef pointer"))?;
        let gid = inner.gc.exn_objects[obj_idx].global_tag_id;
        let tag_idx = inner
            .tags
            .iter()
            .position(|t| t.global_tag_id == gid)
            .ok_or_else(|| Error::msg("ExnRef tag not found in Store"))?;
        Ok(crate::instance::Tag {
            store_id: inner.id,
            index: tag_idx,
        })
    }

    pub fn field(&self, mut store: impl AsContextMut, index: usize) -> Result<Val> {
        let inner = store.as_store_inner_mut();
        let ptr = self.read_abi_word(inner)? as *const u8;
        let &obj_idx = inner
            .gc
            .exn_by_ptr
            .get(&(ptr as usize))
            .ok_or_else(|| Error::msg("unknown ExnRef pointer"))?;
        let gid = inner.gc.exn_objects[obj_idx].global_tag_id;
        let tag_info = inner
            .tags
            .iter()
            .find(|t| t.global_tag_id == gid)
            .ok_or_else(|| Error::msg("ExnRef tag not found"))?
            .clone();
        let &(ty_code, foff, ref_kind) = tag_info
            .fields
            .get(index)
            .ok_or_else(|| Error::msg("ExnRef field index out of bounds"))?;
        let src = unsafe { ptr.offset(foff as isize) };
        let vt = tag_info.param_types.get(index).cloned();
        unsafe {
            match (ty_code, ref_kind, vt) {
                (wtime_aot::x64::store_rt::TY_I32, _, _) => Ok(Val::I32(*(src as *const i32))),
                (wtime_aot::x64::store_rt::TY_F32, _, _) => Ok(Val::F32(*(src as *const u32))),
                (wtime_aot::x64::store_rt::TY_F64, _, _) => Ok(Val::F64(*(src as *const u64))),
                (wtime_aot::x64::store_rt::TY_V128, _, _) => Ok(Val::V128(*(src as *const u128))),
                (_, 1, _) => {
                    let w = *(src as *const u64);
                    Ok(Val::AnyRef(if w == 0 {
                        None
                    } else {
                        Some(Rooted::from_abi_word(inner, w, false, false))
                    }))
                }
                (_, 2, _) => {
                    let w = *(src as *const u64);
                    Ok(Val::ExternRef(if w == 0 {
                        None
                    } else {
                        Some(Rooted::from_abi_word(inner, w, true, false))
                    }))
                }
                _ => Ok(Val::I64(*(src as *const i64))),
            }
        }
    }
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

impl WeakAnyRef {
    pub fn new<O: GcRefType, T: GcRefType>(
        mut store: impl AsContextMut,
        owner: &impl RootedRef<O>,
        target: &impl RootedRef<T>,
    ) -> Result<Self> {
        let inner = store.as_store_inner_mut();
        let (sid_o, idx_o, gen_o) = owner.root_handle();
        let (sid_t, idx_t, gen_t) = target.root_handle();
        if sid_o != inner.id || sid_t != inner.id {
            return Err(Error::msg(
                "WeakAnyRef::new operand belongs to another Store",
            ));
        }
        let owner_w = inner.gc.read_host_root(idx_o, gen_o)?;
        let target_w = inner.gc.read_host_root(idx_t, gen_t)?;
        if !inner.gc.is_valid_active_heap_ptr(owner_w, &inner.state)
            || !inner.gc.is_valid_active_heap_ptr(target_w, &inner.state)
        {
            return Err(Error::msg(
                "WeakAnyRef requires non-null, non-i31 GC heap objects",
            ));
        }
        if inner.gc.word_is_young(owner_w) || inner.gc.word_is_young(target_w) {
            inner.gc.weak_refs_may_have_young = true;
        }
        let (slot_idx, generation) = if let Some(idx) = inner.gc.weak_refs_free.pop() {
            let e = &mut inner.gc.weak_refs[idx as usize];
            e.generation = e.generation.wrapping_add(1).max(1);
            e.owner = owner_w;
            e.target = target_w;
            e.live = true;
            (idx, e.generation)
        } else {
            let idx = inner.gc.weak_refs.len() as u32;
            inner.gc.weak_refs.push(WeakRefEntry {
                owner: owner_w,
                target: target_w,
                generation: 1,
                live: true,
            });
            (idx, 1)
        };
        Ok(Self {
            store_id: inner.id,
            slot_idx,
            generation,
        })
    }

    pub fn upgrade(&self, mut store: impl AsContextMut) -> Result<Option<Rooted<AnyRef>>> {
        let inner = store.as_store_inner_mut();
        if inner.id != self.store_id {
            return Err(Error::msg("WeakAnyRef belongs to another Store"));
        }
        let Some(e) = inner.gc.weak_refs.get(self.slot_idx as usize) else {
            return Ok(None);
        };
        if !e.live || e.generation != self.generation {
            return Ok(None);
        }
        let target = e.target;
        Ok(Some(Rooted::from_abi_word(inner, target, false, false)))
    }

    /// Returns the store-relative `(slot_idx, generation)` handle parts for snapshot serialization.
    pub fn to_raw_parts(self) -> (u32, u32) {
        (self.slot_idx, self.generation)
    }

    pub fn remove(&self, mut store: impl AsContextMut) -> Result<()> {
        let inner = store.as_store_inner_mut();
        if inner.id != self.store_id {
            return Err(Error::msg("WeakAnyRef belongs to another Store"));
        }
        if let Some(e) = inner.gc.weak_refs.get_mut(self.slot_idx as usize)
            && e.live
            && e.generation == self.generation
        {
            e.live = false;
            e.owner = 0;
            e.target = 0;
            inner.gc.weak_refs_free.push(self.slot_idx);
        }
        Ok(())
    }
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

impl RawGcEphemerons<'_> {
    pub fn is_live(&self, entry: GcEphemeron) -> Result<bool> {
        if entry.store_id != self.store_id {
            return Err(Error::msg("GcEphemeron belongs to another Store"));
        }
        Ok(self
            .gc
            .ephemerons
            .get(entry.slot_idx as usize)
            .is_some_and(|e| e.live && e.generation == entry.generation))
    }

    pub fn value_if_matches_raw(
        &self,
        entry: GcEphemeron,
        owner: u32,
        key: u32,
    ) -> Result<Option<u32>> {
        if entry.store_id != self.store_id {
            return Err(Error::msg("GcEphemeron belongs to another Store"));
        }
        let owner_w = self.gc.raw_u32_to_abi_word(owner);
        let key_w = self.gc.raw_u32_to_abi_word(key);
        let Some(e) = self.gc.ephemerons.get(entry.slot_idx as usize) else {
            return Ok(None);
        };
        if !e.live || e.generation != entry.generation || e.owner != owner_w || e.key != key_w {
            return Ok(None);
        }
        Ok(Some(self.gc.abi_word_to_raw_u32(e.value)))
    }

    /// # Safety
    /// `owner`, `key`, and `value` must be valid raw handles from the current non-collecting Store state.
    pub unsafe fn set_value_if_matches_raw(
        &mut self,
        entry: GcEphemeron,
        owner: u32,
        key: u32,
        value: u32,
    ) -> Result<GcEphemeronUpdate> {
        if entry.store_id != self.store_id {
            return Err(Error::msg("GcEphemeron belongs to another Store"));
        }
        let owner_w = self.gc.raw_u32_to_abi_word(owner);
        let key_w = self.gc.raw_u32_to_abi_word(key);
        let val_w = self.gc.raw_u32_to_abi_word(value);
        let val_ok =
            val_w == 0 || (val_w & 1) != 0 || self.gc.is_valid_active_heap_ptr(val_w, self.state);
        let Some(e) = self.gc.ephemerons.get_mut(entry.slot_idx as usize) else {
            return Ok(GcEphemeronUpdate::Retired);
        };
        if !e.live || e.generation != entry.generation {
            return Ok(GcEphemeronUpdate::Retired);
        }
        if e.owner != owner_w || e.key != key_w {
            return Ok(GcEphemeronUpdate::Mismatch);
        }
        if !val_ok {
            return Err(Error::msg("invalid raw ephemeron value"));
        }
        e.value = val_w;
        if self.gc.word_is_young(val_w) {
            self.gc.ephemerons_may_have_young = true;
        }
        Ok(GcEphemeronUpdate::Updated)
    }

    /// # Safety
    /// `owner`, `key`, and `value` must be valid raw handles from the current non-collecting Store state.
    pub unsafe fn insert_raw(&mut self, owner: u32, key: u32, value: u32) -> Result<GcEphemeron> {
        let owner_w = self.gc.raw_u32_to_abi_word(owner);
        let key_w = self.gc.raw_u32_to_abi_word(key);
        let val_w = self.gc.raw_u32_to_abi_word(value);
        if !self.gc.is_valid_active_heap_ptr(owner_w, self.state)
            || !self.gc.is_valid_active_heap_ptr(key_w, self.state)
        {
            return Err(Error::msg(
                "GcEphemeron owner and key must be non-null, non-i31 GC heap objects",
            ));
        }
        if val_w != 0 && (val_w & 1) == 0 && !self.gc.is_valid_active_heap_ptr(val_w, self.state) {
            return Err(Error::msg("invalid raw ephemeron value"));
        }
        if self.gc.word_is_young(owner_w)
            || self.gc.word_is_young(key_w)
            || self.gc.word_is_young(val_w)
        {
            self.gc.ephemerons_may_have_young = true;
        }
        let (slot_idx, generation) = if let Some(idx) = self.gc.ephemerons_free.pop() {
            let e = &mut self.gc.ephemerons[idx as usize];
            e.generation = e.generation.wrapping_add(1).max(1);
            e.owner = owner_w;
            e.key = key_w;
            e.value = val_w;
            e.live = true;
            e.activated = false;
            (idx, e.generation)
        } else {
            let idx = self.gc.ephemerons.len() as u32;
            self.gc.ephemerons.push(EphemeronEntry {
                owner: owner_w,
                key: key_w,
                value: val_w,
                generation: 1,
                live: true,
                activated: false,
            });
            (idx, 1)
        };
        Ok(GcEphemeron {
            store_id: self.store_id,
            slot_idx,
            generation,
        })
    }
}

impl GcEphemeron {
    pub fn new<O: GcRefType, K: GcRefType, V: GcRefType>(
        mut store: impl AsContextMut,
        owner: &impl RootedRef<O>,
        key: &impl RootedRef<K>,
        value: Option<&impl RootedRef<V>>,
    ) -> Result<Self> {
        let inner = store.as_store_inner_mut();
        let (sid_o, idx_o, gen_o) = owner.root_handle();
        let (sid_k, idx_k, gen_k) = key.root_handle();
        if sid_o != inner.id || sid_k != inner.id {
            return Err(Error::msg(
                "GcEphemeron::new operand belongs to another Store",
            ));
        }
        let owner_w = inner.gc.read_host_root(idx_o, gen_o)?;
        let key_w = inner.gc.read_host_root(idx_k, gen_k)?;
        let val_w = match value {
            Some(v) => {
                let (sid_v, idx_v, gen_v) = v.root_handle();
                if sid_v != inner.id {
                    return Err(Error::msg(
                        "GcEphemeron::new value belongs to another Store",
                    ));
                }
                inner.gc.read_host_root(idx_v, gen_v)?
            }
            None => 0,
        };
        let owner_raw = inner.gc.abi_word_to_raw_u32(owner_w);
        let key_raw = inner.gc.abi_word_to_raw_u32(key_w);
        let val_raw = inner.gc.abi_word_to_raw_u32(val_w);
        unsafe { Self::new_raw(store, owner_raw, key_raw, val_raw) }
    }

    /// # Safety
    /// Raw handles must belong to this Store's current non-collecting state.
    pub unsafe fn new_raw(
        mut store: impl AsContextMut,
        owner: u32,
        key: u32,
        value: u32,
    ) -> Result<Self> {
        let inner = store.as_store_inner_mut();
        let mut raw = RawGcEphemerons {
            store_id: inner.id,
            gc: &mut inner.gc,
            state: &inner.state,
        };
        unsafe { raw.insert_raw(owner, key, value) }
    }

    /// Registers a WeakMap backing reference array `(array (mut (ref null eq)))` of `(key, value)` pairs.
    ///
    /// # Safety
    /// `array_raw` must be a valid non-null GC array reference in the current Store state.
    pub unsafe fn register_table_raw(mut store: impl AsContextMut, array_raw: u32) -> Result<()> {
        let inner = store.as_store_inner_mut();
        let ptr = inner.gc.raw_u32_to_abi_word(array_raw);
        if !inner.gc.is_valid_active_heap_ptr(ptr, &inner.state) {
            return Err(Error::msg(
                "register_table_raw requires a non-null GC array",
            ));
        }
        let hdr = unsafe { *(ptr as *const u64) };
        if (hdr as u32 & 6) != GC_HDR_KIND_ARRAY {
            return Err(Error::msg("register_table_raw target is not a GC array"));
        }
        if ptr < inner.gc.nursery_base() {
            if inner.gc.old_weak_table_set.insert(ptr) {
                inner.gc.old_weak_tables.push(ptr);
            }
        } else {
            inner.gc.young_weak_tables.insert(ptr);
        }
        Ok(())
    }

    /// Grants simultaneous mutable access to `Store` user data `T` and `RawGcEphemerons` without collecting.
    pub fn with_raw_access<T, R>(
        mut store: impl AsContextMut<Data = T>,
        f: impl FnOnce(&mut T, &mut RawGcEphemerons<'_>) -> Result<R>,
    ) -> Result<R> {
        let mut ctx = store.as_context_mut();
        let (data, inner) = ctx.split_data_and_inner_mut();
        let mut raw = RawGcEphemerons {
            store_id: inner.id,
            gc: &mut inner.gc,
            state: &inner.state,
        };
        f(data, &mut raw)
    }

    pub fn is_live(&self, store: impl AsContext) -> Result<bool> {
        let inner = store.as_store_inner();
        if inner.id != self.store_id {
            return Err(Error::msg("GcEphemeron belongs to another Store"));
        }
        Ok(inner
            .gc
            .ephemerons
            .get(self.slot_idx as usize)
            .is_some_and(|e| e.live && e.generation == self.generation))
    }

    pub fn matches_key<K: GcRefType>(
        &self,
        store: impl AsContext,
        key: &impl RootedRef<K>,
    ) -> Result<bool> {
        let inner = store.as_store_inner();
        if inner.id != self.store_id {
            return Err(Error::msg("GcEphemeron belongs to another Store"));
        }
        let (sid, idx, gen_id) = key.root_handle();
        if sid != inner.id {
            return Err(Error::msg(
                "GcEphemeron::matches_key key belongs to another Store",
            ));
        }
        let key_w = inner.gc.read_host_root(idx, gen_id)?;
        Ok(inner
            .gc
            .ephemerons
            .get(self.slot_idx as usize)
            .is_some_and(|e| e.live && e.generation == self.generation && e.key == key_w))
    }

    pub fn matches_raw(&self, store: impl AsContext, owner: u32, key: u32) -> Result<bool> {
        let inner = store.as_store_inner();
        if inner.id != self.store_id {
            return Err(Error::msg("GcEphemeron belongs to another Store"));
        }
        let owner_w = inner.gc.raw_u32_to_abi_word(owner);
        let key_w = inner.gc.raw_u32_to_abi_word(key);
        Ok(inner
            .gc
            .ephemerons
            .get(self.slot_idx as usize)
            .is_some_and(|e| {
                e.live && e.generation == self.generation && e.owner == owner_w && e.key == key_w
            }))
    }

    pub fn value(&self, mut store: impl AsContextMut) -> Result<Option<Rooted<AnyRef>>> {
        let inner = store.as_store_inner_mut();
        if inner.id != self.store_id {
            return Err(Error::msg("GcEphemeron belongs to another Store"));
        }
        let Some(e) = inner.gc.ephemerons.get(self.slot_idx as usize) else {
            return Ok(None);
        };
        if !e.live || e.generation != self.generation || e.value == 0 {
            return Ok(None);
        }
        let v = e.value;
        Ok(Some(Rooted::from_abi_word(inner, v, false, false)))
    }

    pub fn value_raw(&self, mut store: impl AsContextMut) -> Result<u32> {
        let inner = store.as_store_inner_mut();
        if inner.id != self.store_id {
            return Err(Error::msg("GcEphemeron belongs to another Store"));
        }
        let Some(e) = inner.gc.ephemerons.get(self.slot_idx as usize) else {
            return Ok(0);
        };
        if !e.live || e.generation != self.generation || e.value == 0 {
            return Ok(0);
        }
        Ok(inner.gc.abi_word_to_raw_u32(e.value))
    }

    pub fn set_value<V: GcRefType>(
        &self,
        mut store: impl AsContextMut,
        value: Option<&impl RootedRef<V>>,
    ) -> Result<()> {
        let inner = store.as_store_inner_mut();
        if inner.id != self.store_id {
            return Err(Error::msg("GcEphemeron belongs to another Store"));
        }
        let val_w = match value {
            Some(v) => {
                let (sid, idx, gen_id) = v.root_handle();
                if sid != inner.id {
                    return Err(Error::msg(
                        "GcEphemeron::set_value belongs to another Store",
                    ));
                }
                inner.gc.read_host_root(idx, gen_id)?
            }
            None => 0,
        };
        let Some(e) = inner.gc.ephemerons.get_mut(self.slot_idx as usize) else {
            return Err(Error::msg("GcEphemeron is retired"));
        };
        if !e.live || e.generation != self.generation {
            return Err(Error::msg("GcEphemeron is retired"));
        }
        e.value = val_w;
        if inner.gc.word_is_young(val_w) {
            inner.gc.ephemerons_may_have_young = true;
        }
        Ok(())
    }

    /// # Safety
    /// `value` must be a valid raw GC handle (or `0`) in the current non-collecting Store state.
    pub unsafe fn set_value_raw(&self, mut store: impl AsContextMut, value: u32) -> Result<()> {
        let inner = store.as_store_inner_mut();
        if inner.id != self.store_id {
            return Err(Error::msg("GcEphemeron belongs to another Store"));
        }
        let val_w = inner.gc.raw_u32_to_abi_word(value);
        if val_w != 0 && (val_w & 1) == 0 && !inner.gc.is_valid_active_heap_ptr(val_w, &inner.state)
        {
            return Err(Error::msg("invalid raw ephemeron value"));
        }
        let Some(e) = inner.gc.ephemerons.get_mut(self.slot_idx as usize) else {
            return Err(Error::msg("GcEphemeron is retired"));
        };
        if !e.live || e.generation != self.generation {
            return Err(Error::msg("GcEphemeron is retired"));
        }
        e.value = val_w;
        if inner.gc.word_is_young(val_w) {
            inner.gc.ephemerons_may_have_young = true;
        }
        Ok(())
    }

    /// Returns the store-relative `(slot_idx, generation)` handle parts for snapshot serialization.
    pub fn to_raw_parts(self) -> (u32, u32) {
        (self.slot_idx, self.generation)
    }

    pub fn remove(&self, mut store: impl AsContextMut) -> Result<()> {
        let inner = store.as_store_inner_mut();
        if inner.id != self.store_id {
            return Err(Error::msg("GcEphemeron belongs to another Store"));
        }
        if let Some(e) = inner.gc.ephemerons.get_mut(self.slot_idx as usize)
            && e.live
            && e.generation == self.generation
        {
            e.live = false;
            e.owner = 0;
            e.key = 0;
            e.value = 0;
            inner.gc.ephemerons_free.push(self.slot_idx);
        }
        Ok(())
    }
}

// =========================================================================
// Dynamic `Val` Enum + GC Storage Helpers
// =========================================================================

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
}

impl From<Rooted<AnyRef>> for Val {
    fn from(r: Rooted<AnyRef>) -> Self {
        Self::AnyRef(Some(r))
    }
}
impl From<Rooted<EqRef>> for Val {
    fn from(r: Rooted<EqRef>) -> Self {
        Self::AnyRef(Some(r.to_anyref()))
    }
}
impl From<Rooted<StructRef>> for Val {
    fn from(r: Rooted<StructRef>) -> Self {
        Self::AnyRef(Some(r.to_anyref()))
    }
}
impl From<Rooted<ArrayRef>> for Val {
    fn from(r: Rooted<ArrayRef>) -> Self {
        Self::AnyRef(Some(r.to_anyref()))
    }
}
impl From<Rooted<ExternRef>> for Val {
    fn from(r: Rooted<ExternRef>) -> Self {
        Self::ExternRef(Some(r))
    }
}
impl From<Rooted<ExnRef>> for Val {
    fn from(r: Rooted<ExnRef>) -> Self {
        Self::ExnRef(Some(r))
    }
}
impl From<crate::instance::Func> for Val {
    fn from(f: crate::instance::Func) -> Self {
        Self::FuncRef(Some(f))
    }
}

impl Val {
    pub fn unwrap_i32(&self) -> i32 {
        match *self {
            Self::I32(v) => v,
            _ => panic!("Val is not I32"),
        }
    }
    pub fn unwrap_i64(&self) -> i64 {
        match *self {
            Self::I64(v) => v,
            _ => panic!("Val is not I64"),
        }
    }
    pub fn unwrap_f32(&self) -> f32 {
        match *self {
            Self::F32(b) => f32::from_bits(b),
            _ => panic!("Val is not F32"),
        }
    }
    pub fn unwrap_f64(&self) -> f64 {
        match *self {
            Self::F64(b) => f64::from_bits(b),
            _ => panic!("Val is not F64"),
        }
    }
    pub fn unwrap_anyref(&self) -> Option<Rooted<AnyRef>> {
        match *self {
            Self::AnyRef(r) => r,
            _ => panic!("Val is not AnyRef"),
        }
    }
    pub fn unwrap_externref(&self) -> Option<Rooted<ExternRef>> {
        match *self {
            Self::ExternRef(r) => r,
            _ => panic!("Val is not ExternRef"),
        }
    }
    pub fn unwrap_funcref(&self) -> Option<crate::instance::Func> {
        match *self {
            Self::FuncRef(f) => f,
            _ => panic!("Val is not FuncRef"),
        }
    }
    pub fn i32(&self) -> Option<i32> {
        match *self {
            Self::I32(v) => Some(v),
            _ => None,
        }
    }
    pub fn i64(&self) -> Option<i64> {
        match *self {
            Self::I64(v) => Some(v),
            _ => None,
        }
    }
    pub fn f32(&self) -> Option<f32> {
        match *self {
            Self::F32(b) => Some(f32::from_bits(b)),
            _ => None,
        }
    }
    pub fn f64(&self) -> Option<f64> {
        match *self {
            Self::F64(b) => Some(f64::from_bits(b)),
            _ => None,
        }
    }
    pub fn anyref(&self) -> Option<Option<Rooted<AnyRef>>> {
        match *self {
            Self::AnyRef(r) => Some(r),
            _ => None,
        }
    }
    pub fn externref(&self) -> Option<Option<Rooted<ExternRef>>> {
        match *self {
            Self::ExternRef(r) => Some(r),
            _ => None,
        }
    }

    pub(crate) fn to_abi_word(self, store: &StoreInner) -> Result<u64> {
        match &self {
            Self::I32(v) => Ok(u64::from(*v as u32)),
            Self::I64(v) => Ok(*v as u64),
            Self::F32(b) => Ok(u64::from(*b)),
            Self::F64(b) => Ok(*b),
            Self::V128(v) => Ok(*v as u64),
            Self::FuncRef(None) => Ok(0),
            Self::FuncRef(Some(f)) => {
                if f.store_id != store.id {
                    return Err(Error::msg("Func belongs to another Store"));
                }
                Ok(f.func_ref_ptr as u64)
            }
            Self::ExternRef(None) => Ok(0),
            Self::ExternRef(Some(r)) => r.read_abi_word(store),
            Self::AnyRef(None) => Ok(0),
            Self::AnyRef(Some(r)) => r.read_abi_word(store),
            Self::ExnRef(None) => Ok(0),
            Self::ExnRef(Some(r)) => r.read_abi_word(store),
        }
    }

    pub(crate) fn from_abi_words(
        store: &mut StoreInner,
        vt: wtime_types::ValType,
        words: &[u64],
    ) -> Result<Self> {
        use wtime_types::{HeapType as WH, ValType as WV};
        match vt {
            WV::I32 => Ok(Self::I32(words[0] as i32)),
            WV::I64 => Ok(Self::I64(words[0] as i64)),
            WV::F32 => Ok(Self::F32(words[0] as u32)),
            WV::F64 => Ok(Self::F64(words[0])),
            WV::V128 => Ok(Self::V128(
                u128::from(words[0]) | (u128::from(words[1]) << 64),
            )),
            WV::Ref(rt) => {
                let w = words[0];
                match rt.heap {
                    WH::Extern | WH::NoExtern => Ok(Self::ExternRef(if w == 0 {
                        None
                    } else {
                        Some(Rooted::from_abi_word(store, w, true, false))
                    })),
                    WH::Func | WH::NoFunc => Ok(Self::FuncRef(if w == 0 {
                        None
                    } else {
                        Some(crate::instance::Func::from_raw_ptr(
                            store.id,
                            w as *const crate::abi::StoreFuncRef,
                        ))
                    })),
                    WH::Exn | WH::NoExn => Ok(Self::ExnRef(if w == 0 {
                        None
                    } else {
                        Some(Rooted::from_abi_word(store, w, false, true))
                    })),
                    WH::Defined(idx) | WH::ExactDefined(idx) => {
                        let is_func = matches!(
                            store.ensure_type_info(idx.0).composite,
                            CanonComposite::Func { .. }
                        );
                        if is_func {
                            Ok(Self::FuncRef(if w == 0 {
                                None
                            } else {
                                Some(crate::instance::Func::from_raw_ptr(
                                    store.id,
                                    w as *const crate::abi::StoreFuncRef,
                                ))
                            }))
                        } else {
                            Ok(Self::AnyRef(if w == 0 {
                                None
                            } else {
                                Some(Rooted::from_abi_word(store, w, false, false))
                            }))
                        }
                    }
                    _ => Ok(Self::AnyRef(if w == 0 {
                        None
                    } else {
                        Some(Rooted::from_abi_word(store, w, false, false))
                    })),
                }
            }
        }
    }
}

unsafe fn read_gc_storage(
    store: &mut StoreInner,
    ptr: *const u8,
    sk: GcStorageKind,
) -> Result<Val> {
    unsafe {
        match sk {
            GcStorageKind::I8 => Ok(Val::I32(i32::from(*ptr))),
            GcStorageKind::I16 => Ok(Val::I32(i32::from(*(ptr as *const u16)))),
            GcStorageKind::I32 => Ok(Val::I32(*(ptr as *const i32))),
            GcStorageKind::I64 => Ok(Val::I64(*(ptr as *const i64))),
            GcStorageKind::F32 => Ok(Val::F32(*(ptr as *const u32))),
            GcStorageKind::F64 => Ok(Val::F64(*(ptr as *const u64))),
            GcStorageKind::V128 => Ok(Val::V128(*(ptr as *const u128))),
            GcStorageKind::GcRef => {
                let w = *(ptr as *const u64);
                Ok(Val::AnyRef(if w == 0 {
                    None
                } else {
                    Some(Rooted::from_abi_word(store, w, false, false))
                }))
            }
            GcStorageKind::ExternRef => {
                let w = *(ptr as *const u64);
                Ok(Val::ExternRef(if w == 0 {
                    None
                } else {
                    Some(Rooted::from_abi_word(store, w, true, false))
                }))
            }
            GcStorageKind::OtherRef => {
                let w = *(ptr as *const u64);
                Ok(Val::FuncRef(if w == 0 {
                    None
                } else {
                    Some(crate::instance::Func::from_raw_ptr(
                        store.id,
                        w as *const crate::abi::StoreFuncRef,
                    ))
                }))
            }
        }
    }
}

unsafe fn write_gc_storage(
    store: &StoreInner,
    obj_ptr: u64,
    ptr: *mut u8,
    sk: GcStorageKind,
    val: &Val,
) -> Result<()> {
    unsafe {
        match sk {
            GcStorageKind::I8 => {
                let Val::I32(v) = *val else {
                    return Err(Error::msg("expected I32 for i8 GC storage"));
                };
                *ptr = v as u8;
            }
            GcStorageKind::I16 => {
                let Val::I32(v) = *val else {
                    return Err(Error::msg("expected I32 for i16 GC storage"));
                };
                *(ptr as *mut u16) = v as u16;
            }
            GcStorageKind::I32 => {
                let Val::I32(v) = *val else {
                    return Err(Error::msg("expected I32 for i32 GC storage"));
                };
                *(ptr as *mut i32) = v;
            }
            GcStorageKind::I64 => {
                let Val::I64(v) = *val else {
                    return Err(Error::msg("expected I64 for i64 GC storage"));
                };
                *(ptr as *mut i64) = v;
            }
            GcStorageKind::F32 => {
                let Val::F32(b) = *val else {
                    return Err(Error::msg("expected F32 for f32 GC storage"));
                };
                *(ptr as *mut u32) = b;
            }
            GcStorageKind::F64 => {
                let Val::F64(b) = *val else {
                    return Err(Error::msg("expected F64 for f64 GC storage"));
                };
                *(ptr as *mut u64) = b;
            }
            GcStorageKind::V128 => {
                let Val::V128(v) = *val else {
                    return Err(Error::msg("expected V128 for v128 GC storage"));
                };
                *(ptr as *mut u128) = v;
            }
            GcStorageKind::GcRef | GcStorageKind::ExternRef => {
                let word = val.to_abi_word(store)?;
                *(ptr as *mut u64) = word;
                store.gc.write_barrier(obj_ptr, word);
            }
            GcStorageKind::OtherRef => {
                *(ptr as *mut u64) = val.to_abi_word(store)?;
            }
        }
    }
    Ok(())
}
