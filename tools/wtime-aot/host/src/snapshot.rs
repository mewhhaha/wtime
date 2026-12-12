//! Binary in-memory `StoreSnapshot` capture & sub-millisecond pointer-rebasing restore.
//!
//! Capturing a `StoreSnapshot` runs a full Major GC to compact all live GC objects into
//! a contiguous Old Space prefix `[old_base .. old_alloc_ptr)`, then precomputes flat
//! relocation tables for GC heap pointers (`+ delta`) and `StoreFuncRef` pointers
//! (`(inst_idx, def_idx)` or `Host(hf_idx)`). Restoring into a fresh `Store` with the
//! same instantiated modules performs a single `memcpy` + linear pointer rebase without
//! re-executing initialization code.

use std::any::Any;
use std::collections::{HashMap, HashSet};
use std::sync::Arc;
#[cfg(target_os = "linux")]
use std::sync::OnceLock;
#[cfg(target_os = "linux")]
use std::sync::atomic::AtomicUsize;
use std::sync::atomic::{AtomicU8, AtomicU64, Ordering, fence};

use sha2::{Digest, Sha256};
use wtime_aot::x64::module::{
    GC_EXT_I31_TAG_HI, GC_HDR_KIND_ARRAY, GC_HDR_KIND_INTERNAL_EXTERN, GC_HDR_KIND_STRUCT,
    GcStorageKind,
};
use wtime_aot::x64::store_rt::STORE_ABI_VERSION;
use wtime_aot::x64::{CTX_HEADER_BYTES, OFF_STORE_INSTANCE_ID};

const SNAPSHOT_WIRE_MAGIC: &[u8; 8] = b"WTSN0001";
const SNAPSHOT_WIRE_VERSION_V3: u32 = 3;

fn current_arch_tag() -> u8 {
    match std::env::consts::ARCH {
        "x86_64" => 1,
        "aarch64" => 2,
        _ => 0,
    }
}

use crate::abi::{StoreFuncRef, decode_host_extern_slot, encode_host_extern_raw};
use crate::error::{Error, GcHeapOutOfMemory, Result};
use crate::gc::{
    EphemeronEntry, EqRef, ExternArenaSlot, GcEphemeron, I31, OwnedRooted, RootedRef, WeakAnyRef,
    WeakRefEntry, heap_family, ref_type_matches,
};
use crate::store::StoreInner;
use crate::types::{CanonComposite, CanonTypeInfo, ValType};

use wtime_types::{HeapType as WH, RefType as WR, TypeIdx, ValType as WV};

#[derive(Default)]
pub(crate) struct SnapshotGenerations(Vec<(u32, u32)>);

impl SnapshotGenerations {
    fn new(saved: impl Iterator<Item = u32>, previous: impl Iterator<Item = u32>) -> Self {
        Self(
            saved
                .zip(previous.chain(std::iter::repeat(0)))
                .map(|(saved, previous)| (saved, next_generation(previous)))
                .collect(),
        )
    }

    pub(crate) fn resolve(&self, slot: u32, generation: u32) -> u32 {
        if self.0.is_empty() {
            return generation;
        }
        self.0
            .get(slot as usize)
            .filter(|&&(source, _)| source == generation)
            .map_or(0, |&(_, dest)| dest)
    }
}

fn next_generation(previous: u32) -> u32 {
    previous.wrapping_add(1).max(1)
}

/// Context passed to host `ExternRef` decoders during [`crate::Store::restore_snapshot_with_externs`]
/// so reconstructed host payloads can bind `WeakAnyRef` / `GcEphemeron` handles to the destination Store.
pub struct SnapshotRestoreContext {
    store_id: u64,
    weak: SnapshotGenerations,
    ephemerons: SnapshotGenerations,
}

impl SnapshotRestoreContext {
    /// Reconstructs a [`WeakAnyRef`] bound to the destination Store from `(slot_idx, generation)`.
    pub fn weak_ref_from_raw_parts(&self, slot_idx: u32, generation: u32) -> WeakAnyRef {
        WeakAnyRef {
            store_id: self.store_id,
            slot_idx,
            generation: self.weak.resolve(slot_idx, generation),
        }
    }

    /// Reconstructs a [`GcEphemeron`] bound to the destination Store from `(slot_idx, generation)`.
    pub fn ephemeron_from_raw_parts(&self, slot_idx: u32, generation: u32) -> GcEphemeron {
        GcEphemeron {
            store_id: self.store_id,
            slot_idx,
            generation: self.ephemerons.resolve(slot_idx, generation),
        }
    }
}

#[inline]
fn is_root_immediate(w: u64) -> bool {
    w == 0 || I31::from_abi_word(w).is_some()
}

fn is_extern_i31(w: u64) -> bool {
    w & !u64::from(u32::MAX) == GC_EXT_I31_TAG_HI
        && I31::from_abi_word(u64::from(w as u32)).is_some()
}

fn is_immediate_traced_word(w: u64) -> bool {
    is_root_immediate(w) || is_extern_i31(w) || decode_host_extern_slot(w).is_some()
}

#[derive(Clone, Copy, Debug)]
enum FuncRefTarget {
    Defined { inst_idx: u32, def_idx: u32 },
    Host(u32),
}

#[derive(Clone, Copy, Debug)]
enum SnapshotRootWord {
    Immediate(u64),
    HeapOff(u64),
}

struct SnapshotInstance {
    module_fingerprint: [u8; 32],
    local_canon_to_global: Vec<u32>,
    ctx_len: usize,
    ctx_tail: Vec<u8>,
    gc_global_offs: Vec<i32>,
    func_global_patches: Vec<(i32, FuncRefTarget)>,
    elem_buf_bytes: usize,
    elem_bytes: Vec<u8>,
    elem_gc_offs: Vec<u32>,
}

struct SnapshotMemory {
    len_bytes: u64,
    nonzero_pages: Vec<(usize, Box<[u8; 4096]>)>,
}

struct SnapshotTable {
    cur_len: u32,
    is_traced: bool,
    expected_elem_ty: Option<WR>,
    traced_words: Vec<u64>,
    traced_gc_indices: Vec<u32>,
    func_entries: Vec<(u32, FuncRefTarget)>,
    cont_entries: Vec<(u32, u64)>,
}

struct SnapshotStandaloneGlobal {
    is_traced: bool,
    expected_val_ty: Option<WV>,
    words: [u64; 2],
    is_gc_ptr: bool,
    func_target: Option<FuncRefTarget>,
}

struct SnapshotWeakRef {
    owner_off: u64,
    target_off: u64,
    generation: u32,
    live: bool,
}

struct SnapshotEphemeron {
    owner_off: u64,
    key_off: u64,
    value: SnapshotRootWord,
    generation: u32,
    live: bool,
}

struct SnapshotContStart {
    cont_cid: u32,
    func_target: FuncRefTarget,
    rets_words: u32,
    bound_words: Vec<u64>,
    bound_gc_indices: Vec<u32>,
    bound_func_patches: Vec<(u32, FuncRefTarget)>,
}

struct SnapshotContSlot {
    generation: u32,
    last_cont_cid: u32,
    start: Option<SnapshotContStart>,
}

#[cfg(target_os = "linux")]
const MIN_COW_SNAPSHOT_BYTES: usize = 64 * 1024;
#[cfg(target_os = "linux")]
const MAX_COW_SNAPSHOT_FDS: usize = 64;
#[cfg(target_os = "linux")]
static ACTIVE_COW_SNAPSHOT_FDS: AtomicUsize = AtomicUsize::new(0);

#[cfg(target_os = "linux")]
struct CowHeapBacking {
    fd: std::os::fd::OwnedFd,
    vma_bytes: usize,
}

#[cfg(target_os = "linux")]
impl Drop for CowHeapBacking {
    fn drop(&mut self) {
        ACTIVE_COW_SNAPSHOT_FDS.fetch_sub(1, Ordering::Relaxed);
    }
}

#[cfg(target_os = "linux")]
impl CowHeapBacking {
    fn create(heap_bytes: &[u8], vma_bytes: usize) -> Option<Arc<Self>> {
        use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};

        let page = crate::memory::host_page_size();
        if vma_bytes < MIN_COW_SNAPSHOT_BYTES
            || !vma_bytes.is_multiple_of(page)
            || vma_bytes <= crate::gc::SPACE_START_PAD
            || vma_bytes - crate::gc::SPACE_START_PAD > heap_bytes.len()
        {
            return None;
        }
        // Bound global file descriptor usage so workloads retaining thousands of
        // snapshots gracefully fall back to normal memcpy without hitting NOFILE.
        let mut cur = ACTIVE_COW_SNAPSHOT_FDS.load(Ordering::Relaxed);
        loop {
            if cur >= MAX_COW_SNAPSHOT_FDS {
                return None;
            }
            match ACTIVE_COW_SNAPSHOT_FDS.compare_exchange_weak(
                cur,
                cur + 1,
                Ordering::AcqRel,
                Ordering::Relaxed,
            ) {
                Ok(_) => break,
                Err(next) => cur = next,
            }
        }

        let name = c"wtime-gc-cow";
        let raw_fd = unsafe {
            libc::memfd_create(name.as_ptr(), libc::MFD_CLOEXEC | libc::MFD_ALLOW_SEALING)
        };
        if raw_fd < 0 {
            ACTIVE_COW_SNAPSHOT_FDS.fetch_sub(1, Ordering::Relaxed);
            return None;
        }
        let fd = unsafe { OwnedFd::from_raw_fd(raw_fd) };
        let backing = Arc::new(Self { fd, vma_bytes });

        if unsafe { libc::ftruncate(backing.fd.as_raw_fd(), vma_bytes as libc::off_t) } != 0 {
            return None;
        }
        let write_all = |mut data: &[u8]| -> bool {
            while !data.is_empty() {
                let n = unsafe {
                    libc::write(
                        backing.fd.as_raw_fd(),
                        data.as_ptr().cast::<libc::c_void>(),
                        data.len(),
                    )
                };
                if n < 0 {
                    let err = std::io::Error::last_os_error();
                    if err.kind() == std::io::ErrorKind::Interrupted {
                        continue;
                    }
                    return false;
                }
                if n == 0 {
                    return false;
                }
                data = &data[n as usize..];
            }
            true
        };
        let pad = [0u8; crate::gc::SPACE_START_PAD];
        let heap_prefix_len = vma_bytes - crate::gc::SPACE_START_PAD;
        if !write_all(&pad) || !write_all(&heap_bytes[..heap_prefix_len]) {
            return None;
        }
        unsafe {
            let _ = libc::fcntl(
                backing.fd.as_raw_fd(),
                libc::F_ADD_SEALS,
                libc::F_SEAL_SHRINK | libc::F_SEAL_GROW | libc::F_SEAL_WRITE | libc::F_SEAL_SEAL,
            );
        }
        Some(backing)
    }
}

/// Shareable, immutable post-bootstrap snapshot of a `Store`'s compacted GC heap,
/// module globals, linear memories, tables, passive element buffers, weak/ephemeron state,
/// and unstarted stack-switching continuations.
pub struct StoreSnapshot {
    source_old_base: u64,
    /// Owning `EngineInner::id` for trusted in-memory snapshots (`None` when decoded from wire bytes).
    source_engine_id: Option<u64>,
    from_wire: bool,
    heap_bytes: Vec<u8>,
    old_card_first_obj: Vec<u16>,
    gc_ref_offsets: Vec<u32>,
    func_ref_patches: Vec<(u32, FuncRefTarget)>,
    instances: Vec<SnapshotInstance>,
    memories: Vec<SnapshotMemory>,
    shared_memories: Vec<SnapshotMemory>,
    tables: Vec<SnapshotTable>,
    standalone_globals: Vec<SnapshotStandaloneGlobal>,
    host_func_canon_types: Vec<u32>,
    weak_tables_offs: Vec<u64>,
    weak_refs: Vec<SnapshotWeakRef>,
    weak_refs_free: Vec<u32>,
    weak_retire_count: u64,
    ephemerons: Vec<SnapshotEphemeron>,
    ephemerons_free: Vec<u32>,
    extern_arena_len: u32,
    extern_free: Vec<u32>,
    extern_entries: Vec<(u32, Vec<u8>)>,
    extra_roots: Vec<SnapshotRootWord>,
    cont_slots: Vec<SnapshotContSlot>,
    cont_free: Vec<u32>,
    #[cfg(target_os = "linux")]
    cow_backing: OnceLock<Option<Arc<CowHeapBacking>>>,
}

/// An initialized instance chain and its snapshot roots, all bound to one new Store.
pub struct RestoredInstances<T> {
    pub store: crate::Store<T>,
    pub first: crate::Instance,
    /// The dependent module, or the first module for a standalone instance.
    pub last: crate::Instance,
    pub roots: Vec<OwnedRooted<EqRef>>,
}

impl StoreSnapshot {
    /// Bind a prepared module and its optional dependent module in a fresh Store,
    /// restoring their captured state in lieu of running native Wasm initializers.
    /// On failure the partially allocated Store drops before returning to the caller.
    ///
    /// # Safety
    /// The destination Store and its imported memories and tables must be fresh
    /// and zero-initialized, with no live host roots or externally accessible
    /// shared memory. The snapshot must represent the same modules and import
    /// bindings, in their original order. Foreign callbacks bind to this Store.
    pub unsafe fn instantiate_prepared<T: 'static>(
        &self,
        mut store: crate::Store<T>,
        first: &crate::InstancePre<T>,
        dependent: Option<&crate::InstancePre<T>>,
        shared: Option<&crate::SharedMemory>,
        decode_extern: impl FnMut(&SnapshotRestoreContext, &[u8]) -> Result<Box<dyn Any + Send + Sync>>,
    ) -> Result<RestoredInstances<T>> {
        if store.instance_count() != 0
            || self.instances.len() != 1 + usize::from(dependent.is_some())
            || !std::iter::once(first)
                .chain(dependent)
                .zip(&self.instances)
                .all(|(plan, saved)| plan.module().fingerprint() == saved.module_fingerprint)
        {
            return Err(Error::msg(
                "snapshot requires a fresh Store and matching prepared modules",
            ));
        }
        let init = crate::instance::InstanceInitialization::Restore;
        let first = first.instantiate_inner(&mut store, None, shared, init)?;
        let last = match dependent {
            Some(plan) => plan.instantiate_inner(&mut store, Some(first), shared, init)?,
            None => first,
        };
        let roots = restore_store_snapshot_inner(&mut store.inner, self, decode_extern, init)?;
        Ok(RestoredInstances {
            store,
            first,
            last,
            roots,
        })
    }

    /// Returns the compacted GC heap size in bytes captured in this snapshot.
    pub fn heap_bytes_len(&self) -> usize {
        self.heap_bytes.len()
    }

    /// Returns the page-aligned `OLD_A` prefix length (including `SPACE_START_PAD`)
    /// containing exclusively relocation-free GC objects eligible for `MAP_PRIVATE` CoW sharing.
    pub fn cow_prefix_bytes(&self) -> usize {
        let live_bytes = self.heap_bytes.len();
        if live_bytes == 0 {
            return 0;
        }
        let first_gc = self
            .gc_ref_offsets
            .iter()
            .copied()
            .min()
            .map_or(live_bytes, |o| o as usize);
        let first_fn = self
            .func_ref_patches
            .iter()
            .map(|&(o, _)| o as usize)
            .min()
            .unwrap_or(live_bytes);
        let first_reloc = first_gc.min(first_fn).min(live_bytes);
        let page = crate::memory::host_page_size();
        (crate::gc::SPACE_START_PAD + first_reloc) & !(page - 1)
    }

    #[cfg(target_os = "linux")]
    fn cow_backing(&self) -> Option<&Arc<CowHeapBacking>> {
        self.cow_backing
            .get_or_init(|| {
                let vma_bytes = self.cow_prefix_bytes();
                CowHeapBacking::create(&self.heap_bytes, vma_bytes)
            })
            .as_ref()
    }

    /// Returns the number of Wasm module instances captured in this snapshot.
    pub fn instance_count(&self) -> usize {
        self.instances.len()
    }

    /// Encodes this snapshot into a self-contained, SHA-256 integrity-checked binary buffer
    /// suitable for persistence across process restarts or separate `Engine` instances.
    pub fn to_bytes(&self) -> Vec<u8> {
        let estimated_cap = self.heap_bytes.len()
            + self.old_card_first_obj.len() * 2
            + self.gc_ref_offsets.len() * 4
            + self.func_ref_patches.len() * 13
            + self
                .instances
                .iter()
                .map(|i| {
                    64 + i.local_canon_to_global.len() * 4
                        + i.ctx_tail.len()
                        + i.gc_global_offs.len() * 4
                        + i.func_global_patches.len() * 13
                        + i.elem_bytes.len()
                        + i.elem_gc_offs.len() * 4
                })
                .sum::<usize>()
            + (self.memories.iter().chain(&self.shared_memories))
                .map(|m| 12 + m.nonzero_pages.len() * (8 + 4096))
                .sum::<usize>()
            + 4096;
        let wire_version = SNAPSHOT_WIRE_VERSION_V3;
        let mut out = Vec::with_capacity(estimated_cap);
        out.extend_from_slice(SNAPSHOT_WIRE_MAGIC);
        write_u32(&mut out, wire_version);
        write_u32(&mut out, STORE_ABI_VERSION);
        out.push(current_arch_tag());

        write_u64(&mut out, self.source_old_base);
        write_bytes(&mut out, &self.heap_bytes);

        write_u16_slice(&mut out, &self.old_card_first_obj);
        write_u32_slice(&mut out, &self.gc_ref_offsets);

        write_u32(&mut out, self.func_ref_patches.len() as u32);
        for &(off, target) in &self.func_ref_patches {
            write_u32(&mut out, off);
            write_func_target(&mut out, target);
        }

        write_u32(&mut out, self.instances.len() as u32);
        for inst in &self.instances {
            out.extend_from_slice(&inst.module_fingerprint);
            write_u32_slice(&mut out, &inst.local_canon_to_global);
            write_u32(&mut out, inst.ctx_len as u32);
            write_bytes(&mut out, &inst.ctx_tail);
            write_i32_slice(&mut out, &inst.gc_global_offs);
            write_u32(&mut out, inst.func_global_patches.len() as u32);
            for &(off, target) in &inst.func_global_patches {
                write_i32(&mut out, off);
                write_func_target(&mut out, target);
            }
            write_u32(&mut out, inst.elem_buf_bytes as u32);
            write_bytes(&mut out, &inst.elem_bytes);
            write_u32_slice(&mut out, &inst.elem_gc_offs);
        }

        write_memories(&mut out, &self.memories);
        write_memories(&mut out, &self.shared_memories);

        write_u32(&mut out, self.tables.len() as u32);
        for tbl in &self.tables {
            write_u32(&mut out, tbl.cur_len);
            out.push(u8::from(tbl.is_traced));
            write_u64_slice(&mut out, &tbl.traced_words);
            write_u32_slice(&mut out, &tbl.traced_gc_indices);
            write_u32(&mut out, tbl.func_entries.len() as u32);
            for &(idx, target) in &tbl.func_entries {
                write_u32(&mut out, idx);
                write_func_target(&mut out, target);
            }
            write_u32(&mut out, tbl.cont_entries.len() as u32);
            for &(idx, handle) in &tbl.cont_entries {
                write_u32(&mut out, idx);
                write_u64(&mut out, handle);
            }
        }

        write_u32(&mut out, self.standalone_globals.len() as u32);
        for sg in &self.standalone_globals {
            out.push(u8::from(sg.is_traced));
            write_u64(&mut out, sg.words[0]);
            write_u64(&mut out, sg.words[1]);
            out.push(u8::from(sg.is_gc_ptr));
            match sg.func_target {
                None => out.push(0),
                Some(target) => {
                    out.push(1);
                    write_func_target(&mut out, target);
                }
            }
        }

        write_u32_slice(&mut out, &self.host_func_canon_types);
        write_u64_slice(&mut out, &self.weak_tables_offs);

        write_u32(&mut out, self.weak_refs.len() as u32);
        for w in &self.weak_refs {
            write_u64(&mut out, w.owner_off);
            write_u64(&mut out, w.target_off);
            write_u32(&mut out, w.generation);
            out.push(u8::from(w.live));
        }

        write_u32_slice(&mut out, &self.weak_refs_free);
        write_u64(&mut out, self.weak_retire_count);

        write_u32(&mut out, self.ephemerons.len() as u32);
        for e in &self.ephemerons {
            write_u64(&mut out, e.owner_off);
            write_u64(&mut out, e.key_off);
            write_root_word(&mut out, e.value);
            write_u32(&mut out, e.generation);
            out.push(u8::from(e.live));
        }

        write_u32_slice(&mut out, &self.ephemerons_free);

        write_u32(&mut out, self.extern_arena_len);
        write_u32_slice(&mut out, &self.extern_free);
        write_u32(&mut out, self.extern_entries.len() as u32);
        for (idx, payload) in &self.extern_entries {
            write_u32(&mut out, *idx);
            write_bytes(&mut out, payload);
        }

        write_u32(&mut out, self.extra_roots.len() as u32);
        for &rw in &self.extra_roots {
            write_root_word(&mut out, rw);
        }

        write_u32(&mut out, self.cont_slots.len() as u32);
        for sc in &self.cont_slots {
            write_u32(&mut out, sc.generation);
            write_u32(&mut out, sc.last_cont_cid);
            match &sc.start {
                None => out.push(0),
                Some(start) => {
                    out.push(1);
                    write_u32(&mut out, start.cont_cid);
                    write_func_target(&mut out, start.func_target);
                    write_u32(&mut out, start.rets_words);
                    write_u64_slice(&mut out, &start.bound_words);
                    write_u32_slice(&mut out, &start.bound_gc_indices);
                    write_u32(&mut out, start.bound_func_patches.len() as u32);
                    for &(wi, target) in &start.bound_func_patches {
                        write_u32(&mut out, wi);
                        write_func_target(&mut out, target);
                    }
                }
            }
        }
        write_u32_slice(&mut out, &self.cont_free);

        let digest = Sha256::digest(&out);
        out.extend_from_slice(&digest);
        out
    }

    /// Decodes and integrity-verifies a serialized [`StoreSnapshot`] produced by [`Self::to_bytes`].
    /// Restoration checks reference payloads against the destination's canonical type layouts.
    pub fn from_bytes(bytes: &[u8]) -> Result<Self> {
        if bytes.len() < SNAPSHOT_WIRE_MAGIC.len() + 4 + 4 + 1 + 32 {
            return Err(Error::msg("StoreSnapshot bytes too short"));
        }
        let payload_len = bytes.len() - 32;
        let payload = &bytes[..payload_len];
        let expected_digest = &bytes[payload_len..];
        if &Sha256::digest(payload)[..] != expected_digest {
            return Err(Error::msg("StoreSnapshot SHA-256 checksum mismatch"));
        }

        let mut r = SnapReader::new(payload);
        let magic = r.read_exact(8)?;
        if magic != SNAPSHOT_WIRE_MAGIC {
            return Err(Error::msg("invalid StoreSnapshot magic"));
        }
        let version = r.read_u32()?;
        if version != SNAPSHOT_WIRE_VERSION_V3 {
            return Err(Error::msg(format!(
                "unsupported StoreSnapshot wire version {version} (expected {SNAPSHOT_WIRE_VERSION_V3})"
            )));
        }
        let abi = r.read_u32()?;
        if abi != STORE_ABI_VERSION {
            return Err(Error::msg(format!(
                "StoreSnapshot ABI version mismatch: got {abi}, expected {STORE_ABI_VERSION}"
            )));
        }
        let arch = r.read_u8()?;
        if arch != current_arch_tag() {
            return Err(Error::msg(format!(
                "StoreSnapshot target architecture mismatch: got {arch}, expected {}",
                current_arch_tag()
            )));
        }

        let source_old_base = r.read_u64()?;
        let heap_bytes = r.read_bytes()?;

        let old_card_first_obj = r.read_u16_vec()?;
        let gc_ref_offsets = r.read_u32_vec()?;

        let func_patch_len = r.read_count(9)?;
        let mut func_ref_patches = Vec::with_capacity(func_patch_len);
        for _ in 0..func_patch_len {
            let off = r.read_u32()?;
            let target = r.read_func_target()?;
            func_ref_patches.push((off, target));
        }

        let inst_len = r.read_count(32)?;
        let mut instances = Vec::with_capacity(inst_len);
        for _ in 0..inst_len {
            let mut module_fingerprint = [0u8; 32];
            module_fingerprint.copy_from_slice(r.read_exact(32)?);
            let local_canon_to_global = r.read_u32_vec()?;
            let ctx_len = r.read_u32()? as usize;
            let ctx_tail = r.read_bytes()?;
            let gc_global_offs = r.read_i32_vec()?;
            let fg_len = r.read_count(9)?;
            let mut func_global_patches = Vec::with_capacity(fg_len);
            for _ in 0..fg_len {
                let off = r.read_i32()?;
                let target = r.read_func_target()?;
                func_global_patches.push((off, target));
            }
            let elem_buf_bytes = r.read_u32()? as usize;
            let elem_bytes = r.read_bytes()?;
            let elem_gc_offs = r.read_u32_vec()?;
            instances.push(SnapshotInstance {
                module_fingerprint,
                local_canon_to_global,
                ctx_len,
                ctx_tail,
                gc_global_offs,
                func_global_patches,
                elem_buf_bytes,
                elem_bytes,
                elem_gc_offs,
            });
        }

        let memories = read_memories(&mut r)?;
        let shared_memories = read_memories(&mut r)?;

        let tbl_len = r.read_count(17)?;
        let mut tables = Vec::with_capacity(tbl_len);
        for _ in 0..tbl_len {
            let cur_len = r.read_u32()?;
            let is_traced = r.read_bool()?;
            let traced_words = r.read_u64_vec()?;
            let traced_gc_indices = r.read_u32_vec()?;
            let fe_len = r.read_count(9)?;
            let mut func_entries = Vec::with_capacity(fe_len);
            for _ in 0..fe_len {
                let idx = r.read_u32()?;
                let target = r.read_func_target()?;
                func_entries.push((idx, target));
            }
            let ce_len = r.read_count(12)?;
            let mut cont_entries = Vec::with_capacity(ce_len);
            for _ in 0..ce_len {
                let idx = r.read_u32()?;
                let handle = r.read_u64()?;
                cont_entries.push((idx, handle));
            }
            tables.push(SnapshotTable {
                cur_len,
                is_traced,
                expected_elem_ty: None,
                traced_words,
                traced_gc_indices,
                func_entries,
                cont_entries,
            });
        }

        let sg_len = r.read_count(19)?;
        let mut standalone_globals = Vec::with_capacity(sg_len);
        for _ in 0..sg_len {
            let is_traced = r.read_bool()?;
            let w0 = r.read_u64()?;
            let w1 = r.read_u64()?;
            let is_gc_ptr = r.read_bool()?;
            let func_target = match r.read_u8()? {
                0 => None,
                1 => Some(r.read_func_target()?),
                other => {
                    return Err(Error::msg(format!(
                        "StoreSnapshot invalid standalone global func_target tag {other}"
                    )));
                }
            };
            standalone_globals.push(SnapshotStandaloneGlobal {
                is_traced,
                expected_val_ty: None,
                words: [w0, w1],
                is_gc_ptr,
                func_target,
            });
        }

        let host_func_canon_types = r.read_u32_vec()?;
        let weak_tables_offs = r.read_u64_vec()?;

        let wr_len = r.read_count(21)?;
        let mut weak_refs = Vec::with_capacity(wr_len);
        for _ in 0..wr_len {
            let owner_off = r.read_u64()?;
            let target_off = r.read_u64()?;
            let generation = r.read_u32()?;
            let live = r.read_bool()?;
            weak_refs.push(SnapshotWeakRef {
                owner_off,
                target_off,
                generation,
                live,
            });
        }

        let weak_refs_free = r.read_u32_vec()?;
        let weak_retire_count = r.read_u64()?;

        let eph_len = r.read_count(30)?;
        let mut ephemerons = Vec::with_capacity(eph_len);
        for _ in 0..eph_len {
            let owner_off = r.read_u64()?;
            let key_off = r.read_u64()?;
            let value = r.read_root_word()?;
            let generation = r.read_u32()?;
            let live = r.read_bool()?;
            ephemerons.push(SnapshotEphemeron {
                owner_off,
                key_off,
                value,
                generation,
                live,
            });
        }

        let ephemerons_free = r.read_u32_vec()?;

        let extern_arena_len = r.read_u32()?;
        let extern_free = r.read_u32_vec()?;
        let exte_len = r.read_count(8)?;
        let mut extern_entries = Vec::with_capacity(exte_len);
        for _ in 0..exte_len {
            let slot_idx = r.read_u32()?;
            let payload = r.read_bytes()?;
            extern_entries.push((slot_idx, payload));
        }

        let er_len = r.read_count(9)?;
        let mut extra_roots = Vec::with_capacity(er_len);
        for _ in 0..er_len {
            extra_roots.push(r.read_root_word()?);
        }

        let (cont_slots, cont_free) = {
            let cs_len = r.read_count(9)?;
            let mut slots = Vec::with_capacity(cs_len);
            for _ in 0..cs_len {
                let generation = r.read_u32()?;
                let last_cont_cid = r.read_u32()?;
                let start = match r.read_u8()? {
                    0 => None,
                    1 => {
                        let cont_cid = r.read_u32()?;
                        let func_target = r.read_func_target()?;
                        let rets_words = r.read_u32()?;
                        let bound_words = r.read_u64_vec()?;
                        let bound_gc_indices = r.read_u32_vec()?;
                        let bf_len = r.read_count(9)?;
                        let mut bound_func_patches = Vec::with_capacity(bf_len);
                        for _ in 0..bf_len {
                            let wi = r.read_u32()?;
                            let target = r.read_func_target()?;
                            bound_func_patches.push((wi, target));
                        }
                        Some(SnapshotContStart {
                            cont_cid,
                            func_target,
                            rets_words,
                            bound_words,
                            bound_gc_indices,
                            bound_func_patches,
                        })
                    }
                    other => {
                        return Err(Error::msg(format!(
                            "StoreSnapshot invalid continuation slot tag {other}"
                        )));
                    }
                };
                slots.push(SnapshotContSlot {
                    generation,
                    last_cont_cid,
                    start,
                });
            }
            let free = r.read_u32_vec()?;
            (slots, free)
        };

        if !r.is_empty() {
            return Err(Error::msg("StoreSnapshot has unexpected trailing bytes"));
        }

        let snap = Self {
            source_old_base,
            source_engine_id: None,
            from_wire: true,
            heap_bytes,
            old_card_first_obj,
            gc_ref_offsets,
            func_ref_patches,
            instances,
            memories,
            shared_memories,
            tables,
            standalone_globals,
            host_func_canon_types,
            weak_tables_offs,
            weak_refs,
            weak_refs_free,
            weak_retire_count,
            ephemerons,
            ephemerons_free,
            extern_arena_len,
            extern_free,
            extern_entries,
            extra_roots,
            cont_slots,
            cont_free,
            #[cfg(target_os = "linux")]
            cow_backing: OnceLock::new(),
        };
        snap.validate_internal_invariants()?;
        Ok(snap)
    }

    /// Checks wire-level invariants before resolving canonical layouts in a destination Store.
    fn validate_internal_invariants(&self) -> Result<()> {
        let invalid = || Error::msg("StoreSnapshot invalid wire layout");
        let live_bytes = self.heap_bytes.len();
        if live_bytes > crate::gc::SEMI_SPACE_RESERVE_BYTES - crate::gc::SPACE_START_PAD
            || !self.source_old_base.is_multiple_of(8)
            || self
                .source_old_base
                .checked_add(live_bytes as u64)
                .is_none()
            || !live_bytes.is_multiple_of(8)
            || (live_bytes != 0 && self.source_old_base == 0)
            || !self.gc_ref_offsets.is_empty()
        {
            return Err(invalid());
        }

        let in_heap = |off: u64| off.is_multiple_of(8) && off < live_bytes as u64;
        let heap_word = |word: u64| word.checked_sub(self.source_old_base).is_some_and(in_heap);
        let heap_slot = |off: u32| off >= 8 && valid_word_slot(live_bytes, off as usize);
        check_offsets(
            &self.func_ref_patches,
            |&(off, _)| heap_slot(off),
            |&(off, _)| off,
        )?;
        for inst in &self.instances {
            if inst.ctx_tail.len().checked_add(CTX_HEADER_BYTES) != Some(inst.ctx_len)
                || inst.elem_bytes.len() != inst.elem_buf_bytes
            {
                return Err(invalid());
            }
            let global_slot = |off: i32| {
                off >= CTX_HEADER_BYTES as i32 && valid_word_slot(inst.ctx_len, off as usize)
            };
            check_offsets(
                &inst.gc_global_offs,
                |&off| {
                    global_slot(off)
                        && heap_word(read_word(&inst.ctx_tail, off as usize - CTX_HEADER_BYTES))
                },
                |&off| off,
            )?;
            check_offsets(
                &inst.func_global_patches,
                |&(off, _)| global_slot(off),
                |&(off, _)| off,
            )?;
            check_offsets(
                &inst.elem_gc_offs,
                |&off| {
                    valid_word_slot(inst.elem_buf_bytes, off as usize)
                        && heap_word(read_word(&inst.elem_bytes, off as usize))
                },
                |&off| off,
            )?;
        }
        for mem in self.memories.iter().chain(&self.shared_memories) {
            check_offsets(
                &mem.nonzero_pages,
                |(off, page)| {
                    if !off.is_multiple_of(4096) || (*off as u64) >= mem.len_bytes {
                        return false;
                    }
                    let valid = (mem.len_bytes - (*off as u64)).min(4096) as usize;
                    page[valid..].iter().all(|&b| b == 0)
                },
                |(off, _)| *off,
            )?;
        }
        for table in &self.tables {
            if table.is_traced {
                if table.traced_words.len() != table.cur_len as usize
                    || !table.func_entries.is_empty()
                    || !table.cont_entries.is_empty()
                {
                    return Err(invalid());
                }
            } else if !table.traced_words.is_empty()
                || !table.traced_gc_indices.is_empty()
                || (!table.func_entries.is_empty() && !table.cont_entries.is_empty())
            {
                return Err(invalid());
            }
            check_offsets(
                &table.traced_gc_indices,
                |&idx| {
                    table
                        .traced_words
                        .get(idx as usize)
                        .copied()
                        .is_some_and(heap_word)
                },
                |&idx| idx,
            )?;
            check_offsets(
                &table.func_entries,
                |&(idx, _)| idx < table.cur_len,
                |&(idx, _)| idx,
            )?;
            check_offsets(
                &table.cont_entries,
                |&(idx, handle)| idx < table.cur_len && handle != 0,
                |&(idx, _)| idx,
            )?;
        }
        if self
            .standalone_globals
            .iter()
            .any(|g| g.is_gc_ptr && !heap_word(g.words[0]))
        {
            return Err(invalid());
        }
        let root_ok = |root| match root {
            SnapshotRootWord::HeapOff(off) => in_heap(off),
            SnapshotRootWord::Immediate(word) => is_root_immediate(word),
        };
        if self.weak_tables_offs.iter().any(|&off| !in_heap(off))
            || self
                .weak_refs
                .iter()
                .any(|w| w.live && !(in_heap(w.owner_off) && in_heap(w.target_off)))
            || self.ephemerons.iter().any(|e| {
                !root_ok(e.value) || (e.live && !(in_heap(e.owner_off) && in_heap(e.key_off)))
            })
            || self.extra_roots.iter().any(|&root| !root_ok(root))
        {
            return Err(invalid());
        }
        check_free_slots(self.weak_refs.len(), &self.weak_refs_free, |idx| {
            self.weak_refs[idx].live
        })?;
        check_free_slots(self.ephemerons.len(), &self.ephemerons_free, |idx| {
            self.ephemerons[idx].live
        })?;
        let extern_live: HashSet<_> = self.extern_entries.iter().map(|&(idx, _)| idx).collect();
        if extern_live.len() != self.extern_entries.len()
            || extern_live.iter().any(|&idx| idx >= self.extern_arena_len)
            || self.extern_entries.len() + self.extern_free.len() != self.extern_arena_len as usize
        {
            return Err(invalid());
        }
        check_free_slots(self.extern_arena_len as usize, &self.extern_free, |idx| {
            extern_live.contains(&(idx as u32))
        })?;
        for sc in &self.cont_slots {
            if sc.generation == 0 {
                return Err(invalid());
            }
            if let Some(ref start) = sc.start {
                if start.cont_cid != sc.last_cont_cid {
                    return Err(invalid());
                }
                check_offsets(
                    &start.bound_gc_indices,
                    |&wi| {
                        start
                            .bound_words
                            .get(wi as usize)
                            .copied()
                            .is_some_and(heap_word)
                    },
                    |&wi| wi,
                )?;
                check_offsets(
                    &start.bound_func_patches,
                    |&(wi, _)| (wi as usize) < start.bound_words.len(),
                    |&(wi, _)| wi,
                )?;
            }
        }
        check_free_slots(self.cont_slots.len(), &self.cont_free, |idx| {
            self.cont_slots[idx].start.is_some() || self.cont_slots[idx].generation == u32::MAX
        })?;
        Ok(())
    }
}

fn valid_word_slot(len: usize, off: usize) -> bool {
    off.is_multiple_of(8) && off.checked_add(8).is_some_and(|end| end <= len)
}

fn check_offsets<T, K: Ord>(
    entries: &[T],
    valid: impl Fn(&T) -> bool,
    key: impl Fn(&T) -> K,
) -> Result<()> {
    if entries.iter().any(|entry| !valid(entry))
        || entries
            .windows(2)
            .any(|pair| key(&pair[0]) >= key(&pair[1]))
    {
        return Err(Error::msg(
            "StoreSnapshot invalid relocation or page offset",
        ));
    }
    Ok(())
}

fn check_free_slots(len: usize, free: &[u32], live: impl Fn(usize) -> bool) -> Result<()> {
    let mut seen = HashSet::with_capacity(free.len());
    for &idx in free {
        if idx as usize >= len || live(idx as usize) || !seen.insert(idx) {
            return Err(Error::msg("StoreSnapshot invalid free slot"));
        }
    }
    Ok(())
}

#[inline]
fn write_u32(out: &mut Vec<u8>, v: u32) {
    out.extend_from_slice(&v.to_le_bytes());
}
#[inline]
fn write_i32(out: &mut Vec<u8>, v: i32) {
    out.extend_from_slice(&v.to_le_bytes());
}
#[inline]
fn write_u64(out: &mut Vec<u8>, v: u64) {
    out.extend_from_slice(&v.to_le_bytes());
}
#[inline]
fn write_u16_slice(out: &mut Vec<u8>, slice: &[u16]) {
    write_u32(out, slice.len() as u32);
    #[cfg(target_endian = "little")]
    if !slice.is_empty() {
        let byte_len = std::mem::size_of_val(slice);
        // SAFETY: `u16` has no padding bytes; little-endian in-memory layout matches wire format.
        let bytes = unsafe { std::slice::from_raw_parts(slice.as_ptr().cast::<u8>(), byte_len) };
        out.extend_from_slice(bytes);
    }
    #[cfg(not(target_endian = "little"))]
    for &v in slice {
        out.extend_from_slice(&v.to_le_bytes());
    }
}
#[inline]
fn write_u32_slice(out: &mut Vec<u8>, slice: &[u32]) {
    write_u32(out, slice.len() as u32);
    #[cfg(target_endian = "little")]
    if !slice.is_empty() {
        let byte_len = std::mem::size_of_val(slice);
        // SAFETY: `u32` has no padding bytes; little-endian in-memory layout matches wire format.
        let bytes = unsafe { std::slice::from_raw_parts(slice.as_ptr().cast::<u8>(), byte_len) };
        out.extend_from_slice(bytes);
    }
    #[cfg(not(target_endian = "little"))]
    for &v in slice {
        out.extend_from_slice(&v.to_le_bytes());
    }
}
#[inline]
fn write_i32_slice(out: &mut Vec<u8>, slice: &[i32]) {
    write_u32(out, slice.len() as u32);
    #[cfg(target_endian = "little")]
    if !slice.is_empty() {
        let byte_len = std::mem::size_of_val(slice);
        // SAFETY: `i32` has no padding bytes; little-endian in-memory layout matches wire format.
        let bytes = unsafe { std::slice::from_raw_parts(slice.as_ptr().cast::<u8>(), byte_len) };
        out.extend_from_slice(bytes);
    }
    #[cfg(not(target_endian = "little"))]
    for &v in slice {
        out.extend_from_slice(&v.to_le_bytes());
    }
}
#[inline]
fn write_u64_slice(out: &mut Vec<u8>, slice: &[u64]) {
    write_u32(out, slice.len() as u32);
    #[cfg(target_endian = "little")]
    if !slice.is_empty() {
        let byte_len = std::mem::size_of_val(slice);
        // SAFETY: `u64` has no padding bytes; little-endian in-memory layout matches wire format.
        let bytes = unsafe { std::slice::from_raw_parts(slice.as_ptr().cast::<u8>(), byte_len) };
        out.extend_from_slice(bytes);
    }
    #[cfg(not(target_endian = "little"))]
    for &v in slice {
        out.extend_from_slice(&v.to_le_bytes());
    }
}
#[inline]
fn write_bytes(out: &mut Vec<u8>, bytes: &[u8]) {
    write_u32(out, bytes.len() as u32);
    out.extend_from_slice(bytes);
}
#[inline]
fn write_func_target(out: &mut Vec<u8>, target: FuncRefTarget) {
    match target {
        FuncRefTarget::Defined { inst_idx, def_idx } => {
            out.push(0);
            write_u32(out, inst_idx);
            write_u32(out, def_idx);
        }
        FuncRefTarget::Host(hf_idx) => {
            out.push(1);
            write_u32(out, hf_idx);
        }
    }
}
#[inline]
fn write_root_word(out: &mut Vec<u8>, rw: SnapshotRootWord) {
    match rw {
        SnapshotRootWord::Immediate(w) => {
            out.push(0);
            write_u64(out, w);
        }
        SnapshotRootWord::HeapOff(off) => {
            out.push(1);
            write_u64(out, off);
        }
    }
}
fn write_memories(out: &mut Vec<u8>, mems: &[SnapshotMemory]) {
    write_u32(out, mems.len() as u32);
    for m in mems {
        write_u64(out, m.len_bytes);
        write_u32(out, m.nonzero_pages.len() as u32);
        for (off, page) in &m.nonzero_pages {
            write_u64(out, *off as u64);
            out.extend_from_slice(&page[..]);
        }
    }
}

struct SnapReader<'a> {
    buf: &'a [u8],
    pos: usize,
}

impl<'a> SnapReader<'a> {
    fn new(buf: &'a [u8]) -> Self {
        Self { buf, pos: 0 }
    }
    fn remaining(&self) -> usize {
        self.buf.len().saturating_sub(self.pos)
    }
    fn is_empty(&self) -> bool {
        self.pos == self.buf.len()
    }
    fn read_exact(&mut self, n: usize) -> Result<&'a [u8]> {
        let end = self
            .pos
            .checked_add(n)
            .ok_or_else(|| Error::msg("StoreSnapshot read overflow"))?;
        if end > self.buf.len() {
            return Err(Error::msg("StoreSnapshot unexpected EOF"));
        }
        let s = &self.buf[self.pos..end];
        self.pos = end;
        Ok(s)
    }
    fn read_u8(&mut self) -> Result<u8> {
        Ok(self.read_exact(1)?[0])
    }
    fn read_bool(&mut self) -> Result<bool> {
        match self.read_u8()? {
            0 => Ok(false),
            1 => Ok(true),
            other => Err(Error::msg(format!(
                "StoreSnapshot invalid bool byte {other}"
            ))),
        }
    }
    fn read_u32(&mut self) -> Result<u32> {
        let b = self.read_exact(4)?;
        Ok(u32::from_le_bytes([b[0], b[1], b[2], b[3]]))
    }
    fn read_i32(&mut self) -> Result<i32> {
        let b = self.read_exact(4)?;
        Ok(i32::from_le_bytes([b[0], b[1], b[2], b[3]]))
    }
    fn read_u64(&mut self) -> Result<u64> {
        let b = self.read_exact(8)?;
        Ok(u64::from_le_bytes([
            b[0], b[1], b[2], b[3], b[4], b[5], b[6], b[7],
        ]))
    }
    fn read_count(&mut self, min_elem_bytes: usize) -> Result<usize> {
        let n = self.read_u32()? as usize;
        let needed = n
            .checked_mul(min_elem_bytes)
            .ok_or_else(|| Error::msg("StoreSnapshot count overflow"))?;
        if needed > self.remaining() {
            return Err(Error::msg("StoreSnapshot count exceeds remaining payload"));
        }
        Ok(n)
    }
    fn read_bytes(&mut self) -> Result<Vec<u8>> {
        let n = self.read_count(1)?;
        Ok(self.read_exact(n)?.to_vec())
    }
    fn read_u16_vec(&mut self) -> Result<Vec<u16>> {
        let n = self.read_count(2)?;
        if n == 0 {
            return Ok(Vec::new());
        }
        let raw = self.read_exact(n * 2)?;
        let mut out = Vec::<u16>::with_capacity(n);
        #[cfg(target_endian = "little")]
        unsafe {
            // SAFETY: `raw.len() == n * 2` and `out` has capacity `n` of POD `u16`.
            std::ptr::copy_nonoverlapping(raw.as_ptr(), out.as_mut_ptr().cast::<u8>(), raw.len());
            out.set_len(n);
        }
        #[cfg(not(target_endian = "little"))]
        for chunk in raw.chunks_exact(2) {
            out.push(u16::from_le_bytes([chunk[0], chunk[1]]));
        }
        Ok(out)
    }
    fn read_u32_vec(&mut self) -> Result<Vec<u32>> {
        let n = self.read_count(4)?;
        if n == 0 {
            return Ok(Vec::new());
        }
        let raw = self.read_exact(n * 4)?;
        let mut out = Vec::<u32>::with_capacity(n);
        #[cfg(target_endian = "little")]
        unsafe {
            // SAFETY: `raw.len() == n * 4` and `out` has capacity `n` of POD `u32`.
            std::ptr::copy_nonoverlapping(raw.as_ptr(), out.as_mut_ptr().cast::<u8>(), raw.len());
            out.set_len(n);
        }
        #[cfg(not(target_endian = "little"))]
        for chunk in raw.chunks_exact(4) {
            out.push(u32::from_le_bytes([chunk[0], chunk[1], chunk[2], chunk[3]]));
        }
        Ok(out)
    }
    fn read_i32_vec(&mut self) -> Result<Vec<i32>> {
        let n = self.read_count(4)?;
        if n == 0 {
            return Ok(Vec::new());
        }
        let raw = self.read_exact(n * 4)?;
        let mut out = Vec::<i32>::with_capacity(n);
        #[cfg(target_endian = "little")]
        unsafe {
            // SAFETY: `raw.len() == n * 4` and `out` has capacity `n` of POD `i32`.
            std::ptr::copy_nonoverlapping(raw.as_ptr(), out.as_mut_ptr().cast::<u8>(), raw.len());
            out.set_len(n);
        }
        #[cfg(not(target_endian = "little"))]
        for chunk in raw.chunks_exact(4) {
            out.push(i32::from_le_bytes([chunk[0], chunk[1], chunk[2], chunk[3]]));
        }
        Ok(out)
    }
    fn read_u64_vec(&mut self) -> Result<Vec<u64>> {
        let n = self.read_count(8)?;
        if n == 0 {
            return Ok(Vec::new());
        }
        let raw = self.read_exact(n * 8)?;
        let mut out = Vec::<u64>::with_capacity(n);
        #[cfg(target_endian = "little")]
        unsafe {
            // SAFETY: `raw.len() == n * 8` and `out` has capacity `n` of POD `u64`.
            std::ptr::copy_nonoverlapping(raw.as_ptr(), out.as_mut_ptr().cast::<u8>(), raw.len());
            out.set_len(n);
        }
        #[cfg(not(target_endian = "little"))]
        for chunk in raw.chunks_exact(8) {
            out.push(u64::from_le_bytes([
                chunk[0], chunk[1], chunk[2], chunk[3], chunk[4], chunk[5], chunk[6], chunk[7],
            ]));
        }
        Ok(out)
    }
    fn read_func_target(&mut self) -> Result<FuncRefTarget> {
        match self.read_u8()? {
            0 => Ok(FuncRefTarget::Defined {
                inst_idx: self.read_u32()?,
                def_idx: self.read_u32()?,
            }),
            1 => Ok(FuncRefTarget::Host(self.read_u32()?)),
            other => Err(Error::msg(format!(
                "StoreSnapshot invalid FuncRefTarget tag {other}"
            ))),
        }
    }
    fn read_root_word(&mut self) -> Result<SnapshotRootWord> {
        match self.read_u8()? {
            0 => {
                let word = self.read_u64()?;
                if !is_root_immediate(word) {
                    return Err(Error::msg("StoreSnapshot invalid root immediate"));
                }
                Ok(SnapshotRootWord::Immediate(word))
            }
            1 => Ok(SnapshotRootWord::HeapOff(self.read_u64()?)),
            other => Err(Error::msg(format!(
                "StoreSnapshot invalid SnapshotRootWord tag {other}"
            ))),
        }
    }
}

fn read_memories(r: &mut SnapReader<'_>) -> Result<Vec<SnapshotMemory>> {
    let m_len = r.read_count(12)?;
    let mut mems = Vec::with_capacity(m_len);
    for _ in 0..m_len {
        let len_bytes = r.read_u64()?;
        let p_len = r.read_count(8 + 4096)?;
        let mut nonzero_pages = Vec::with_capacity(p_len);
        for _ in 0..p_len {
            let off = r.read_u64()? as usize;
            let page_slice = r.read_exact(4096)?;
            let mut page = Box::new([0u8; 4096]);
            page.copy_from_slice(page_slice);
            nonzero_pages.push((off, page));
        }
        mems.push(SnapshotMemory {
            len_bytes,
            nonzero_pages,
        });
    }
    Ok(mems)
}

struct FuncRefClassifier {
    def_ranges: Vec<(u64, u64, u32)>,
    host_map: HashMap<u64, u32>,
}

impl FuncRefClassifier {
    fn from_store(store: &StoreInner) -> Self {
        let mut def_ranges = Vec::with_capacity(store.instances.len());
        for (inst_idx, inst) in store.instances.iter().enumerate() {
            let base = inst._def_func_refs.as_ptr() as u64;
            let len = inst._def_func_refs.len() as u64;
            if len > 0 {
                let end = base + len * (std::mem::size_of::<StoreFuncRef>() as u64);
                def_ranges.push((base, end, inst_idx as u32));
            }
        }
        let mut host_map = HashMap::with_capacity(store.host_funcs.len());
        for (hf_idx, hf) in store.host_funcs.iter().enumerate() {
            let ptr = hf.func_ref.as_ref() as *const StoreFuncRef as u64;
            host_map.insert(ptr, hf_idx as u32);
        }
        Self {
            def_ranges,
            host_map,
        }
    }

    fn classify(&self, ptr: u64) -> Result<FuncRefTarget> {
        let stride = std::mem::size_of::<StoreFuncRef>() as u64;
        for &(base, end, inst_idx) in &self.def_ranges {
            if ptr >= base && ptr < end {
                let off = ptr - base;
                if off.is_multiple_of(stride) {
                    return Ok(FuncRefTarget::Defined {
                        inst_idx,
                        def_idx: (off / stride) as u32,
                    });
                }
            }
        }
        if let Some(&hf_idx) = self.host_map.get(&ptr) {
            return Ok(FuncRefTarget::Host(hf_idx));
        }
        Err(Error::msg(format!(
            "StoreSnapshot encountered unrecognized StoreFuncRef pointer {ptr:#x}"
        )))
    }

    fn classify_by_value(&self, store: &StoreInner, fr: &StoreFuncRef) -> Result<FuncRefTarget> {
        if fr.host_func_id != u32::MAX {
            let hf_idx = fr.host_func_id as usize;
            let Some(hf) = store.host_funcs.get(hf_idx) else {
                return Err(Error::msg(format!(
                    "StoreSnapshot encountered out-of-bounds host function id {}",
                    fr.host_func_id
                )));
            };
            if hf.func_ref.canon_type_id == fr.canon_type_id {
                return Ok(FuncRefTarget::Host(fr.host_func_id));
            }
            return Err(Error::msg(
                "StoreSnapshot continuation host function signature mismatch",
            ));
        }
        if fr.ctx_ptr.is_null() {
            return Err(Error::msg(
                "StoreSnapshot encountered null ctx_ptr in continuation function reference",
            ));
        }
        let inst_idx = unsafe {
            *(fr.ctx_ptr
                .offset(OFF_STORE_INSTANCE_ID as isize)
                .cast::<u64>())
        } as usize;
        let Some(inst) = store.instances.get(inst_idx) else {
            return Err(Error::msg(format!(
                "StoreSnapshot continuation instance id {inst_idx} out of bounds"
            )));
        };
        for (def_idx, dfr) in inst._def_func_refs.iter().enumerate() {
            if dfr.code_ptr == fr.code_ptr
                && dfr.ctx_ptr == fr.ctx_ptr
                && dfr.canon_type_id == fr.canon_type_id
            {
                return Ok(FuncRefTarget::Defined {
                    inst_idx: inst_idx as u32,
                    def_idx: def_idx as u32,
                });
            }
        }
        Err(Error::msg(
            "StoreSnapshot could not match continuation StoreFuncRef to any instance function",
        ))
    }
}

#[inline]
fn resolve_func_ref_parts<'a>(
    instances: &'a [crate::store::InstanceData],
    host_funcs: &'a [crate::store::HostFuncEntry],
    target: FuncRefTarget,
) -> Result<&'a StoreFuncRef> {
    match target {
        FuncRefTarget::Defined { inst_idx, def_idx } => instances
            .get(inst_idx as usize)
            .and_then(|inst| inst._def_func_refs.get(def_idx as usize)),
        FuncRefTarget::Host(hf_idx) => host_funcs
            .get(hf_idx as usize)
            .map(|hf| hf.func_ref.as_ref()),
    }
    .ok_or_else(|| Error::msg("StoreSnapshot function target out of bounds"))
}

#[inline]
fn resolve_func_ref(store: &StoreInner, target: FuncRefTarget) -> Result<&StoreFuncRef> {
    resolve_func_ref_parts(&store.instances, &store.host_funcs, target)
}

#[inline]
fn is_funcref_val_type(store: &StoreInner, vt: wtime_types::ValType) -> bool {
    match vt {
        wtime_types::ValType::Ref(rt) => match rt.heap {
            wtime_types::HeapType::Func | wtime_types::HeapType::NoFunc => true,
            wtime_types::HeapType::Defined(idx) | wtime_types::HeapType::ExactDefined(idx) => store
                .types_snapshot
                .get(idx.0 as usize)
                .is_some_and(|info| matches!(info.composite, CanonComposite::Func { .. })),
            _ => false,
        },
        _ => false,
    }
}

#[inline]
fn is_exnref_val_type(vt: wtime_types::ValType) -> bool {
    matches!(
        vt,
        wtime_types::ValType::Ref(rt)
            if matches!(rt.heap, wtime_types::HeapType::Exn | wtime_types::HeapType::NoExn)
    )
}

fn capture_memory_pages(data: &[u8]) -> SnapshotMemory {
    let mut nonzero_pages = Vec::new();
    let mut off = 0usize;
    while off < data.len() {
        let end = (off + 4096).min(data.len());
        let chunk = &data[off..end];
        let is_zero = chunk.iter().all(|&b| b == 0);
        if !is_zero {
            let mut page = Box::new([0u8; 4096]);
            page[..chunk.len()].copy_from_slice(chunk);
            nonzero_pages.push((off, page));
        }
        off += 4096;
    }
    SnapshotMemory {
        len_bytes: data.len() as u64,
        nonzero_pages,
    }
}

fn capture_shared_memory_pages(sm: &crate::memory::SharedMemoryInner) -> SnapshotMemory {
    let len = sm.desc.len_bytes.load(Ordering::Acquire) as usize;
    let base = sm.desc.base;
    let mut nonzero_pages = Vec::new();
    let mut off = 0usize;
    while off < len {
        let chunk_len = (len - off).min(4096);
        let mut page = [0u8; 4096];
        let mut any_nonzero = 0u64;
        let words = chunk_len / 8;
        let base_off = unsafe { base.add(off) };
        for i in 0..words {
            // SAFETY: `base` is mmap page-aligned and `off` is a multiple of 4096,
            // so `base_off.add(i * 8)` is 8-byte aligned and in `[base, base + len)`.
            // Relaxed atomic loads avoid creating non-atomic `&[u8]` slices over shared memory.
            let word = unsafe { AtomicU64::from_ptr(base_off.add(i * 8).cast::<u64>()) }
                .load(Ordering::Relaxed);
            any_nonzero |= word;
            page[i * 8..i * 8 + 8].copy_from_slice(&word.to_ne_bytes());
        }
        for (i, dst) in page.iter_mut().enumerate().take(chunk_len).skip(words * 8) {
            // SAFETY: `off + i < len` within the committed shared memory mapping.
            let byte = unsafe { AtomicU8::from_ptr(base_off.add(i)) }.load(Ordering::Relaxed);
            any_nonzero |= u64::from(byte);
            *dst = byte;
        }
        if any_nonzero != 0 {
            nonzero_pages.push((off, Box::new(page)));
        }
        off += 4096;
    }
    SnapshotMemory {
        len_bytes: len as u64,
        nonzero_pages,
    }
}

unsafe fn atomic_write_shared(base: *mut u8, off: usize, src: &[u8]) {
    let mut i = 0usize;
    let ptr = unsafe { base.add(off) };
    while i < src.len() && !(ptr as usize + i).is_multiple_of(8) {
        unsafe { AtomicU8::from_ptr(ptr.add(i)) }.store(src[i], Ordering::Relaxed);
        i += 1;
    }
    while i + 8 <= src.len() {
        let word = u64::from_ne_bytes(src[i..i + 8].try_into().unwrap());
        unsafe { AtomicU64::from_ptr(ptr.add(i).cast::<u64>()) }.store(word, Ordering::Relaxed);
        i += 8;
    }
    while i < src.len() {
        unsafe { AtomicU8::from_ptr(ptr.add(i)) }.store(src[i], Ordering::Relaxed);
        i += 1;
    }
}

unsafe fn atomic_zero_shared(base: *mut u8, start: usize, end: usize) {
    let mut off = start;
    while off < end && !(unsafe { base.add(off) } as usize).is_multiple_of(8) {
        unsafe { AtomicU8::from_ptr(base.add(off)) }.store(0, Ordering::Relaxed);
        off += 1;
    }
    while off + 8 <= end {
        unsafe { AtomicU64::from_ptr(base.add(off).cast::<u64>()) }.store(0, Ordering::Relaxed);
        off += 8;
    }
    while off < end {
        unsafe { AtomicU8::from_ptr(base.add(off)) }.store(0, Ordering::Relaxed);
        off += 1;
    }
}

fn restore_shared_memory_pages(
    sm: &crate::memory::SharedMemoryInner,
    saved: &SnapshotMemory,
    pristine: bool,
) {
    let len = sm.desc.len_bytes.load(Ordering::Acquire) as usize;
    if len == 0 {
        return;
    }
    let base = sm.desc.base;
    let mut zero_cursor = 0usize;
    for &(off, ref page) in &saved.nonzero_pages {
        if !pristine && zero_cursor < off {
            // SAFETY: `zero_cursor < off < saved.len_bytes <= len`.
            unsafe { atomic_zero_shared(base, zero_cursor, off) };
        }
        let copy_len = (len - off).min(page.len());
        // SAFETY: `off + copy_len <= len`; `validate_internal_invariants` already ensures
        // any bytes past `saved.len_bytes - off` inside `page` are zero.
        unsafe { atomic_write_shared(base, off, &page[..copy_len]) };
        zero_cursor = off + copy_len;
    }
    if !pristine && zero_cursor < len {
        // SAFETY: `zero_cursor < len`.
        unsafe { atomic_zero_shared(base, zero_cursor, len) };
    }
    fence(Ordering::Release);
}

pub(crate) fn capture_store_snapshot<R: RootedRef<EqRef>>(
    store: &mut StoreInner,
    extra_roots: &[R],
) -> Result<StoreSnapshot> {
    capture_store_snapshot_with_externs(store, extra_roots, |_| {
        Err(Error::msg(
            "cannot capture StoreSnapshot while live opaque host ExternRef payloads exist",
        ))
    })
}

pub(crate) fn capture_store_snapshot_with_externs<R, F>(
    store: &mut StoreInner,
    extra_roots: &[R],
    mut encode_extern: F,
) -> Result<StoreSnapshot>
where
    R: RootedRef<EqRef>,
    F: FnMut(&dyn Any) -> Result<Vec<u8>>,
{
    if store.conts.has_suspended_fibers() && store.conts.has_dropped_host_pins() {
        let _ = crate::gc::reclaim_unreachable_continuations(store);
    }
    if store.conts.has_suspended_fibers() {
        return Err(Error::msg(
            "cannot capture StoreSnapshot while live suspended stack-switching continuation fibers exist",
        ));
    }
    let _shared_write_guards =
        crate::memory::SharedMemoryWriteGuards::acquire(&store.shared_memories)?;

    // Sweep any unreachable unstarted continuations before compacting Old Space so dead bound
    // objects and dead continuation slots are not retained in the snapshot.
    if store.conts.has_live_continuations() {
        let _ = crate::gc::reclaim_unreachable_continuations(store);
    }

    // 1. Run a compacting Major GC so ALL live GC objects are packed densely into contiguous
    //    active Old Space (no free-list holes), Nursery is empty, and all unreachable
    //    ExternRefs / WeakRefs / Ephemerons are swept.
    unsafe { crate::gc::compact_for_snapshot(store).map_err(Error::from)? };

    if store.state.exn_active_ptr != 0 {
        return Err(Error::msg(
            "cannot capture StoreSnapshot with an active uncaught Wasm exception",
        ));
    }
    let extern_arena_len = u32::try_from(store.gc.extern_arena.len())
        .map_err(|_| Error::msg("StoreSnapshot extern_arena length overflow"))?;
    let mut extern_entries: Vec<(u32, Vec<u8>)> = Vec::new();
    for (idx, slot) in store.gc.extern_arena.iter().enumerate() {
        if let Some(ref payload) = slot.data {
            let encoded = encode_extern(payload.as_ref())?;
            extern_entries.push((idx as u32, encoded));
        }
    }
    let extern_free = store.gc.extern_free.clone();

    store.sync_type_descs();
    let types_snap = Arc::clone(&store.types_snapshot);

    let (old_base, old_end) = if store.gc.arena_base == 0 {
        debug_assert_eq!(store.state.gc_alloc_ptr, 0);
        (0u64, 0u64)
    } else {
        debug_assert_eq!(
            store.state.gc_alloc_ptr,
            store.gc.nursery_base(),
            "Nursery must be empty immediately after Major GC"
        );
        (store.gc.active_old_base(), store.gc.old_alloc_ptr)
    };

    let live_bytes = (old_end - old_base) as usize;
    if live_bytes > crate::gc::SEMI_SPACE_RESERVE_BYTES - crate::gc::SPACE_START_PAD {
        return Err(Error::msg(
            "StoreSnapshot heap exceeds semi-space cage range",
        ));
    }
    let mut heap_bytes = if live_bytes > 0 {
        unsafe { std::slice::from_raw_parts(old_base as *const u8, live_bytes) }.to_vec()
    } else {
        Vec::new()
    };
    let old_cage_start_raw = if live_bytes > 0 {
        ((old_base - store.gc.arena_base as u64) >> 1) as u32
    } else {
        (crate::gc::SPACE_START_PAD >> 1) as u32
    };
    let old_cage_end_raw = old_cage_start_raw + (live_bytes >> 1) as u32;
    let old_a_pad_raw = (crate::gc::SPACE_START_PAD >> 1) as u32;

    let classifier = FuncRefClassifier::from_store(store);

    // 2. Scan the compacted Old Space heap once to normalize compressed 32-bit shift-by-1 cage
    //    offsets to `OLD_A`-relative (`(SPACE_START_PAD + off) >> 1`) and precompute FuncRef patches.
    struct CapturedObject {
        old_off: u32,
        size: u32,
        gc_start: u32,
        gc_end: u32,
        fn_start: u32,
        fn_end: u32,
    }
    let mut captured_objects: Vec<CapturedObject> = Vec::new();
    let mut heap_gc_slots: Vec<u32> = Vec::new();
    let mut func_ref_patches: Vec<(u32, FuncRefTarget)> = Vec::new();
    let mut any_contref_seen = store.conts.has_live_continuations();
    let mut cur = old_base;
    while cur < old_end {
        let obj_start = cur;
        let gc_start = heap_gc_slots.len() as u32;
        let fn_start = func_ref_patches.len() as u32;
        let hdr = unsafe { *(cur as *const u64) };
        let kind = (hdr as u32) & 6;
        match kind {
            GC_HDR_KIND_STRUCT => {
                let cid = (hdr as u32) >> 3;
                let CanonComposite::Struct {
                    fields,
                    total_bytes,
                    descriptor_cid,
                    ..
                } = &types_snap[cid as usize].composite
                else {
                    return Err(Error::msg("corrupt GC struct header during snapshot"));
                };
                if descriptor_cid.is_some() {
                    let slot_addr = cur + 8;
                    let slot_off = (slot_addr - old_base) as u32;
                    let raw = unsafe { *(slot_addr as *const u32) };
                    if raw == 0
                        || (raw & 3) != 0
                        || raw < old_cage_start_raw
                        || raw >= old_cage_end_raw
                    {
                        return Err(Error::msg(format!(
                            "StoreSnapshot saw invalid struct custom descriptor ref {raw:#x}"
                        )));
                    }
                    if old_cage_start_raw != old_a_pad_raw {
                        let norm = old_a_pad_raw + (raw - old_cage_start_raw);
                        heap_bytes[slot_off as usize..slot_off as usize + 4]
                            .copy_from_slice(&norm.to_le_bytes());
                    }
                    heap_gc_slots.push(slot_off);
                }
                for f in fields {
                    let slot_addr = cur + u64::from(f.offset);
                    match f.storage {
                        GcStorageKind::GcRef | GcStorageKind::ExternRef => {
                            let slot_off = (slot_addr - old_base) as u32;
                            let raw = unsafe { *(slot_addr as *const u32) };
                            if raw != 0 && (raw & 1) == 0 {
                                if (raw & 3) == 2 {
                                    if f.storage != GcStorageKind::ExternRef {
                                        return Err(Error::msg(format!(
                                            "StoreSnapshot saw host externref encoding {raw:#x} in non-extern field"
                                        )));
                                    }
                                } else if (raw & 3) == 0
                                    && raw >= old_cage_start_raw
                                    && raw < old_cage_end_raw
                                {
                                    if old_cage_start_raw != old_a_pad_raw {
                                        let norm = old_a_pad_raw + (raw - old_cage_start_raw);
                                        heap_bytes[slot_off as usize..slot_off as usize + 4]
                                            .copy_from_slice(&norm.to_le_bytes());
                                    }
                                    heap_gc_slots.push(slot_off);
                                } else {
                                    return Err(Error::msg(format!(
                                        "StoreSnapshot saw out-of-heap traced ref {raw:#x}"
                                    )));
                                }
                            }
                        }
                        GcStorageKind::OtherRef => {
                            let w = unsafe { *(slot_addr as *const u64) };
                            if w != 0 {
                                let unpacked = f.wasm_storage.unpacked();
                                if is_funcref_val_type(store, unpacked) {
                                    let target = classifier.classify(w)?;
                                    func_ref_patches.push(((slot_addr - old_base) as u32, target));
                                } else if crate::cont::is_cont_val_type(&types_snap, unpacked) {
                                    if !store.conts.is_valid_handle_including_recycled(w) {
                                        return Err(Error::msg(format!(
                                            "StoreSnapshot saw invalid ContRef struct field {w:#x}"
                                        )));
                                    }
                                    any_contref_seen = true;
                                } else {
                                    return Err(Error::msg(
                                        "StoreSnapshot does not support live ExnRef GC struct fields",
                                    ));
                                }
                            }
                        }
                        _ => {}
                    }
                }
                cur += u64::from(*total_bytes);
            }
            GC_HDR_KIND_ARRAY => {
                let cid = (hdr as u32) >> 3;
                let len = unsafe { *((cur + 4) as *const u32) } as u64;
                let CanonComposite::Array {
                    elem, wasm_storage, ..
                } = &types_snap[cid as usize].composite
                else {
                    return Err(Error::msg("corrupt GC array header during snapshot"));
                };
                match *elem {
                    GcStorageKind::GcRef | GcStorageKind::ExternRef => {
                        for i in 0..len {
                            let slot_addr = cur + 8 + i * 4;
                            let slot_off = (slot_addr - old_base) as u32;
                            let raw = unsafe { *(slot_addr as *const u32) };
                            if raw != 0 && (raw & 1) == 0 {
                                if (raw & 3) == 2 {
                                    if *elem != GcStorageKind::ExternRef {
                                        return Err(Error::msg(format!(
                                            "StoreSnapshot saw host externref encoding {raw:#x} in non-extern array"
                                        )));
                                    }
                                } else if (raw & 3) == 0
                                    && raw >= old_cage_start_raw
                                    && raw < old_cage_end_raw
                                {
                                    if old_cage_start_raw != old_a_pad_raw {
                                        let norm = old_a_pad_raw + (raw - old_cage_start_raw);
                                        heap_bytes[slot_off as usize..slot_off as usize + 4]
                                            .copy_from_slice(&norm.to_le_bytes());
                                    }
                                    heap_gc_slots.push(slot_off);
                                } else {
                                    return Err(Error::msg(format!(
                                        "StoreSnapshot saw out-of-heap array ref {raw:#x}"
                                    )));
                                }
                            }
                        }
                    }
                    GcStorageKind::OtherRef => {
                        let unpacked = wasm_storage.unpacked();
                        let is_func = is_funcref_val_type(store, unpacked);
                        let is_cont = crate::cont::is_cont_val_type(&types_snap, unpacked);
                        for i in 0..len {
                            let slot_addr = cur + 8 + i * 8;
                            let w = unsafe { *(slot_addr as *const u64) };
                            if w != 0 {
                                if is_func {
                                    let target = classifier.classify(w)?;
                                    func_ref_patches.push(((slot_addr - old_base) as u32, target));
                                } else if is_cont {
                                    if !store.conts.is_valid_handle_including_recycled(w) {
                                        return Err(Error::msg(format!(
                                            "StoreSnapshot saw invalid ContRef array element {w:#x}"
                                        )));
                                    }
                                    any_contref_seen = true;
                                } else {
                                    return Err(Error::msg(
                                        "StoreSnapshot does not support live ExnRef GC array elements",
                                    ));
                                }
                            }
                        }
                    }
                    _ => {}
                }
                cur += ((8u64 + len * u64::from(elem.store_byte_size())) + 7) & !7;
            }
            GC_HDR_KIND_INTERNAL_EXTERN => {
                let payload = unsafe { *((cur + 8) as *const u64) };
                if !is_immediate_traced_word(payload) {
                    return Err(Error::msg(
                        "StoreSnapshot encountered live InternalExternBox with unknown payload",
                    ));
                }
                cur += 16;
            }
            other => {
                return Err(Error::msg(format!(
                    "corrupt GC object header kind {other} during snapshot"
                )));
            }
        }
        captured_objects.push(CapturedObject {
            old_off: (obj_start - old_base) as u32,
            size: (cur - obj_start) as u32,
            gc_start,
            gc_end: heap_gc_slots.len() as u32,
            fn_start,
            fn_end: func_ref_patches.len() as u32,
        });
    }

    // 3. Capture per-instance `ctx_buf` tail (defined globals + data_dropped + elem_dropped) and `elem_buf`.
    let mut instances = Vec::with_capacity(store.instances.len());
    for inst in &store.instances {
        let meta = &inst.module.inner.meta;
        let ctx_ptr = inst.ctx_buf.as_ptr();
        let ctx_tail = inst.ctx_buf[CTX_HEADER_BYTES..].to_vec();
        let mut gc_global_offs = Vec::new();
        let mut func_global_patches = Vec::new();

        for &(_gi, vt, _mutable, off, is_traced) in &meta.defined_globals {
            if off < 0 {
                continue;
            }
            let vt = ValType::from_module_wasm(
                &store.engine.inner,
                vt,
                &inst.module.inner.local_type_to_global_canon,
            )
            .to_wasm();
            let WV::Ref(_) = vt else { continue };
            let word = unsafe { *(ctx_ptr.offset(off as isize).cast::<u64>()) };
            if is_traced {
                if !is_immediate_traced_word(word) {
                    if word < old_base || word >= old_end {
                        return Err(Error::msg(format!(
                            "StoreSnapshot saw out-of-heap traced global {word:#x}"
                        )));
                    }
                    gc_global_offs.push(off);
                }
            } else if is_funcref_val_type(store, vt) {
                if word != 0 {
                    func_global_patches.push((off, classifier.classify(word)?));
                }
            } else if crate::cont::is_cont_val_type(&types_snap, vt) {
                if word != 0 {
                    if !store.conts.is_valid_handle_including_recycled(word) {
                        return Err(Error::msg(format!(
                            "StoreSnapshot saw invalid ContRef global {word:#x}"
                        )));
                    }
                    any_contref_seen = true;
                }
            } else if is_exnref_val_type(vt) && word != 0 {
                return Err(Error::msg(
                    "StoreSnapshot does not support live ExnRef globals",
                ));
            }
        }

        let (elem_bytes, elem_gc_offs) = if !inst.elem_buf.is_null() && inst.elem_buf_bytes > 0 {
            let bytes =
                unsafe { std::slice::from_raw_parts(inst.elem_buf, inst.elem_buf_bytes) }.to_vec();
            let mut offs = Vec::new();
            let elem_dropped_base = meta
                .elem_dropped_off
                .map(|off| unsafe { ctx_ptr.offset(off as isize) });
            for &(seg_idx, byte_off, count) in &meta.passive_gc_elem_ranges {
                let dropped =
                    elem_dropped_base.is_some_and(|p| unsafe { *p.add(seg_idx as usize) != 0 });
                if dropped {
                    continue;
                }
                for i in 0..count {
                    let off_bytes = (byte_off as u32) + i * 8;
                    let w = unsafe { *(inst.elem_buf.add(off_bytes as usize).cast::<u64>()) };
                    if !is_immediate_traced_word(w) {
                        if w < old_base || w >= old_end {
                            return Err(Error::msg(format!(
                                "StoreSnapshot saw out-of-heap passive elem ref {w:#x}"
                            )));
                        }
                        offs.push(off_bytes);
                    }
                }
            }
            (bytes, offs)
        } else {
            (Vec::new(), Vec::new())
        };

        instances.push(SnapshotInstance {
            module_fingerprint: inst.module.fingerprint(),
            local_canon_to_global: inst.module.inner.local_canon_to_global.to_vec(),
            ctx_len: inst.ctx_buf.len(),
            ctx_tail,
            gc_global_offs,
            func_global_patches,
            elem_buf_bytes: inst.elem_buf_bytes,
            elem_bytes,
            elem_gc_offs,
        });
    }

    // 4. Capture private and shared linear memories (sparse non-zero 4 KiB pages).
    let memories: Vec<SnapshotMemory> = store
        .memories
        .iter()
        .map(|m| capture_memory_pages(m.data()))
        .collect();
    let shared_memories: Vec<SnapshotMemory> = store
        .shared_memories
        .iter()
        .map(|sm| capture_shared_memory_pages(sm))
        .collect();
    drop(_shared_write_guards);
    // 5. Capture dynamic tables.
    let mut tables = Vec::with_capacity(store.tables.len());
    for tbl in &store.tables {
        let cur_len = tbl.desc.cur_len;
        let words = if cur_len == 0 || tbl.desc.ptr.is_null() {
            &[]
        } else {
            unsafe { std::slice::from_raw_parts(tbl.desc.ptr, cur_len as usize) }
        };
        if tbl.is_traced {
            let mut gc_indices = Vec::new();
            for (idx, &w) in words.iter().enumerate() {
                if !is_immediate_traced_word(w) {
                    if w < old_base || w >= old_end {
                        return Err(Error::msg(format!(
                            "StoreSnapshot saw out-of-heap table ref {w:#x}"
                        )));
                    }
                    gc_indices.push(idx as u32);
                }
            }
            tables.push(SnapshotTable {
                cur_len,
                is_traced: true,
                expected_elem_ty: Some(tbl.ty.element().to_wasm()),
                traced_words: words.to_vec(),
                traced_gc_indices: gc_indices,
                func_entries: Vec::new(),
                cont_entries: Vec::new(),
            });
        } else {
            let wvt = wtime_types::ValType::Ref(tbl.ty.element().to_wasm());
            let is_func = is_funcref_val_type(store, wvt);
            let is_cont = crate::cont::is_cont_val_type(&types_snap, wvt);
            let is_exn = is_exnref_val_type(wvt);
            let mut func_entries = Vec::new();
            let mut cont_entries = Vec::new();
            for (idx, &w) in words.iter().enumerate() {
                if w != 0 {
                    if is_func {
                        func_entries.push((idx as u32, classifier.classify(w)?));
                    } else if is_cont {
                        if !store.conts.is_valid_handle_including_recycled(w) {
                            return Err(Error::msg(format!(
                                "StoreSnapshot saw invalid ContRef table element {w:#x}"
                            )));
                        }
                        any_contref_seen = true;
                        cont_entries.push((idx as u32, w));
                    } else if is_exn {
                        return Err(Error::msg(
                            "StoreSnapshot does not support live ExnRef table elements",
                        ));
                    }
                }
            }
            tables.push(SnapshotTable {
                cur_len,
                is_traced: false,
                expected_elem_ty: Some(tbl.ty.element().to_wasm()),
                traced_words: Vec::new(),
                traced_gc_indices: Vec::new(),
                func_entries,
                cont_entries,
            });
        }
    }

    // 6. Capture standalone globals.
    let mut standalone_globals = Vec::with_capacity(store.standalone_globals.len());
    for g in &store.standalone_globals {
        let words = *g.cell;
        let mut is_gc_ptr = false;
        let mut func_target = None;
        if g.is_traced {
            let w = words[0];
            if !is_immediate_traced_word(w) {
                if w < old_base || w >= old_end {
                    return Err(Error::msg(format!(
                        "StoreSnapshot saw out-of-heap standalone global {w:#x}"
                    )));
                }
                is_gc_ptr = true;
            }
        } else {
            let wvt = g._ty.content().to_wasm();
            if is_funcref_val_type(store, wvt) && words[0] != 0 {
                func_target = Some(classifier.classify(words[0])?);
            } else if crate::cont::is_cont_val_type(&types_snap, wvt) && words[0] != 0 {
                if !store.conts.is_valid_handle_including_recycled(words[0]) {
                    return Err(Error::msg(format!(
                        "StoreSnapshot saw invalid ContRef standalone global {:#x}",
                        words[0]
                    )));
                }
                any_contref_seen = true;
            } else if is_exnref_val_type(wvt) && words[0] != 0 {
                return Err(Error::msg(
                    "StoreSnapshot does not support live ExnRef standalone globals",
                ));
            }
        }
        standalone_globals.push(SnapshotStandaloneGlobal {
            is_traced: g.is_traced,
            expected_val_ty: Some(g._ty.content().to_wasm()),
            words,
            is_gc_ptr,
            func_target,
        });
    }

    let host_func_canon_types: Vec<u32> = store
        .host_funcs
        .iter()
        .map(|hf| hf.func_ref.canon_type_id)
        .collect();

    // 7. Capture WeakMap tables, WeakRefs, Ephemerons, and caller's extra roots.
    let mut weak_tables_offs = Vec::with_capacity(store.gc.old_weak_tables.len());
    for &ptr in &store.gc.old_weak_tables {
        if ptr < old_base || ptr >= old_end {
            return Err(Error::msg("StoreSnapshot saw out-of-heap weak table"));
        }
        weak_tables_offs.push(ptr - old_base);
    }

    let mut weak_refs = Vec::with_capacity(store.gc.weak_refs.len());
    for w in &store.gc.weak_refs {
        if w.live {
            if w.owner < old_base
                || w.owner >= old_end
                || w.target < old_base
                || w.target >= old_end
            {
                return Err(Error::msg("StoreSnapshot saw out-of-heap WeakAnyRef"));
            }
            weak_refs.push(SnapshotWeakRef {
                owner_off: w.owner - old_base,
                target_off: w.target - old_base,
                generation: w.generation,
                live: true,
            });
        } else {
            weak_refs.push(SnapshotWeakRef {
                owner_off: 0,
                target_off: 0,
                generation: w.generation,
                live: false,
            });
        }
    }

    let mut ephemerons = Vec::with_capacity(store.gc.ephemerons.len());
    for e in &store.gc.ephemerons {
        if e.live {
            if e.owner < old_base || e.owner >= old_end || e.key < old_base || e.key >= old_end {
                return Err(Error::msg("StoreSnapshot saw out-of-heap GcEphemeron"));
            }
            let val = if is_root_immediate(e.value) {
                SnapshotRootWord::Immediate(e.value)
            } else {
                if e.value < old_base || e.value >= old_end {
                    return Err(Error::msg("StoreSnapshot saw out-of-heap ephemeron value"));
                }
                SnapshotRootWord::HeapOff(e.value - old_base)
            };
            ephemerons.push(SnapshotEphemeron {
                owner_off: e.owner - old_base,
                key_off: e.key - old_base,
                value: val,
                generation: e.generation,
                live: true,
            });
        } else {
            ephemerons.push(SnapshotEphemeron {
                owner_off: 0,
                key_off: 0,
                value: SnapshotRootWord::Immediate(0),
                generation: e.generation,
                live: false,
            });
        }
    }

    let mut captured_roots = Vec::with_capacity(extra_roots.len());
    for r in extra_roots {
        let (sid, idx, gen_id) = r.root_handle();
        if sid != store.id {
            return Err(Error::msg("capture_snapshot root belongs to another Store"));
        }
        let w = store.gc.read_host_root(idx, gen_id)?;
        if is_root_immediate(w) {
            captured_roots.push(SnapshotRootWord::Immediate(w));
        } else {
            if w < old_base || w >= old_end {
                return Err(Error::msg(format!(
                    "capture_snapshot root pointer {w:#x} is outside compacted Old Space"
                )));
            }
            captured_roots.push(SnapshotRootWord::HeapOff(w - old_base));
        }
    }

    // 8. Capture unstarted stack-switching continuations (and slot metadata for consumed handles).
    let (cont_slots, cont_free) = if any_contref_seen {
        let mut slots = Vec::with_capacity(store.conts.slots().len());
        for entry in store.conts.slots() {
            let start = match entry.slot.as_ref() {
                None => None,
                Some(slot) => {
                    let crate::cont::ContBody::Start {
                        func_ref,
                        rets_words,
                    } = &slot.body
                    else {
                        return Err(Error::msg(
                            "cannot capture StoreSnapshot while live suspended stack-switching continuation fibers exist",
                        ));
                    };
                    let func_target = classifier.classify_by_value(store, func_ref)?;
                    let mut bound_words = slot
                        .bound
                        .as_deref()
                        .map_or_else(Vec::new, |b| b.words.clone());
                    let mut bound_gc_indices = Vec::new();
                    let mut bound_func_patches = Vec::new();
                    if let Some(ref bound) = slot.bound {
                        for &wi in &bound.traced_indices {
                            let Some(&w) = bound_words.get(wi) else {
                                return Err(Error::msg(
                                    "StoreSnapshot bound_traced_indices out of bounds",
                                ));
                            };
                            if !is_immediate_traced_word(w) {
                                if w < old_base || w >= old_end {
                                    return Err(Error::msg(format!(
                                        "StoreSnapshot saw out-of-heap bound continuation ref {w:#x}"
                                    )));
                                }
                                bound_gc_indices.push(wi as u32);
                            }
                        }
                        bound_gc_indices.sort_unstable();
                        for &wi in &bound.func_indices {
                            let Some(&w) = bound_words.get(wi) else {
                                return Err(Error::msg(
                                    "StoreSnapshot bound_func_indices out of bounds",
                                ));
                            };
                            if w != 0 {
                                let target = classifier.classify(w)?;
                                bound_words[wi] = 0;
                                bound_func_patches.push((wi as u32, target));
                            }
                        }
                        bound_func_patches.sort_unstable_by_key(|&(wi, _)| wi);
                        for &wi in &bound.cont_indices {
                            let Some(&w) = bound_words.get(wi) else {
                                return Err(Error::msg(
                                    "StoreSnapshot bound_cont_indices out of bounds",
                                ));
                            };
                            if w != 0 && !store.conts.is_valid_handle_including_recycled(w) {
                                return Err(Error::msg(format!(
                                    "StoreSnapshot saw invalid bound ContRef {w:#x}"
                                )));
                            }
                        }
                        for &wi in &bound.exn_indices {
                            let Some(&w) = bound_words.get(wi) else {
                                return Err(Error::msg(
                                    "StoreSnapshot bound_exn_indices out of bounds",
                                ));
                            };
                            if w != 0 {
                                return Err(Error::msg(
                                    "StoreSnapshot does not support live bound ExnRef values in continuations",
                                ));
                            }
                        }
                    }
                    Some(SnapshotContStart {
                        cont_cid: slot.cont_cid,
                        func_target,
                        rets_words: u32::try_from(*rets_words).map_err(|_| {
                            Error::msg("StoreSnapshot continuation rets_words overflow")
                        })?,
                        bound_words,
                        bound_gc_indices,
                        bound_func_patches,
                    })
                }
            };
            slots.push(SnapshotContSlot {
                generation: entry.generation,
                last_cont_cid: entry.last_cont_cid,
                start,
            });
        }
        let free: Vec<u32> = store
            .conts
            .free_indices()
            .iter()
            .map(|&idx| idx as u32)
            .collect();
        (slots, free)
    } else {
        (Vec::new(), Vec::new())
    };

    let mut snap = StoreSnapshot {
        source_old_base: old_base,
        source_engine_id: Some(store.engine.inner.id),
        from_wire: false,
        heap_bytes,
        old_card_first_obj: store.gc.old_card_first_obj.clone(),
        gc_ref_offsets: Vec::new(),
        func_ref_patches,
        instances,
        memories,
        shared_memories,
        tables,
        standalone_globals,
        host_func_canon_types,
        weak_tables_offs,
        weak_refs,
        weak_refs_free: store.gc.weak_refs_free.clone(),
        weak_retire_count: store.gc.weak_retire_count,
        ephemerons,
        ephemerons_free: store.gc.ephemerons_free.clone(),
        extern_arena_len,
        extern_free,
        extern_entries,
        extra_roots: captured_roots,
        cont_slots,
        cont_free,
        #[cfg(target_os = "linux")]
        cow_backing: OnceLock::new(),
    };
    // Segregate all non-FuncRef GC objects (both leaves AND pointer-bearing structs/arrays,
    // since compressed 32-bit cage offsets are relocation-free across Stores!) into a dense
    // prefix `[0 .. cow_obj_bytes)` ahead of FuncRef-bearing objects so Linux snapshot restores
    // can `MAP_PRIVATE` CoW-map full pages from a shared `memfd` with zero relocations.
    let cow_obj_bytes: usize = captured_objects
        .iter()
        .filter(|o| o.fn_end == o.fn_start)
        .map(|o| o.size as usize)
        .sum();
    let host_page = crate::memory::host_page_size();
    if cow_obj_bytes > 0
        && cow_obj_bytes < live_bytes
        && crate::gc::SPACE_START_PAD + cow_obj_bytes >= host_page
    {
        let mut old_to_new = vec![u32::MAX; live_bytes >> 3];
        let mut cow_cursor = 0u32;
        let mut fn_cursor = cow_obj_bytes as u32;
        for obj in &captured_objects {
            let has_fn_reloc = obj.fn_end > obj.fn_start;
            let new_off = if !has_fn_reloc {
                let off = cow_cursor;
                cow_cursor += obj.size;
                off
            } else {
                let off = fn_cursor;
                fn_cursor += obj.size;
                off
            };
            old_to_new[(obj.old_off >> 3) as usize] = new_off;
        }
        debug_assert_eq!(cow_cursor as usize, cow_obj_bytes);
        debug_assert_eq!(fn_cursor as usize, live_bytes);

        let remap_off = |off: u64| -> u64 {
            let mapped = old_to_new[(off as usize) >> 3];
            debug_assert_ne!(mapped, u32::MAX, "snapshot remap missed offset {off:#x}");
            u64::from(mapped)
        };
        let remap_addr = |addr: u64| -> u64 {
            debug_assert!(addr >= old_base && addr < old_end);
            old_base + remap_off(addr - old_base)
        };

        let mut new_heap = vec![0u8; live_bytes];
        let mut new_card_first_obj = Vec::with_capacity(snap.old_card_first_obj.len());
        let mut new_func_ref_patches = Vec::with_capacity(snap.func_ref_patches.len());

        for obj in &captured_objects {
            if obj.fn_end > obj.fn_start {
                continue;
            }
            let src = obj.old_off as usize;
            let dst = old_to_new[(obj.old_off >> 3) as usize] as usize;
            let sz = obj.size as usize;
            new_heap[dst..dst + sz].copy_from_slice(&snap.heap_bytes[src..src + sz]);
            crate::gc::record_card_first_obj_min(
                &mut new_card_first_obj,
                0,
                (crate::gc::SPACE_START_PAD + dst) as u64,
            );
            for &old_slot_off in &heap_gc_slots[obj.gc_start as usize..obj.gc_end as usize] {
                let rel = (old_slot_off - obj.old_off) as usize;
                let new_slot_off = dst + rel;
                let old_raw = read_u32(&new_heap, new_slot_off);
                let old_target = u64::from(old_raw - old_a_pad_raw) << 1;
                let new_raw = old_a_pad_raw + (remap_off(old_target) >> 1) as u32;
                new_heap[new_slot_off..new_slot_off + 4].copy_from_slice(&new_raw.to_le_bytes());
            }
        }
        for obj in &captured_objects {
            if obj.fn_end == obj.fn_start {
                continue;
            }
            let src = obj.old_off as usize;
            let dst = old_to_new[(obj.old_off >> 3) as usize] as usize;
            let sz = obj.size as usize;
            new_heap[dst..dst + sz].copy_from_slice(&snap.heap_bytes[src..src + sz]);
            crate::gc::record_card_first_obj_min(
                &mut new_card_first_obj,
                0,
                (crate::gc::SPACE_START_PAD + dst) as u64,
            );
            for &old_slot_off in &heap_gc_slots[obj.gc_start as usize..obj.gc_end as usize] {
                let rel = (old_slot_off - obj.old_off) as usize;
                let new_slot_off = dst + rel;
                let old_raw = read_u32(&new_heap, new_slot_off);
                let old_target = u64::from(old_raw - old_a_pad_raw) << 1;
                let new_raw = old_a_pad_raw + (remap_off(old_target) >> 1) as u32;
                new_heap[new_slot_off..new_slot_off + 4].copy_from_slice(&new_raw.to_le_bytes());
            }
            for &(old_slot_off, target) in
                &snap.func_ref_patches[obj.fn_start as usize..obj.fn_end as usize]
            {
                let rel = (old_slot_off - obj.old_off) as usize;
                let new_slot_off = dst + rel;
                new_func_ref_patches.push((new_slot_off as u32, target));
            }
        }

        for inst in &mut snap.instances {
            for &g_off in &inst.gc_global_offs {
                let tail_off = (g_off as usize) - CTX_HEADER_BYTES;
                let old_ptr = read_word(&inst.ctx_tail, tail_off);
                let new_ptr = remap_addr(old_ptr);
                inst.ctx_tail[tail_off..tail_off + 8].copy_from_slice(&new_ptr.to_le_bytes());
            }
            for &e_off in &inst.elem_gc_offs {
                let off = e_off as usize;
                let old_ptr = read_word(&inst.elem_bytes, off);
                let new_ptr = remap_addr(old_ptr);
                inst.elem_bytes[off..off + 8].copy_from_slice(&new_ptr.to_le_bytes());
            }
        }
        for tbl in &mut snap.tables {
            for &idx in &tbl.traced_gc_indices {
                let w = tbl.traced_words[idx as usize];
                tbl.traced_words[idx as usize] = remap_addr(w);
            }
        }
        for sg in &mut snap.standalone_globals {
            if sg.is_gc_ptr {
                sg.words[0] = remap_addr(sg.words[0]);
            }
        }
        for off in &mut snap.weak_tables_offs {
            *off = remap_off(*off);
        }
        for w in &mut snap.weak_refs {
            if w.live {
                w.owner_off = remap_off(w.owner_off);
                w.target_off = remap_off(w.target_off);
            }
        }
        for e in &mut snap.ephemerons {
            if e.live {
                e.owner_off = remap_off(e.owner_off);
                e.key_off = remap_off(e.key_off);
                if let SnapshotRootWord::HeapOff(ref mut o) = e.value {
                    *o = remap_off(*o);
                }
            }
        }
        for root in &mut snap.extra_roots {
            if let SnapshotRootWord::HeapOff(ref mut o) = *root {
                *o = remap_off(*o);
            }
        }
        for cs in &mut snap.cont_slots {
            if let Some(ref mut start) = cs.start {
                for &wi in &start.bound_gc_indices {
                    let w = start.bound_words[wi as usize];
                    start.bound_words[wi as usize] = remap_addr(w);
                }
            }
        }

        snap.heap_bytes = new_heap;
        snap.old_card_first_obj = new_card_first_obj;
        snap.func_ref_patches = new_func_ref_patches;
    }

    snap.validate_internal_invariants()?;
    Ok(snap)
}

fn read_u32(bytes: &[u8], off: usize) -> u32 {
    u32::from_le_bytes(bytes[off..off + 4].try_into().unwrap())
}

fn read_word(bytes: &[u8], off: usize) -> u64 {
    u64::from_le_bytes(bytes[off..off + 8].try_into().unwrap())
}

struct HeapObject {
    offset: usize,
    heap_type: WH,
    array_len: usize,
}

struct SnapshotValidator<'a> {
    snap: &'a StoreSnapshot,
    store: &'a StoreInner,
    types: &'a [CanonTypeInfo],
    remap: Option<&'a [u32]>,
    objects: Vec<HeapObject>,
    extern_live: HashSet<u32>,
}

impl<'a> SnapshotValidator<'a> {
    fn new(
        store: &'a StoreInner,
        snap: &'a StoreSnapshot,
        remap: Option<&'a [u32]>,
    ) -> Result<Self> {
        let types = &store.types_snapshot;
        let mut objects = Vec::new();
        let mut cards = Vec::new();
        let mut offset = 0;
        while offset < snap.heap_bytes.len() {
            let header = read_word(&snap.heap_bytes, offset);
            let cid = (header as u32) >> 3;
            let len = (header >> 32) as usize;
            let kind = header as u32 & 7;
            let (heap_type, size) = if header == u64::from(GC_HDR_KIND_INTERNAL_EXTERN) {
                (WH::Any, 16)
            } else {
                let id = match remap {
                    Some(map) => map.get(cid as usize).copied().unwrap_or(u32::MAX),
                    None => cid,
                };
                let composite = types.get(id as usize).map(|info| &info.composite);
                let size = match (kind, composite) {
                    (GC_HDR_KIND_STRUCT, Some(CanonComposite::Struct { total_bytes, .. }))
                        if len == 0 =>
                    {
                        *total_bytes as usize
                    }
                    (GC_HDR_KIND_ARRAY, Some(CanonComposite::Array { elem, .. })) => {
                        (8 + len * elem.store_byte_size() as usize).next_multiple_of(8)
                    }
                    _ => {
                        return Err(Error::msg(
                            "StoreSnapshot invalid canonical GC object header",
                        ));
                    }
                };
                (WH::ExactDefined(TypeIdx(id)), size)
            };
            if size < 8 || !size.is_multiple_of(8) || size > snap.heap_bytes.len() - offset {
                return Err(Error::msg("StoreSnapshot GC object exceeds heap payload"));
            }
            let card_byte = offset + crate::gc::SPACE_START_PAD;
            let card = card_byte / crate::gc::CARD_BYTES;
            if cards.len() <= card {
                cards.resize(card + 1, u16::MAX);
                cards[card] = (card_byte % crate::gc::CARD_BYTES) as u16;
            }
            objects.push(HeapObject {
                offset,
                heap_type,
                array_len: len,
            });
            offset += size;
        }
        if cards != snap.old_card_first_obj {
            return Err(Error::msg(
                "StoreSnapshot GC card index does not match object layout",
            ));
        }
        Ok(Self {
            snap,
            store,
            types,
            remap,
            objects,
            extern_live: snap.extern_entries.iter().map(|&(idx, _)| idx).collect(),
        })
    }

    fn remap_cid(&self, src_cid: u32) -> Option<u32> {
        match self.remap {
            Some(map) => map
                .get(src_cid as usize)
                .copied()
                .filter(|&v| v != u32::MAX),
            None => Some(src_cid),
        }
    }

    fn object_at(&self, off: u64) -> Result<&HeapObject> {
        self.objects
            .binary_search_by_key(&(off as usize), |obj| obj.offset)
            .map(|index| &self.objects[index])
            .map_err(|_| Error::msg("StoreSnapshot reference is outside GC object boundaries"))
    }

    fn reference_type(
        &self,
        word: u64,
        gc_reloc: bool,
        func: Option<FuncRefTarget>,
        expected: WR,
    ) -> Result<WR> {
        let family = heap_family(self.types, expected.heap);
        let is_extern = matches!(family, Some(WH::Extern | WH::NoExtern));
        let is_cont = matches!(family, Some(WH::Cont | WH::NoCont));
        let heap = if let Some(target) = func {
            if gc_reloc {
                return Err(Error::msg(
                    "StoreSnapshot overlapping reference relocations",
                ));
            }
            WH::ExactDefined(TypeIdx(resolve_func_ref(self.store, target)?.canon_type_id))
        } else if gc_reloc {
            let off = word
                .checked_sub(self.snap.source_old_base)
                .ok_or_else(|| Error::msg("StoreSnapshot GC pointer precedes the source heap"))?;
            let ty = self.object_at(off)?.heap_type;
            if is_extern { WH::Extern } else { ty }
        } else if word == 0 {
            match family {
                Some(WH::Extern | WH::NoExtern) => WH::NoExtern,
                Some(WH::Func | WH::NoFunc) => WH::NoFunc,
                Some(WH::Exn | WH::NoExn) => WH::NoExn,
                Some(WH::Cont | WH::NoCont) => WH::NoCont,
                _ => WH::None,
            }
        } else if is_cont {
            if expected.heap == WH::NoCont {
                return Err(Error::msg(
                    "StoreSnapshot non-null ContRef in NoCont reference slot",
                ));
            }
            let (idx, gen_id) = crate::cont::ContArena::decode_handle(word)
                .ok_or_else(|| Error::msg("StoreSnapshot invalid ContRef handle encoding"))?;
            let entry = self
                .snap
                .cont_slots
                .get(idx)
                .filter(|e| gen_id <= e.generation)
                .ok_or_else(|| Error::msg("StoreSnapshot ContRef points outside arena"))?;
            if entry.generation == gen_id {
                if let Some(ref start) = entry.start {
                    let dst_cid = self.remap_cid(start.cont_cid).ok_or_else(|| {
                        Error::msg("StoreSnapshot invalid ContRef canonical type")
                    })?;
                    if !matches!(
                        self.types.get(dst_cid as usize).map(|info| &info.composite),
                        Some(CanonComposite::Cont { .. })
                    ) {
                        return Err(Error::msg(
                            "StoreSnapshot ContRef canonical type is not a continuation type",
                        ));
                    }
                    WH::ExactDefined(TypeIdx(dst_cid))
                } else if let Some(dst_cid) = self.remap_cid(entry.last_cont_cid).filter(|&cid| {
                    matches!(
                        self.types.get(cid as usize).map(|info| &info.composite),
                        Some(CanonComposite::Cont { .. })
                    )
                }) {
                    WH::ExactDefined(TypeIdx(dst_cid))
                } else {
                    // Permanently consumed handle whose original type was dynamically interned:
                    // `entry.slot` is `None` and future allocations strictly bump `generation`.
                    expected.heap
                }
            } else {
                // Permanently consumed handle from an earlier generation (`gen_id < entry.generation`):
                // can never match any live or future slot and always traps `ContinuationAlreadyConsumed`.
                expected.heap
            }
        } else if I31::from_abi_word(word).is_some() {
            WH::I31
        } else if is_extern
            && (is_extern_i31(word)
                || decode_host_extern_slot(word).is_some_and(|idx| {
                    word == encode_host_extern_raw(idx) && self.extern_live.contains(&idx)
                }))
        {
            WH::Extern
        } else {
            return Err(Error::msg(
                "StoreSnapshot invalid or unrelocated reference word",
            ));
        };
        Ok(WR::new(word == 0 && func.is_none(), heap))
    }

    fn check_ref(
        &self,
        word: u64,
        gc_reloc: bool,
        func: Option<FuncRefTarget>,
        ty: WR,
    ) -> Result<()> {
        let actual = self.reference_type(word, gc_reloc, func, ty)?;
        // An externref can use GC-heap addresses; a function reference must
        // instead resolve through a destination StoreFuncRef.
        let has_func_target = heap_family(self.types, actual.heap) == Some(WH::Func);
        if has_func_target != func.is_some() || !ref_type_matches(self.types, actual, ty) {
            return Err(Error::msg("StoreSnapshot reference type mismatch"));
        }
        Ok(())
    }

    fn check_compressed_heap_ref(
        &self,
        bytes: &[u8],
        slot_off: usize,
        storage: GcStorageKind,
        ty: WR,
    ) -> Result<()> {
        let raw = read_u32(bytes, slot_off);
        let is_extern = storage == GcStorageKind::ExternRef;
        let (word, gc_reloc) = if raw == 0 {
            (0u64, false)
        } else if (raw & 1) != 0 {
            if is_extern {
                (GC_EXT_I31_TAG_HI | u64::from(raw), false)
            } else {
                (u64::from(raw), false)
            }
        } else if (raw & 3) == 2 {
            if !is_extern {
                return Err(Error::msg(
                    "StoreSnapshot host ExternRef encoding inside non-extern heap slot",
                ));
            }
            (crate::abi::HOST_EXTERN_TAG_HI | u64::from(raw), false)
        } else if (raw & 3) == 0 {
            let off = (u64::from(raw) << 1)
                .checked_sub(crate::gc::SPACE_START_PAD as u64)
                .ok_or_else(|| {
                    Error::msg("StoreSnapshot compressed GC pointer precedes OLD_A start pad")
                })?;
            (self.snap.source_old_base.wrapping_add(off), true)
        } else {
            unreachable!("raw & 3 is exhaustively covered")
        };
        self.check_ref(word, gc_reloc, None, ty)
    }

    fn check_heap_refs(&self) -> Result<()> {
        let mut patches =
            SnapshotPatches::new(&self.snap.gc_ref_offsets, &self.snap.func_ref_patches);
        let bytes = &self.snap.heap_bytes;
        for obj in &self.objects {
            let offset = obj.offset;
            let Some(cid) = (match obj.heap_type {
                WH::ExactDefined(idx) => Some(idx.0),
                _ => None,
            }) else {
                self.check_ref(
                    read_word(bytes, offset + 8),
                    false,
                    None,
                    WR::new(false, WH::Extern),
                )?;
                continue;
            };
            match &self.types[cid as usize].composite {
                CanonComposite::Struct {
                    fields,
                    descriptor_cid,
                    ..
                } => {
                    if let Some(desc_cid) = *descriptor_cid {
                        self.check_compressed_heap_ref(
                            bytes,
                            offset + 8,
                            GcStorageKind::GcRef,
                            WR::new(false, WH::ExactDefined(TypeIdx(desc_cid))),
                        )?;
                    }
                    for field in fields {
                        if let WV::Ref(ty) = field.wasm_storage.unpacked() {
                            let slot_off = offset + field.offset as usize;
                            if field.storage.is_compressed_ref() {
                                self.check_compressed_heap_ref(bytes, slot_off, field.storage, ty)?;
                            } else {
                                patches.check(self, bytes, 0, slot_off, ty)?;
                            }
                        }
                    }
                }
                CanonComposite::Array {
                    elem, wasm_storage, ..
                } => {
                    if let WV::Ref(ty) = wasm_storage.unpacked() {
                        if elem.is_compressed_ref() {
                            for i in 0..obj.array_len {
                                self.check_compressed_heap_ref(
                                    bytes,
                                    offset + 8 + i * 4,
                                    *elem,
                                    ty,
                                )?;
                            }
                        } else {
                            for i in 0..obj.array_len {
                                patches.check(self, bytes, 0, offset + 8 + i * 8, ty)?;
                            }
                        }
                    }
                }
                CanonComposite::Func { .. } | CanonComposite::Cont { .. } => unreachable!(),
            }
        }
        patches.finish()?;

        for &off in &self.snap.weak_tables_offs {
            let obj = self.object_at(off)?;
            let valid = match obj.heap_type {
                WH::ExactDefined(idx) => {
                    matches!(
                        self.types[idx.0 as usize].composite,
                        CanonComposite::Array { elem: GcStorageKind::GcRef, wasm_storage, .. }
                            if matches!(wasm_storage.unpacked(), WV::Ref(ty) if ty.nullable)
                    ) && obj.array_len.is_multiple_of(2)
                }
                _ => false,
            };
            if !valid {
                return Err(Error::msg("StoreSnapshot invalid WeakMap array"));
            }
        }
        for w in self.snap.weak_refs.iter().filter(|w| w.live) {
            self.object_at(w.owner_off)?;
            self.object_at(w.target_off)?;
        }
        for e in self.snap.ephemerons.iter().filter(|e| e.live) {
            self.object_at(e.owner_off)?;
            self.object_at(e.key_off)?;
            if let SnapshotRootWord::HeapOff(off) = e.value {
                self.object_at(off)?;
            }
        }
        for &word in &self.snap.extra_roots {
            if let SnapshotRootWord::HeapOff(off) = word {
                self.check_ref(
                    self.snap.source_old_base + off,
                    true,
                    None,
                    WR::new(true, WH::Eq),
                )?;
            }
        }
        Ok(())
    }

    fn check_resource_refs(&self) -> Result<()> {
        for (inst, saved) in self.store.instances.iter().zip(&self.snap.instances) {
            let meta = &inst.module.inner.meta;
            let mut patches =
                SnapshotPatches::new(&saved.gc_global_offs, &saved.func_global_patches);
            for &(_, vt, _, off, _) in &meta.defined_globals {
                if off < 0 {
                    continue;
                }
                let vt = ValType::from_module_wasm(
                    &self.store.engine.inner,
                    vt,
                    &inst.module.inner.local_type_to_global_canon,
                )
                .to_wasm();
                if let WV::Ref(ty) = vt {
                    patches.check(self, &saved.ctx_tail, CTX_HEADER_BYTES, off as usize, ty)?;
                }
            }
            patches.finish()?;

            let mut patches = SnapshotPatches::new(&saved.elem_gc_offs, &[]);
            for &(seg, byte_off, count) in &meta.passive_gc_elem_ranges {
                let dropped = meta.elem_dropped_off.is_some_and(|base| {
                    saved.ctx_tail[base as usize + seg as usize - CTX_HEADER_BYTES] != 0
                });
                if dropped {
                    continue;
                }
                // The module metadata describes this buffer's bounds but has no
                // element types. Only a capture can attest to the original types.
                if self.snap.from_wire {
                    return Err(Error::msg(
                        "StoreSnapshot cannot verify serialized passive GC element types",
                    ));
                }
                for i in 0..count as usize {
                    let off = byte_off as usize + i * 8;
                    let word = read_word(&saved.elem_bytes, off);
                    let family = if is_extern_i31(word) || decode_host_extern_slot(word).is_some() {
                        WH::Extern
                    } else {
                        WH::Any
                    };
                    patches.check(self, &saved.elem_bytes, 0, off, WR::new(true, family))?;
                }
            }
            patches.finish()?;
        }
        for (table, saved) in self.store.tables.iter().zip(&self.snap.tables) {
            if table.is_traced != saved.is_traced
                || saved.cur_len > table.desc.max_len
                || u64::from(saved.cur_len) < table.ty.minimum()
                || saved.cur_len as usize > self.store.table_elements_limit
            {
                return Err(Error::msg(
                    "StoreSnapshot table layout or size exceeds destination limits",
                ));
            }
            let ty = table.ty.element().to_wasm();
            if saved.is_traced {
                let mut gc_indices = saved.traced_gc_indices.iter().copied().peekable();
                for (idx, &word) in saved.traced_words.iter().enumerate() {
                    let reloc = gc_indices.next_if_eq(&(idx as u32)).is_some();
                    self.check_ref(word, reloc, None, ty)?;
                }
            } else {
                for &(_, target) in &saved.func_entries {
                    self.check_ref(0, false, Some(target), ty)?;
                }
                for &(_, handle) in &saved.cont_entries {
                    self.check_ref(handle, false, None, ty)?;
                }
                if saved.func_entries.len() + saved.cont_entries.len() != saved.cur_len as usize {
                    self.check_ref(0, false, None, ty)?;
                }
            }
        }
        for (global, saved) in self
            .store
            .standalone_globals
            .iter()
            .zip(&self.snap.standalone_globals)
        {
            if global.is_traced != saved.is_traced {
                return Err(Error::msg(
                    "StoreSnapshot standalone global tracing mismatch",
                ));
            }
            if let WV::Ref(ty) = global._ty.content().to_wasm() {
                self.check_ref(saved.words[0], saved.is_gc_ptr, saved.func_target, ty)?;
            } else if saved.is_gc_ptr || saved.func_target.is_some() {
                return Err(Error::msg(
                    "StoreSnapshot scalar global has a reference relocation",
                ));
            }
        }
        self.check_conts()?;
        Ok(())
    }

    fn check_conts(&self) -> Result<()> {
        let val_type_matches = |sub: WV, sup: WV| match (sub, sup) {
            (WV::Ref(a), WV::Ref(b)) => ref_type_matches(self.types, a, b),
            (a, b) => a == b,
        };
        for sc in &self.snap.cont_slots {
            let Some(ref start) = sc.start else {
                continue;
            };
            let dst_fr = resolve_func_ref(self.store, start.func_target)?;
            let dst_cont_cid = self.remap_cid(start.cont_cid).ok_or_else(|| {
                Error::msg("StoreSnapshot continuation canonical type remap failed")
            })?;
            let dst_cont_fcid = crate::cont::cont_func_cid(self.types, dst_cont_cid)
                .ok_or_else(|| Error::msg("StoreSnapshot continuation type is not a ContType"))?;
            let (orig_params, orig_results) =
                crate::cont::func_params_results(self.types, dst_fr.canon_type_id).ok_or_else(
                    || Error::msg("StoreSnapshot continuation target is not a FuncType"),
                )?;
            let (rem_params, rem_results) =
                crate::cont::func_params_results(self.types, dst_cont_fcid).ok_or_else(|| {
                    Error::msg("StoreSnapshot continuation inner function type invalid")
                })?;
            if start.rets_words as usize != crate::cont::val_types_words(orig_results)
                || rem_params.len() > orig_params.len()
                || orig_results.len() != rem_results.len()
            {
                return Err(Error::msg(
                    "StoreSnapshot continuation signature mismatch against target function",
                ));
            }
            let bound_len = orig_params.len() - rem_params.len();
            let bound_params = &orig_params[..bound_len];
            if start.bound_words.len() != crate::cont::val_types_words(bound_params) {
                return Err(Error::msg(
                    "StoreSnapshot continuation bound_words length mismatch",
                ));
            }
            for (&rem_p, &orig_p) in rem_params.iter().zip(&orig_params[bound_len..]) {
                if !val_type_matches(rem_p, orig_p) {
                    return Err(Error::msg(
                        "StoreSnapshot continuation remaining parameter subtyping mismatch",
                    ));
                }
            }
            for (&orig_r, &rem_r) in orig_results.iter().zip(rem_results.iter()) {
                if !val_type_matches(orig_r, rem_r) {
                    return Err(Error::msg(
                        "StoreSnapshot continuation result subtyping mismatch",
                    ));
                }
            }
            let mut gc_set: HashSet<usize> = start
                .bound_gc_indices
                .iter()
                .map(|&wi| wi as usize)
                .collect();
            let mut func_map: HashMap<usize, FuncRefTarget> = start
                .bound_func_patches
                .iter()
                .map(|&(wi, target)| (wi as usize, target))
                .collect();
            let mut wi = 0usize;
            for &vt in bound_params {
                if let WV::Ref(rt) = vt {
                    self.check_ref(
                        start.bound_words[wi],
                        gc_set.remove(&wi),
                        func_map.remove(&wi),
                        rt,
                    )?;
                }
                wi += crate::cont::val_type_words(vt);
            }
            if !gc_set.is_empty() || !func_map.is_empty() {
                return Err(Error::msg(
                    "StoreSnapshot continuation bound relocation does not name a reference slot",
                ));
            }
        }
        Ok(())
    }
}

struct SnapshotPatches {
    gc: HashSet<usize>,
    funcs: HashMap<usize, FuncRefTarget>,
}

impl SnapshotPatches {
    fn new<T: Copy + TryInto<usize>>(gc: &[T], funcs: &[(T, FuncRefTarget)]) -> Self {
        Self {
            gc: gc.iter().filter_map(|&off| off.try_into().ok()).collect(),
            funcs: funcs
                .iter()
                .filter_map(|&(off, target)| Some((off.try_into().ok()?, target)))
                .collect(),
        }
    }

    fn check(
        &mut self,
        validator: &SnapshotValidator<'_>,
        bytes: &[u8],
        base: usize,
        offset: usize,
        ty: WR,
    ) -> Result<()> {
        validator.check_ref(
            read_word(bytes, offset - base),
            self.gc.remove(&offset),
            self.funcs.remove(&offset),
            ty,
        )
    }

    fn finish(self) -> Result<()> {
        if !self.gc.is_empty() || !self.funcs.is_empty() {
            return Err(Error::msg(
                "StoreSnapshot relocation does not name a reference payload slot",
            ));
        }
        Ok(())
    }
}

pub(crate) fn restore_store_snapshot(
    store: &mut StoreInner,
    snap: &StoreSnapshot,
) -> Result<Vec<OwnedRooted<EqRef>>> {
    restore_store_snapshot_with_externs(store, snap, |_, _| {
        Err(Error::msg(
            "StoreSnapshot contains host ExternRef entries; use restore_snapshot_with_externs",
        ))
    })
}

pub(crate) fn restore_store_snapshot_with_externs<F>(
    store: &mut StoreInner,
    snap: &StoreSnapshot,
    decode_extern: F,
) -> Result<Vec<OwnedRooted<EqRef>>>
where
    F: FnMut(&SnapshotRestoreContext, &[u8]) -> Result<Box<dyn Any + Send + Sync>>,
{
    restore_store_snapshot_inner(
        store,
        snap,
        decode_extern,
        crate::instance::InstanceInitialization::Run,
    )
}

fn restore_store_snapshot_inner<F>(
    store: &mut StoreInner,
    snap: &StoreSnapshot,
    mut decode_extern: F,
    init: crate::instance::InstanceInitialization,
) -> Result<Vec<OwnedRooted<EqRef>>>
where
    F: FnMut(&SnapshotRestoreContext, &[u8]) -> Result<Box<dyn Any + Send + Sync>>,
{
    if store.active_entry_instance.is_some() {
        return Err(Error::msg(
            "cannot restore StoreSnapshot during Wasm execution",
        ));
    }
    if store.conts.has_suspended_fibers() && store.conts.has_dropped_host_pins() {
        let _ = crate::gc::reclaim_unreachable_continuations(store);
    }
    if store.conts.has_suspended_fibers() {
        return Err(Error::msg(
            "cannot restore StoreSnapshot while live suspended stack-switching continuation fibers exist",
        ));
    }
    let pristine = init == crate::instance::InstanceInitialization::Restore;
    store.drain_dropped_owned_roots();
    store.interrupt.restore_all_rw();

    // 1. Validate exact structural compatibility before mutating destination Store state.
    if store.instances.len() != snap.instances.len() {
        return Err(Error::msg(format!(
            "StoreSnapshot instance count mismatch: expected {}, got {}",
            snap.instances.len(),
            store.instances.len()
        )));
    }
    let mut needs_cid_remap = false;
    let mut max_src_cid = 0u32;
    for (inst, sinst) in store.instances.iter().zip(snap.instances.iter()) {
        if inst.module.fingerprint() != sinst.module_fingerprint
            || inst.ctx_buf.len() != sinst.ctx_len
            || sinst.ctx_tail.len().saturating_add(CTX_HEADER_BYTES) != sinst.ctx_len
            || inst.elem_buf_bytes != sinst.elem_buf_bytes
            || (!sinst.elem_bytes.is_empty() && sinst.elem_bytes.len() != sinst.elem_buf_bytes)
            || inst.module.inner.local_canon_to_global.len() != sinst.local_canon_to_global.len()
        {
            return Err(Error::msg(
                "StoreSnapshot module/instance layout does not match destination Store",
            ));
        }
        if inst.module.inner.local_canon_to_global.as_ref()
            != sinst.local_canon_to_global.as_slice()
        {
            needs_cid_remap = true;
        }
        for &src_cid in &sinst.local_canon_to_global {
            max_src_cid = max_src_cid.max(src_cid);
        }
    }
    let cid_remap: Option<Vec<u32>> = if needs_cid_remap {
        const MAX_FLAT_CID_TABLE: usize = 1 << 20;
        let table_len = (max_src_cid as usize).saturating_add(1);
        if table_len > MAX_FLAT_CID_TABLE {
            return Err(Error::msg(
                "StoreSnapshot canonical type remap table exceeds limit",
            ));
        }
        let mut table = vec![u32::MAX; table_len];
        for (inst, sinst) in store.instances.iter().zip(snap.instances.iter()) {
            for (&src_cid, &dst_cid) in sinst
                .local_canon_to_global
                .iter()
                .zip(inst.module.inner.local_canon_to_global.iter())
            {
                let slot = &mut table[src_cid as usize];
                if *slot != u32::MAX && *slot != dst_cid {
                    return Err(Error::msg(
                        "StoreSnapshot inconsistent canonical type remapping",
                    ));
                }
                *slot = dst_cid;
            }
        }
        Some(table)
    } else {
        None
    };
    if store.memories.len() != snap.memories.len()
        || store.shared_memories.len() != snap.shared_memories.len()
        || store.tables.len() != snap.tables.len()
        || store.standalone_globals.len() != snap.standalone_globals.len()
        || store.host_funcs.len() != snap.host_func_canon_types.len()
    {
        return Err(Error::msg(
            "StoreSnapshot resource count does not match destination Store",
        ));
    }
    for (hf, &expected_cid) in store
        .host_funcs
        .iter()
        .zip(snap.host_func_canon_types.iter())
    {
        let mapped_cid = match cid_remap.as_deref() {
            Some(table) => table
                .get(expected_cid as usize)
                .copied()
                .filter(|&v| v != u32::MAX)
                .unwrap_or(expected_cid),
            None => expected_cid,
        };
        if hf.func_ref.canon_type_id != mapped_cid {
            return Err(Error::msg(
                "StoreSnapshot host function signature does not match destination Store",
            ));
        }
    }

    let live_bytes = snap.heap_bytes.len();
    if live_bytes > store.gc.heap_cap {
        return Err(Error::from(GcHeapOutOfMemory::new((), live_bytes as u64)));
    }
    store.sync_type_descs();

    // Fast path for trusted in-memory snapshots captured on this exact Engine with matching
    // destination table/global types and zero canonical type remapping: all internal heap/ref
    // invariants were proven at capture time and `StoreSnapshot` exposes no safe mutation API.
    // Wire snapshots (`from_wire == true`), cross-Engine restores, or mismatched resource types
    // unconditionally execute the full `SnapshotValidator` heap-graph and type-layout checks.
    let trusted_fast_restore = !snap.from_wire
        && snap.source_engine_id == Some(store.engine.inner.id)
        && cid_remap.is_none()
        && store.tables.iter().zip(&snap.tables).all(|(table, saved)| {
            table.is_traced == saved.is_traced
                && saved.expected_elem_ty == Some(table.ty.element().to_wasm())
        })
        && store
            .standalone_globals
            .iter()
            .zip(&snap.standalone_globals)
            .all(|(global, saved)| {
                global.is_traced == saved.is_traced
                    && saved.expected_val_ty == Some(global._ty.content().to_wasm())
            });

    let header_patches: Vec<(usize, u32)> = if trusted_fast_restore {
        for (table, saved) in store.tables.iter().zip(&snap.tables) {
            if saved.cur_len > table.desc.max_len
                || u64::from(saved.cur_len) < table.ty.minimum()
                || saved.cur_len as usize > store.table_elements_limit
            {
                return Err(Error::msg(
                    "StoreSnapshot table layout or size exceeds destination limits",
                ));
            }
        }
        Vec::new()
    } else {
        let validator = SnapshotValidator::new(store, snap, cid_remap.as_deref())?;
        validator.check_heap_refs()?;
        validator.check_resource_refs()?;
        if cid_remap.is_some() {
            validator
                .objects
                .iter()
                .filter_map(|obj| {
                    let WH::ExactDefined(idx) = obj.heap_type else {
                        return None;
                    };
                    let header = read_word(&snap.heap_bytes, obj.offset) as u32;
                    Some((obj.offset, (idx.0 << 3) | (header & 7)))
                })
                .collect()
        } else {
            Vec::new()
        }
    };

    let weak_generations = SnapshotGenerations::new(
        snap.weak_refs.iter().map(|w| w.generation),
        store.gc.weak_refs.iter().map(|w| w.generation),
    );
    let ephemeron_generations = SnapshotGenerations::new(
        snap.ephemerons.iter().map(|e| e.generation),
        store.gc.ephemerons.iter().map(|e| e.generation),
    );
    let restore_ctx = SnapshotRestoreContext {
        store_id: store.id,
        weak: weak_generations,
        ephemerons: ephemeron_generations,
    };
    let mut extern_arena = Vec::new();
    extern_arena.resize_with(snap.extern_arena_len as usize, || ExternArenaSlot {
        data: None,
    });
    for (idx, payload) in &snap.extern_entries {
        extern_arena[*idx as usize].data = Some(decode_extern(&restore_ctx, payload)?);
    }

    // Validate all function targets and perform fallible growth before replacing any heap pointers
    // (zero intermediate patch Vec allocations; instances and host_funcs are immutable during steps 2-6).
    for &(_, target) in &snap.func_ref_patches {
        resolve_func_ref(store, target)?;
    }
    for tbl in &snap.tables {
        for &(_, target) in &tbl.func_entries {
            resolve_func_ref(store, target)?;
        }
    }
    for inst in &snap.instances {
        for &(_, target) in &inst.func_global_patches {
            resolve_func_ref(store, target)?;
        }
    }
    for g in &snap.standalone_globals {
        if let Some(target) = g.func_target {
            resolve_func_ref(store, target)?;
        }
    }
    for sc in &snap.cont_slots {
        if let Some(ref start) = sc.start {
            let dst_fr = resolve_func_ref(store, start.func_target)?;
            for &(_, target) in &start.bound_func_patches {
                resolve_func_ref(store, target)?;
            }
            let dst_cont_cid = match cid_remap.as_deref() {
                Some(table) => table
                    .get(start.cont_cid as usize)
                    .copied()
                    .filter(|&v| v != u32::MAX)
                    .ok_or_else(|| {
                        Error::msg("StoreSnapshot continuation canonical type remap failed")
                    })?,
                None => start.cont_cid,
            };
            let dst_cont_fcid = crate::cont::cont_func_cid(&store.types_snapshot, dst_cont_cid)
                .ok_or_else(|| Error::msg("StoreSnapshot continuation type is not a ContType"))?;
            let (orig_params, _) =
                crate::cont::func_params_results(&store.types_snapshot, dst_fr.canon_type_id)
                    .ok_or_else(|| {
                        Error::msg("StoreSnapshot continuation target is not a FuncType")
                    })?;
            let (rem_params, _) =
                crate::cont::func_params_results(&store.types_snapshot, dst_cont_fcid).ok_or_else(
                    || Error::msg("StoreSnapshot continuation inner function type invalid"),
                )?;
            if rem_params.len() > orig_params.len() {
                return Err(Error::msg(
                    "StoreSnapshot continuation parameter count exceeds target function",
                ));
            }
        }
    }

    for (table, saved) in store.tables.iter_mut().zip(&snap.tables) {
        table.reserve_slots(saved.cur_len as usize)?;
    }
    for (mem, saved) in store.memories.iter().zip(&snap.memories) {
        let page_size = mem.ty.page_size();
        if !saved.len_bytes.is_multiple_of(page_size) {
            return Err(Error::msg(
                "StoreSnapshot linear memory size is not aligned to destination page size",
            ));
        }
        let max_bytes = mem.desc.max_pages.saturating_mul(page_size);
        if saved.len_bytes > max_bytes || saved.len_bytes > store.memory_limit_bytes as u64 {
            return Err(Error::msg(
                "StoreSnapshot linear memory size exceeds destination StoreLimits",
            ));
        }
    }
    let _shared_write_guards =
        crate::memory::SharedMemoryWriteGuards::acquire(&store.shared_memories)?;
    for (sm, saved) in store.shared_memories.iter().zip(&snap.shared_memories) {
        let page_size = sm.ty.page_size();
        if !saved.len_bytes.is_multiple_of(page_size) {
            return Err(Error::msg(
                "StoreSnapshot shared memory size is not aligned to destination page size",
            ));
        }
        let cur_len = sm.desc.len_bytes.load(Ordering::Acquire);
        if cur_len > saved.len_bytes {
            return Err(Error::msg(
                "StoreSnapshot shared memory is smaller than destination SharedMemory (shared memory cannot shrink)",
            ));
        }
        let max_bytes = sm.desc.max_pages.saturating_mul(page_size);
        if saved.len_bytes > max_bytes || saved.len_bytes > store.memory_limit_bytes as u64 {
            return Err(Error::msg(
                "StoreSnapshot shared memory size exceeds destination StoreLimits",
            ));
        }
    }
    for (mem, saved) in store.memories.iter_mut().zip(&snap.memories) {
        let page_size = mem.ty.page_size();
        let cur_len = mem.desc.len_bytes.load(Ordering::Acquire);
        if cur_len < saved.len_bytes {
            let delta_pages = (saved.len_bytes - cur_len) / page_size;
            mem.grow(delta_pages, store.memory_limit_bytes)
                .ok_or_else(|| {
                    Error::msg("StoreSnapshot linear memory size exceeds destination StoreLimits")
                })?;
        }
    }
    for (sm, saved) in store.shared_memories.iter().zip(&snap.shared_memories) {
        let page_size = sm.ty.page_size();
        let cur_len = sm.desc.len_bytes.load(Ordering::Acquire);
        if cur_len < saved.len_bytes {
            let delta_pages = (saved.len_bytes - cur_len) / page_size;
            sm.grow_with_limit_unlocked(delta_pages, store.memory_limit_bytes)?;
        }
    }

    // 2. Prepare destination `OLD_A` and copy + rebase the compacted GC heap.
    let heap_cap = store.gc.heap_cap;
    let nursery_init = store.gc.nursery_init_cap.min(heap_cap);
    if live_bytes > 0 && store.gc.arena_base == 0 {
        store.ensure_gc_initialized()?;
    }
    let new_old_base = if store.gc.arena_base != 0 {
        let target_old_cap = ((live_bytes
            .saturating_mul(2)
            .max(live_bytes.saturating_add(nursery_init))
            .max(store.gc.init_cap)
            + 4095)
            & !4095)
            .min(heap_cap);
        if !store.gc.ensure_old_committed(false, target_old_cap) {
            return Err(Error::from(GcHeapOutOfMemory::new((), live_bytes as u64)));
        }
        // Past the last fallible allocation/commit step: now it is safe to abort any active
        // incremental marking/sweeping state before overwriting `OLD_A`.
        store.gc.abort_incremental_mark();
        // Zero only the potentially dirty `OLD_A` cards and release `OLD_B` so restored Store starts clean.
        if !pristine {
            store.gc.clear_old_a_dirty_cards();
        }
        store.gc.invalidate_host_roots();
        store.gc.shrink_old_space(true, 0);

        let new_old_base = store.gc.old_base(false);
        let delta = new_old_base.wrapping_sub(snap.source_old_base);

        if live_bytes > 0 {
            #[cfg(not(target_os = "linux"))]
            let copied_prefix = 0;
            #[cfg(target_os = "linux")]
            let copied_prefix = snap.cow_backing().map_or(0, |cow| {
                use std::os::fd::AsRawFd;
                let cow_vma_bytes = cow.vma_bytes;
                let cow_heap_bytes = cow_vma_bytes - crate::gc::SPACE_START_PAD;
                if cow_vma_bytes <= store.gc.old_a_commit
                    && cow_heap_bytes <= live_bytes
                    && header_patches.iter().all(|&(off, _)| off >= cow_heap_bytes)
                    && unsafe {
                        store
                            .gc
                            .map_old_a_cow_prefix(cow.fd.as_raw_fd(), cow_vma_bytes)
                    }
                {
                    cow_heap_bytes
                } else {
                    0
                }
            });
            if copied_prefix == 0 {
                unsafe { store.gc.detach_old_a_cow_prefix() };
            }
            if copied_prefix < live_bytes {
                unsafe {
                    std::ptr::copy_nonoverlapping(
                        snap.heap_bytes.as_ptr().add(copied_prefix),
                        (new_old_base as *mut u8).add(copied_prefix),
                        live_bytes - copied_prefix,
                    );
                }
            }
            // Rebase all GC heap pointers with a tight linear pass (`*slot += delta`).
            if delta != 0 {
                for &off in &snap.gc_ref_offsets {
                    let slot = (new_old_base + u64::from(off)) as *mut u64;
                    unsafe {
                        *slot = (*slot).wrapping_add(delta);
                    }
                }
            }
            for &(off, target) in &snap.func_ref_patches {
                let resolved =
                    resolve_func_ref(store, target).unwrap() as *const StoreFuncRef as u64;
                unsafe { *((new_old_base + u64::from(off)) as *mut u64) = resolved };
            }
            for (off, header) in header_patches {
                unsafe { *((new_old_base + off as u64) as *mut u32) = header };
            }
        } else {
            unsafe { store.gc.detach_old_a_cow_prefix() };
        }

        // Track any nursery pages touched by `instantiate_module`'s `init_instance_fn`, then reset Nursery.
        let nursery_base = store.gc.nursery_base();
        if store.state.gc_alloc_ptr > nursery_base {
            let used_pages = crate::gc::page_extent(
                (store.state.gc_alloc_ptr - store.gc.nursery_start() as u64) as usize,
            );
            store.gc.nursery_dirty = store
                .gc
                .nursery_dirty
                .max(used_pages)
                .min(store.gc.nursery_commit);
        }
        store.gc.old_active_is_b = false;
        store.gc.old_alloc_ptr = new_old_base + live_bytes as u64;
        store.gc.old_live_bytes = live_bytes;
        store.gc.old_free_lists.clear();
        store.gc.old_a_dirty = crate::gc::page_extent(crate::gc::SPACE_START_PAD + live_bytes);
        store.gc.old_b_dirty = 0;
        store.gc.old_cap = target_old_cap;
        store
            .gc
            .old_card_first_obj
            .clone_from(&snap.old_card_first_obj);
        store.state.gc_alloc_ptr = nursery_base;
        store.state.gc_alloc_limit = store.gc.nursery_limit();
        new_old_base
    } else {
        store.gc.invalidate_host_roots();
        store.gc.old_live_bytes = 0;
        store.gc.old_free_lists.clear();
        store.gc.old_card_first_obj.clear();
        0u64
    };
    let delta = new_old_base.wrapping_sub(snap.source_old_base);

    // 3. Restore per-instance `ctx_buf` tails (preserving imported-global pointers!) and `elem_buf`.
    let mut saved_imp_stack = [(0i32, 0u64); 16];
    let mut saved_imp_heap: Vec<(i32, u64)> = Vec::new();
    for (inst_idx, sinst) in snap.instances.iter().enumerate() {
        let n_imp_globals = store.instances[inst_idx]
            .module
            .inner
            .meta
            .imported_globals
            .len();
        let mut stack_len = 0usize;
        saved_imp_heap.clear();
        if n_imp_globals > 0 {
            let inst = &store.instances[inst_idx];
            let ctx_ptr = inst.ctx_buf.as_ptr();
            if n_imp_globals <= saved_imp_stack.len() {
                for &(_, _, _, _, off) in &inst.module.inner.meta.imported_globals {
                    if off >= 0 {
                        let ptr = unsafe { *(ctx_ptr.offset(off as isize).cast::<u64>()) };
                        saved_imp_stack[stack_len] = (off, ptr);
                        stack_len += 1;
                    }
                }
            } else {
                saved_imp_heap.reserve(n_imp_globals);
                for &(_, _, _, _, off) in &inst.module.inner.meta.imported_globals {
                    if off >= 0 {
                        let ptr = unsafe { *(ctx_ptr.offset(off as isize).cast::<u64>()) };
                        saved_imp_heap.push((off, ptr));
                    }
                }
            }
        }
        {
            let inst = &mut store.instances[inst_idx];
            inst.ctx_buf[CTX_HEADER_BYTES..].copy_from_slice(&sinst.ctx_tail);
            let ctx_mut = inst.ctx_buf.as_mut_ptr();
            let saved_slice = if !saved_imp_heap.is_empty() {
                saved_imp_heap.as_slice()
            } else {
                &saved_imp_stack[..stack_len]
            };
            for &(off, ptr) in saved_slice {
                unsafe {
                    *(ctx_mut.offset(off as isize).cast::<u64>()) = ptr;
                }
            }
            if delta != 0 {
                for &off in &sinst.gc_global_offs {
                    let slot = unsafe { ctx_mut.offset(off as isize).cast::<u64>() };
                    unsafe {
                        *slot = (*slot).wrapping_add(delta);
                    }
                }
            }
        }
        for &(off, target) in &sinst.func_global_patches {
            let resolved = resolve_func_ref(store, target).unwrap() as *const StoreFuncRef as u64;
            let ctx_mut = store.instances[inst_idx].ctx_buf.as_mut_ptr();
            unsafe {
                *(ctx_mut.offset(off as isize).cast::<u64>()) = resolved;
            }
        }
        let inst = &mut store.instances[inst_idx];
        if !inst.elem_buf.is_null() && !sinst.elem_bytes.is_empty() {
            unsafe {
                std::ptr::copy_nonoverlapping(
                    sinst.elem_bytes.as_ptr(),
                    inst.elem_buf,
                    sinst.elem_bytes.len(),
                );
                if delta != 0 {
                    for &off in &sinst.elem_gc_offs {
                        let slot = inst.elem_buf.add(off as usize).cast::<u64>();
                        *slot = (*slot).wrapping_add(delta);
                    }
                }
            }
        }
        // All restored objects live in OLD_A; immutable roots hold no Young pointers.
        inst.const_roots_may_have_young = false;
    }

    // 4. Restore the private and shared memory contents.
    for (mem, smem) in store.memories.iter_mut().zip(&snap.memories) {
        if !pristine {
            mem.clear_contents();
        }
        let dst = mem.data_mut();
        for (off, page) in &smem.nonzero_pages {
            let copy_len = (dst.len() - *off).min(page.len());
            dst[*off..*off + copy_len].copy_from_slice(&page[..copy_len]);
        }
    }
    for (sm, ssm) in store.shared_memories.iter().zip(&snap.shared_memories) {
        restore_shared_memory_pages(sm, ssm, pristine);
    }
    drop(_shared_write_guards);

    // 5. Replace the table contents and scrub slots beyond the snapshot length.
    for (tbl, saved) in store.tables.iter_mut().zip(&snap.tables) {
        let len = saved.cur_len as usize;
        if let Some(tail) = tbl.storage.get_mut(len..) {
            tail.fill(0);
        }
        tbl.storage.resize(len, 0);
        if saved.is_traced {
            tbl.storage.copy_from_slice(&saved.traced_words);
            for &idx in &saved.traced_gc_indices {
                let slot = &mut tbl.storage[idx as usize];
                *slot = slot.wrapping_add(delta);
            }
        } else {
            tbl.storage.fill(0);
            for &(idx, target) in &saved.func_entries {
                let resolved = resolve_func_ref_parts(&store.instances, &store.host_funcs, target)
                    .unwrap() as *const StoreFuncRef as u64;
                tbl.storage[idx as usize] = resolved;
            }
            for &(idx, handle) in &saved.cont_entries {
                tbl.storage[idx as usize] = handle;
            }
        }
        tbl.desc.cur_len = saved.cur_len;
        tbl.may_have_young = false;
        tbl.update_storage_desc();
    }

    // 6. Restore standalone globals.
    for (g, sg) in store
        .standalone_globals
        .iter_mut()
        .zip(&snap.standalone_globals)
    {
        let mut words = sg.words;
        if sg.is_gc_ptr {
            words[0] = words[0].wrapping_add(delta);
        } else if let Some(target) = sg.func_target {
            words[0] = resolve_func_ref_parts(&store.instances, &store.host_funcs, target).unwrap()
                as *const StoreFuncRef as u64;
        }
        *g.cell = words;
    }

    // 7. Restore WeakMap tables, WeakRefs, Ephemerons, and clear past caught exceptions.
    store.gc.old_weak_tables.clear();
    store.gc.old_weak_table_set.clear();
    store.gc.young_weak_tables.clear();
    if !snap.weak_tables_offs.is_empty() {
        store
            .gc
            .old_weak_tables
            .reserve(snap.weak_tables_offs.len());
        store
            .gc
            .old_weak_table_set
            .reserve(snap.weak_tables_offs.len());
        for &off in &snap.weak_tables_offs {
            let ptr = new_old_base + off;
            if store.gc.old_weak_table_set.insert(ptr) {
                store.gc.old_weak_tables.push(ptr);
            }
        }
    }

    store.gc.weak_refs_free.clone_from(&snap.weak_refs_free);
    for (idx, dst) in store
        .gc
        .weak_refs
        .iter_mut()
        .enumerate()
        .skip(snap.weak_refs.len())
    {
        *dst = WeakRefEntry {
            owner: 0,
            target: 0,
            generation: next_generation(dst.generation),
            live: false,
        };
        store.gc.weak_refs_free.push(idx as u32);
    }
    for (idx, (w, &(_, generation))) in snap.weak_refs.iter().zip(&restore_ctx.weak.0).enumerate() {
        let restored = WeakRefEntry {
            owner: if w.live {
                new_old_base + w.owner_off
            } else {
                0
            },
            target: if w.live {
                new_old_base + w.target_off
            } else {
                0
            },
            generation,
            live: w.live,
        };
        if let Some(dst) = store.gc.weak_refs.get_mut(idx) {
            *dst = restored;
        } else {
            store.gc.weak_refs.push(restored);
        }
    }
    store.gc.snapshot_weak_generations = restore_ctx.weak;

    store.gc.ephemerons_free.clone_from(&snap.ephemerons_free);
    for (idx, dst) in store
        .gc
        .ephemerons
        .iter_mut()
        .enumerate()
        .skip(snap.ephemerons.len())
    {
        *dst = EphemeronEntry {
            owner: 0,
            key: 0,
            value: 0,
            generation: next_generation(dst.generation),
            live: false,
            activated: false,
        };
        store.gc.ephemerons_free.push(idx as u32);
    }
    for (idx, (e, &(_, generation))) in snap
        .ephemerons
        .iter()
        .zip(&restore_ctx.ephemerons.0)
        .enumerate()
    {
        let restored = EphemeronEntry {
            owner: if e.live {
                new_old_base + e.owner_off
            } else {
                0
            },
            key: if e.live { new_old_base + e.key_off } else { 0 },
            value: if e.live {
                match e.value {
                    SnapshotRootWord::Immediate(w) => w,
                    SnapshotRootWord::HeapOff(off) => new_old_base + off,
                }
            } else {
                0
            },
            generation,
            live: e.live,
            activated: false,
        };
        if let Some(dst) = store.gc.ephemerons.get_mut(idx) {
            *dst = restored;
        } else {
            store.gc.ephemerons.push(restored);
        }
    }
    store.gc.snapshot_ephemeron_generations = restore_ctx.ephemerons;
    let old_extern_arena = std::mem::replace(&mut store.gc.extern_arena, extern_arena);
    store.gc.extern_free.clone_from(&snap.extern_free);
    let mut restored_cont_slots = Vec::with_capacity(snap.cont_slots.len());
    for sc in &snap.cont_slots {
        let mapped_last_cid = match cid_remap.as_deref() {
            Some(table) => table
                .get(sc.last_cont_cid as usize)
                .copied()
                .filter(|&v| v != u32::MAX)
                .unwrap_or(u32::MAX),
            None => sc.last_cont_cid,
        };
        let slot = sc.start.as_ref().map(|start| {
            let mapped_cont_cid = match cid_remap.as_deref() {
                Some(table) => table[start.cont_cid as usize],
                None => start.cont_cid,
            };
            let dst_fr = *resolve_func_ref(store, start.func_target).unwrap();
            let mut bound_words = start.bound_words.clone();
            if delta != 0 {
                for &wi in &start.bound_gc_indices {
                    let slot_word = &mut bound_words[wi as usize];
                    *slot_word = slot_word.wrapping_add(delta);
                }
            }
            for &(wi, target) in &start.bound_func_patches {
                let resolved =
                    resolve_func_ref(store, target).unwrap() as *const StoreFuncRef as u64;
                bound_words[wi as usize] = resolved;
            }
            let dst_cont_fcid =
                crate::cont::cont_func_cid(&store.types_snapshot, mapped_cont_cid).unwrap();
            let (orig_params, _) =
                crate::cont::func_params_results(&store.types_snapshot, dst_fr.canon_type_id)
                    .unwrap();
            let (rem_params, _) =
                crate::cont::func_params_results(&store.types_snapshot, dst_cont_fcid).unwrap();
            let bound_len = orig_params.len() - rem_params.len();
            let mut bound_traced_indices = Vec::new();
            let mut bound_cont_indices = Vec::new();
            let mut bound_func_indices = Vec::new();
            let mut bound_exn_indices = Vec::new();
            let mut rel_word = 0usize;
            for &vt in &orig_params[..bound_len] {
                if crate::cont::is_traced_val_type(&store.types_snapshot, vt) {
                    bound_traced_indices.push(rel_word);
                } else if crate::cont::is_cont_val_type(&store.types_snapshot, vt) {
                    bound_cont_indices.push(rel_word);
                } else if crate::cont::is_func_val_type(&store.types_snapshot, vt) {
                    bound_func_indices.push(rel_word);
                } else if crate::cont::is_exn_val_type(vt) {
                    bound_exn_indices.push(rel_word);
                }
                rel_word += crate::cont::val_type_words(vt);
            }
            let bound = if bound_words.is_empty() {
                None
            } else {
                Some(Box::new(crate::cont::ContBoundArgs {
                    words: bound_words,
                    traced_indices: bound_traced_indices,
                    cont_indices: bound_cont_indices,
                    func_indices: bound_func_indices,
                    exn_indices: bound_exn_indices,
                }))
            };
            crate::cont::ContSlot {
                cont_cid: mapped_cont_cid,
                bound,
                body: crate::cont::ContBody::Start {
                    func_ref: dst_fr,
                    rets_words: start.rets_words as usize,
                },
            }
        });
        restored_cont_slots.push(crate::cont::ContSlotEntry {
            generation: sc.generation,
            last_cont_cid: mapped_last_cid,
            slot,
        });
    }
    let restored_cont_free: Vec<usize> = snap.cont_free.iter().map(|&idx| idx as usize).collect();
    store
        .conts
        .replace_from_snapshot(restored_cont_slots, restored_cont_free);
    store.gc.exn_objects.clear();
    store.gc.exn_by_ptr.clear();
    store.state.exn_active_ptr = 0;
    store.pending_exn_ptr = None;
    // Every restored reference points into OLD_A (zero Young Nursery references).
    store.gc.minor_headroom_bumps = 0;
    store.gc.host_roots_may_have_young = false;
    store.gc.weak_refs_may_have_young = false;
    store.gc.ephemerons_may_have_young = false;
    store.gc.exn_objects_may_have_young = false;
    store.stamped_stack_floor = 0;
    store.stamped_instances_len = 0;
    store.stamped_stack_lo = 0;
    store.stamped_stack_hi = 0;
    store.stamped_entry_sp = 0;
    store.stamped_floor_is_os_bound = false;
    store.last_caller_code_range = (0, 0, 0, 0);

    // 8. Reconstruct caller's `OwnedRooted<EqRef>` roots in destination Store.
    let mut out_roots = Vec::with_capacity(snap.extra_roots.len());
    for &rw in &snap.extra_roots {
        let word = match rw {
            SnapshotRootWord::Immediate(w) => w,
            SnapshotRootWord::HeapOff(off) => new_old_base + off,
        };
        out_roots.push(OwnedRooted::<EqRef>::from_abi_word(
            store, word, false, false,
        ));
    }

    drop(old_extern_arena);
    Ok(out_roots)
}

pub(crate) fn rebind_ephemeron(store: &StoreInner, mut entry: GcEphemeron) -> GcEphemeron {
    entry.store_id = store.id;
    entry.generation = store
        .gc
        .snapshot_ephemeron_generations
        .resolve(entry.slot_idx, entry.generation);
    entry
}

pub(crate) fn rebind_weak_ref(store: &StoreInner, mut weak: WeakAnyRef) -> WeakAnyRef {
    weak.store_id = store.id;
    weak.generation = store
        .gc
        .snapshot_weak_generations
        .resolve(weak.slot_idx, weak.generation);
    weak
}

#[cfg(test)]
mod cow_tests {
    use super::*;
    use crate::{Config, Engine, Linker, Module, Store};

    #[test]
    fn leaf_partition_and_linux_cow_snapshot_share_pages_isolate_writes_and_survive_gc() {
        let wasm = wat::parse_str(
            r#"(module
                (type $bytes (array (mut i8)))
                (type $node (struct (field (mut (ref null $bytes))) (field (mut (ref null $node))) (field (mut i32))))
                (global $root (mut (ref null $node)) (ref.null $node))

                (func (export "init")
                    (local $i i32)
                    (local $arr (ref $bytes))
                    (local $n (ref $node))
                    ;; Allocate pointer-bearing structs interleaved with large primitive leaf arrays
                    ;; so Cheney BFS mixes them and only two-zone partitioning produces a CoW prefix.
                    (loop $lp
                        (local.set $arr (array.new $bytes (local.get $i) (i32.const 32768)))
                        (local.set $n (struct.new $node (local.get $arr) (global.get $root) (local.get $i)))
                        (global.set $root (local.get $n))
                        (local.set $i (i32.add (local.get $i) (i32.const 1)))
                        (br_if $lp (i32.lt_u (local.get $i) (i32.const 16)))
                    )
                )

                (func (export "read_head_byte") (param $idx i32) (result i32)
                    (array.get_u $bytes
                        (ref.as_non_null (struct.get $node 0 (ref.as_non_null (global.get $root))))
                        (local.get $idx))
                )

                (func (export "write_head_byte") (param $idx i32) (param $val i32)
                    (array.set $bytes
                        (ref.as_non_null (struct.get $node 0 (ref.as_non_null (global.get $root))))
                        (local.get $idx)
                        (local.get $val))
                )

                (func (export "checksum") (result i32)
                    (local $cur (ref null $node))
                    (local $sum i32)
                    (local.set $cur (global.get $root))
                    (block $done
                        (loop $lp
                            (br_if $done (ref.is_null (local.get $cur)))
                            (local.set $sum
                                (i32.add
                                    (local.get $sum)
                                    (array.get_u $bytes
                                        (ref.as_non_null (struct.get $node 0 (ref.as_non_null (local.get $cur))))
                                        (i32.const 12345))))
                            (local.set $cur (struct.get $node 1 (ref.as_non_null (local.get $cur))))
                            (br $lp)
                        )
                    )
                    (local.get $sum)
                )

                (func (export "drop_head_bytes")
                    (struct.set $node 0 (ref.as_non_null (global.get $root)) (ref.null $bytes))
                )
            )"#,
        )
        .expect("parse wat");

        let mut cfg = Config::new();
        cfg.gc_heap_initial_size(128 * 1024);
        let engine = Engine::new(&cfg).expect("engine");
        let module = Module::new(&engine, &wasm).expect("module");
        let linker: Linker<()> = Linker::new(&engine);
        let pre = linker.instantiate_pre(&module).expect("pre");

        let mut src_store = Store::new(&engine, ());
        let src_inst = pre.instantiate(&mut src_store).expect("inst");
        src_inst
            .get_typed_func::<(), ()>(&mut src_store, "init")
            .unwrap()
            .call(&mut src_store, ())
            .unwrap();
        let expected_sum = src_inst
            .get_typed_func::<(), i32>(&mut src_store, "checksum")
            .unwrap()
            .call(&mut src_store, ())
            .unwrap();
        assert_eq!(expected_sum, (0..16).sum::<i32>());

        let snap = src_store
            .capture_snapshot::<crate::Rooted<EqRef>>(&[])
            .expect("capture");
        // With compressed 32-bit cage pointers, ALL full pages of OLD_A (both the 16 x 32 KiB
        // leaf byte arrays AND the pointer-bearing $node structs!) are relocation-free and CoW-shared.
        let page = crate::memory::host_page_size();
        assert!(snap.gc_ref_offsets.is_empty());
        assert_eq!(
            snap.cow_prefix_bytes(),
            (crate::gc::SPACE_START_PAD + snap.heap_bytes_len()) & !(page - 1),
            "entire page-aligned OLD_A heap must be CoW-shared when no funcrefs exist"
        );
        assert!(
            snap.cow_prefix_bytes() >= 512 * 1024,
            "expected >= 512 KiB CoW prefix, got {}",
            snap.cow_prefix_bytes()
        );
        let cow_heap_end = snap.cow_prefix_bytes() - crate::gc::SPACE_START_PAD;
        assert!(
            snap.gc_ref_offsets
                .iter()
                .all(|&off| (off as usize) >= cow_heap_end),
            "no GC relocation may fall inside the CoW leaf prefix"
        );
        assert!(
            snap.func_ref_patches
                .iter()
                .all(|&(off, _)| (off as usize) >= cow_heap_end),
            "no FuncRef relocation may fall inside the CoW leaf prefix"
        );

        // Wire round-trip must preserve the partitioned layout and CoW eligibility.
        let wire = snap.to_bytes();
        let decoded = StoreSnapshot::from_bytes(&wire).expect("from_bytes");
        assert_eq!(decoded.cow_prefix_bytes(), snap.cow_prefix_bytes());

        // Restore into 16 independent Stores and read every page so pages are faulted in.
        let mut stores = Vec::new();
        for _ in 0..16 {
            let s = Store::new(&engine, ());
            let restored =
                unsafe { snap.instantiate_prepared(s, &pre, None, None, |_, _| unreachable!()) }
                    .expect("restore");
            let mut s = restored.store;
            let inst = restored.first;
            #[cfg(target_os = "linux")]
            assert_eq!(s.inner.gc.old_a_cow_bytes, snap.cow_prefix_bytes());
            let sum = inst
                .get_typed_func::<(), i32>(&mut s, "checksum")
                .unwrap()
                .call(&mut s, ())
                .unwrap();
            assert_eq!(sum, expected_sum);
            stores.push((s, inst));
        }

        // Verify Linux CoW sharing via /proc/self/smaps: total PSS across all 16 CoW VMAs
        // should be roughly 1x the shared prefix (not 16x).
        #[cfg(target_os = "linux")]
        {
            let smaps = std::fs::read_to_string("/proc/self/smaps").expect("read smaps");
            let mut total_cow_pss_kib: usize = 0;
            let mut cow_vmas_found: usize = 0;
            let bases: HashSet<usize> = stores
                .iter()
                .map(|(s, _)| s.inner.gc.old_space_start(false))
                .collect();
            let mut in_cow = false;
            for line in smaps.lines() {
                if let Some((range, _)) = line.split_once(' ')
                    && let Some((lo_hex, _)) = range.split_once('-')
                    && let Ok(lo) = usize::from_str_radix(lo_hex, 16)
                {
                    in_cow = bases.contains(&lo);
                    if in_cow {
                        cow_vmas_found += 1;
                    }
                } else if in_cow
                    && let Some(rest) = line.strip_prefix("Pss:")
                    && let Some(kib) = rest
                        .split_whitespace()
                        .next()
                        .and_then(|s| s.parse::<usize>().ok())
                {
                    total_cow_pss_kib += kib;
                }
            }
            assert_eq!(cow_vmas_found, 16);
            let single_kib = snap.cow_prefix_bytes() / 1024;
            assert!(
                total_cow_pss_kib <= single_kib * 2,
                "expected 16 CoW Stores to share ~{single_kib} KiB total PSS, measured {total_cow_pss_kib} KiB"
            );
        }

        // CoW write isolation: mutating Store 0's leaf array must not change Store 1.
        {
            let (s0, i0) = &mut stores[0];
            i0.get_typed_func::<(i32, i32), ()>(&mut *s0, "write_head_byte")
                .unwrap()
                .call(&mut *s0, (12345, 99))
                .unwrap();
            assert_eq!(
                i0.get_typed_func::<i32, i32>(&mut *s0, "read_head_byte")
                    .unwrap()
                    .call(&mut *s0, 12345)
                    .unwrap(),
                99
            );
        }
        {
            let (s1, i1) = &mut stores[1];
            assert_eq!(
                i1.get_typed_func::<i32, i32>(&mut *s1, "read_head_byte")
                    .unwrap()
                    .call(&mut *s1, 12345)
                    .unwrap(),
                15
            );
        }

        // Dropping a leaf array inside the CoW prefix + running Major GC + re-restoring decoded wire snapshot.
        {
            let (s0, i0) = &mut stores[0];
            i0.get_typed_func::<(), ()>(&mut *s0, "drop_head_bytes")
                .unwrap()
                .call(&mut *s0, ())
                .unwrap();
            s0.gc(None).expect("gc");
            s0.restore_snapshot(&decoded).expect("re-restore decoded");
            assert_eq!(
                i0.get_typed_func::<i32, i32>(&mut *s0, "read_head_byte")
                    .unwrap()
                    .call(&mut *s0, 12345)
                    .unwrap(),
                15
            );
        }
    }

    #[test]
    fn compressed_pointer_graph_segregates_ahead_of_funcref_objects_for_cow() {
        let wasm = wat::parse_str(
            r#"(module
                (type $fn_sig (func (param i32) (result i32)))
                (type $fn_box (struct (field (ref $fn_sig)) (field i32)))
                (type $node (struct
                    (field (mut (ref null $node)))
                    (field (mut (ref null $fn_box)))
                    (field i32)
                    (field i64)
                    (field i64)
                    (field i64)
                    (field i64)
                    (field i64)
                    (field i64)
                    (field i64)))
                (global $root (mut (ref null $node)) (ref.null $node))
                (elem declare func $inc)

                (func $inc (type $fn_sig) (param $x i32) (result i32)
                    (i32.add (local.get $x) (i32.const 1))
                )

                (func (export "init")
                    (local $i i32)
                    (local $fb (ref $fn_box))
                    (local $n (ref $node))
                    ;; Interleave 1024 pointer-bearing $node structs (72 B each = 72 KiB > 64 KiB
                    ;; MIN_COW_SNAPSHOT_BYTES) with 1024 funcref-bearing $fn_box structs so segregation
                    ;; must separate them and rewrite compressed 32-bit pointers across boundaries.
                    (loop $lp
                        (local.set $fb (struct.new $fn_box (ref.func $inc) (local.get $i)))
                        (local.set $n (struct.new $node
                            (global.get $root)
                            (local.get $fb)
                            (local.get $i)
                            (i64.const 1) (i64.const 2) (i64.const 3) (i64.const 4)
                            (i64.const 5) (i64.const 6) (i64.const 7)))
                        (global.set $root (local.get $n))
                        (local.set $i (i32.add (local.get $i) (i32.const 1)))
                        (br_if $lp (i32.lt_u (local.get $i) (i32.const 1024)))
                    )
                )

                (func (export "eval_all") (result i32)
                    (local $cur (ref null $node))
                    (local $sum i32)
                    (local $fb (ref $fn_box))
                    (local.set $cur (global.get $root))
                    (block $done
                        (loop $lp
                            (br_if $done (ref.is_null (local.get $cur)))
                            (local.set $fb (ref.as_non_null (struct.get $node 1 (ref.as_non_null (local.get $cur)))))
                            (local.set $sum
                                (i32.add
                                    (local.get $sum)
                                    (call_ref $fn_sig
                                        (struct.get $fn_box 1 (local.get $fb))
                                        (struct.get $fn_box 0 (local.get $fb)))))
                            (local.set $cur (struct.get $node 0 (ref.as_non_null (local.get $cur))))
                            (br $lp)
                        )
                    )
                    (local.get $sum)
                )
            )"#,
        )
        .expect("parse wat");

        let engine = Engine::default();
        let module = Module::new(&engine, &wasm).expect("module");
        let linker: Linker<()> = Linker::new(&engine);
        let pre = linker.instantiate_pre(&module).expect("pre");

        let mut src_store = Store::new(&engine, ());
        let src_inst = pre.instantiate(&mut src_store).expect("inst");
        src_inst
            .get_typed_func::<(), ()>(&mut src_store, "init")
            .unwrap()
            .call(&mut src_store, ())
            .unwrap();
        let expected: i32 = (0..1024).map(|i| i + 1).sum();
        assert_eq!(
            src_inst
                .get_typed_func::<(), i32>(&mut src_store, "eval_all")
                .unwrap()
                .call(&mut src_store, ())
                .unwrap(),
            expected
        );

        let snap = src_store
            .capture_snapshot::<crate::Rooted<EqRef>>(&[])
            .expect("capture");
        assert!(snap.gc_ref_offsets.is_empty());
        assert_eq!(snap.func_ref_patches.len(), 1024);
        // All 1024 pointer-bearing $node structs (~72 KiB) must land in the CoW prefix ahead of
        // every funcref patch, even though every $node holds compressed GcRefs to both prefix
        // ($node) and suffix ($fn_box)!
        assert!(
            snap.cow_prefix_bytes() >= 72 * 1024,
            "expected >= 72 KiB CoW prefix for pointer-bearing $node structs, got {}",
            snap.cow_prefix_bytes()
        );
        let cow_heap_end = snap.cow_prefix_bytes() - crate::gc::SPACE_START_PAD;
        assert!(
            snap.func_ref_patches
                .iter()
                .all(|&(off, _)| (off as usize) >= cow_heap_end)
        );

        let decoded = StoreSnapshot::from_bytes(&snap.to_bytes()).expect("wire roundtrip");
        assert_eq!(decoded.cow_prefix_bytes(), snap.cow_prefix_bytes());

        let dst = Store::new(&engine, ());
        let restored =
            unsafe { decoded.instantiate_prepared(dst, &pre, None, None, |_, _| unreachable!()) }
                .expect("restore");
        let mut dst = restored.store;
        #[cfg(target_os = "linux")]
        assert_eq!(dst.inner.gc.old_a_cow_bytes, decoded.cow_prefix_bytes());
        assert_eq!(
            restored
                .first
                .get_typed_func::<(), i32>(&mut dst, "eval_all")
                .unwrap()
                .call(&mut dst, ())
                .unwrap(),
            expected
        );
        dst.gc(None).expect("post-restore gc");
        assert_eq!(
            restored
                .first
                .get_typed_func::<(), i32>(&mut dst, "eval_all")
                .unwrap()
                .call(&mut dst, ())
                .unwrap(),
            expected
        );
    }
}
