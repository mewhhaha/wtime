//! Private linear memory (`Memory`) and multi-threaded `SharedMemory` with `atomic.wait`/`notify`.

use std::collections::{HashMap, VecDeque};
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

use crate::abi::StoreMemDesc;
use crate::config::{Engine, PoolMemoryPermit, PooledMemoryReservation};
use crate::error::{Error, Result};
use crate::signal::InterruptHandle;
use crate::types::MemoryType;

pub(crate) fn host_page_size() -> usize {
    static PAGE_SIZE: std::sync::OnceLock<usize> = std::sync::OnceLock::new();
    *PAGE_SIZE.get_or_init(|| {
        #[cfg(unix)]
        {
            let size = unsafe { libc::sysconf(libc::_SC_PAGESIZE) };
            assert!(size > 0);
            size as usize
        }
        #[cfg(windows)]
        {
            crate::os_windows::page_size()
        }
    })
}

/// Discard or zero exclusive, page-aligned anonymous RW pages while keeping the range committed
/// and writable. A subsequent read must return zero even when the OS cannot satisfy a discard
/// request.
///
/// On Windows, pages that must remain committed and writable are zeroed in place rather than
/// `MEM_DECOMMIT` + `MEM_COMMIT`, so resetting can never fail or abort under commit pressure.
/// Paths that leave pages inaccessible (such as returning unused regions to a warm pool) use
/// `os_windows::decommit_pages` directly.
pub(crate) unsafe fn reset_private_pages(ptr: *mut std::ffi::c_void, len: usize) {
    if len == 0 {
        return;
    }
    #[cfg(target_os = "linux")]
    if unsafe { libc::madvise(ptr, len, libc::MADV_DONTNEED) } == 0 {
        return;
    }
    #[cfg(target_os = "macos")]
    if unsafe {
        libc::mmap(
            ptr,
            len,
            libc::PROT_READ | libc::PROT_WRITE,
            libc::MAP_FIXED | libc::MAP_PRIVATE | libc::MAP_ANONYMOUS,
            -1,
            0,
        )
    } != libc::MAP_FAILED
    {
        return;
    }
    unsafe { std::ptr::write_bytes(ptr.cast::<u8>(), 0, len) };
}

pub const WASM_PAGE_BYTES: u64 = 65_536;
/// Virtual address reservation for private Wasm32 memories (4 GiB + 32 MiB guard).
const PRIVATE_RESERVE_BYTES: usize = (1usize << 32) + (32usize << 20);
/// Default memory cap when no explicit maximum is declared on a 32-bit memory (65,536 pages = 4 GiB).
const MAX_MEM32_PAGES: u64 = 65_536;

// Linux supports zero-copy page aliases of shareable anonymous mappings.
#[cfg(target_os = "linux")]
const ALIAS_MAPPING_FLAGS: libc::c_int = libc::MAP_SHARED | libc::MAP_NORESERVE;
#[cfg(all(unix, not(target_os = "linux")))]
const ALIAS_MAPPING_FLAGS: libc::c_int = libc::MAP_PRIVATE;

/// An optional aggregate cap on committed linear memory bytes. Clones share the same
/// counter. Imports and buffer views keep the original backing's charge.
#[derive(Clone, Debug)]
pub struct LinearMemoryBudget(Arc<BudgetState>);

#[derive(Debug)]
struct BudgetState {
    limit: usize,
    used: AtomicUsize,
}

impl LinearMemoryBudget {
    /// Create a budget measured in bytes for new Wasm memory allocations.
    pub fn new(limit: usize) -> Self {
        Self(Arc::new(BudgetState {
            limit,
            used: AtomicUsize::new(0),
        }))
    }

    /// Committed bytes currently charged to this budget.
    pub fn used(&self) -> usize {
        self.0.used.load(Ordering::Relaxed)
    }
}

#[derive(Debug)]
struct BackingCharge {
    budget: LinearMemoryBudget,
    bytes: AtomicUsize,
}

impl Drop for BackingCharge {
    fn drop(&mut self) {
        self.budget
            .0
            .used
            .fetch_sub(*self.bytes.get_mut(), Ordering::Relaxed);
    }
}

#[derive(Clone, Default, Debug)]
struct MemoryAccount(Option<Arc<BackingCharge>>);

impl MemoryAccount {
    fn new(budget: Option<&LinearMemoryBudget>) -> Self {
        Self(budget.map(|budget| {
            Arc::new(BackingCharge {
                budget: budget.clone(),
                bytes: AtomicUsize::new(0),
            })
        }))
    }

    fn reserve(&self, bytes: usize) -> Result<MemoryReservation<'_>> {
        if let Some(charge) = &self.0 {
            let budget = &charge.budget.0;
            budget
                .used
                .try_update(Ordering::Relaxed, Ordering::Relaxed, |used| {
                    used.checked_add(bytes)
                        .filter(|&total| total <= budget.limit)
                })
                .map_err(|_| Error::msg("aggregate linear memory budget exceeded"))?;
        }
        Ok(MemoryReservation {
            account: self,
            bytes,
        })
    }
}

struct MemoryReservation<'a> {
    account: &'a MemoryAccount,
    bytes: usize,
}

impl MemoryReservation<'_> {
    fn commit(mut self) {
        if let Some(charge) = &self.account.0 {
            charge.bytes.fetch_add(self.bytes, Ordering::Relaxed);
        }
        self.bytes = 0;
    }
}

impl Drop for MemoryReservation<'_> {
    fn drop(&mut self) {
        if self.bytes != 0
            && let Some(charge) = &self.account.0
        {
            charge
                .budget
                .0
                .used
                .fetch_sub(self.bytes, Ordering::Relaxed);
        }
    }
}

/// Owned private linear memory mapping (lives inside `StoreInner::memories`).
pub(crate) struct PrivateMemoryData {
    pub(crate) ty: MemoryType,
    /// Stable heap-boxed `StoreMemDesc` referenced directly by `Ctx + OFF_MEM_RESERVE_BYTES` and `OFF_STORE_MEM_DESCS`.
    pub(crate) desc: Box<StoreMemDesc>,
    /// Total `mmap`ped virtual bytes (`>= max_pages * page_size`).
    pub(crate) reserve_bytes: usize,
    /// Currently committed RW OS-page-aligned bytes (`>= desc.len_bytes`).
    pub(crate) committed_bytes: usize,
    /// Interrupt handle for unregistering on drop and updating committed range on grow.
    pub(crate) interrupt: InterruptHandle,
    #[cfg(target_os = "linux")]
    aliasable: bool,
    account: MemoryAccount,
    view_generation: Option<Arc<AtomicBool>>,
    pool_permit: Option<PoolMemoryPermit>,
    mpk_pkey: Option<u8>,
}

impl PrivateMemoryData {
    pub(crate) fn new(
        ty: MemoryType,
        max_bytes_limit: usize,
        interrupt: InterruptHandle,
        aliasable: bool,
        budget: Option<&LinearMemoryBudget>,
        pool_permit: Option<PoolMemoryPermit>,
        mpk_pkey: Option<u8>,
    ) -> Result<Self> {
        if ty.is_shared() {
            return Err(Error::msg(
                "PrivateMemoryData cannot hold a shared memory; use SharedMemory",
            ));
        }
        let page_bytes = ty.page_size();
        let init_bytes = ty
            .minimum()
            .checked_mul(page_bytes)
            .ok_or_else(|| Error::msg("memory initial byte size overflow"))?;
        if init_bytes as usize > max_bytes_limit {
            return Err(Error::msg(format!(
                "memory initial size ({init_bytes} B) exceeds Store limit ({max_bytes_limit} B)"
            )));
        }
        let os_page = host_page_size();
        let init_bytes_usize = usize::try_from(init_bytes)
            .map_err(|_| Error::msg("memory size exceeds host address space"))?;
        let init_commit = if init_bytes_usize == 0 {
            0
        } else {
            init_bytes_usize
                .checked_add(os_page - 1)
                .ok_or_else(|| Error::msg("memory commit size overflow"))?
                & !(os_page - 1)
        };
        let account = MemoryAccount::new(budget);
        let charge = account.reserve(init_commit)?;
        let max_cap_pages = if ty.is_64() {
            let min_default = if page_bytes == 1 {
                u32::MAX as u64
            } else {
                MAX_MEM32_PAGES
            };
            (max_bytes_limit as u64 / page_bytes).max(min_default)
        } else if page_bytes == 1 {
            u32::MAX as u64
        } else {
            MAX_MEM32_PAGES
        };
        let eff_max_pages = ty.maximum().unwrap_or(max_cap_pages).min(max_cap_pages);
        let needed_reserve = (eff_max_pages as usize)
            .saturating_mul(page_bytes as usize)
            .saturating_add(32 << 20);
        let reserve_bytes = needed_reserve.max(PRIVATE_RESERVE_BYTES);

        // Reuse a scrubbed warm reservation from the Engine pool when eligible
        // (never recycle `MAP_SHARED` aliasable mappings, which may have external view aliases).
        let (base, reused_from_pool, prev_rw_bytes): (*mut std::ffi::c_void, bool, usize) =
            if !aliasable
                && reserve_bytes == PRIVATE_RESERVE_BYTES
                && let Some(ref permit) = pool_permit
                && let Some(mut slot) = permit.pop_warm(reserve_bytes)
            {
                let ptr = slot.base.cast::<std::ffi::c_void>();
                let prev_rw = slot.resident_rw_bytes;
                slot.base = std::ptr::null_mut();
                slot.reserve_bytes = 0;
                slot.resident_rw_bytes = 0;
                (ptr, true, prev_rw)
            } else {
                #[cfg(unix)]
                let ptr = {
                    // SAFETY: Reserve `PROT_NONE` anonymous private address space (zero physical RAM committed).
                    let p = unsafe {
                        libc::mmap(
                            std::ptr::null_mut(),
                            reserve_bytes,
                            libc::PROT_NONE,
                            libc::MAP_ANONYMOUS
                                | if aliasable {
                                    ALIAS_MAPPING_FLAGS
                                } else {
                                    libc::MAP_PRIVATE
                                },
                            -1,
                            0,
                        )
                    };
                    if p == libc::MAP_FAILED {
                        return Err(Error::msg(
                            "failed to reserve virtual address space for linear memory",
                        ));
                    }
                    p
                };
                #[cfg(windows)]
                let ptr = {
                    let p = unsafe { crate::os_windows::reserve_region(reserve_bytes) };
                    if p.is_null() {
                        return Err(Error::msg(
                            "failed to reserve virtual address space for linear memory",
                        ));
                    }
                    p
                };
                (ptr, false, 0)
            };
        #[cfg(target_os = "linux")]
        if !reused_from_pool && init_bytes <= 1024 * 1024 {
            // Keep the first 1 MiB on 4 KiB base pages so small/sparse linear memories
            // avoid 2 MiB THP inflation while larger grown regions still benefit from THP.
            let nohp_len = (1024 * 1024).min(reserve_bytes);
            unsafe {
                let _ = libc::madvise(base, nohp_len, libc::MADV_NOHUGEPAGE);
            }
        }
        #[cfg(not(target_os = "linux"))]
        let _ = reused_from_pool;
        if init_commit > 0 || prev_rw_bytes > 0 {
            crate::mpk::ensure_host_access(mpk_pkey);
            #[cfg(unix)]
            let commit_ok = unsafe {
                if let Some(pkey) = mpk_pkey {
                    let rw_ok = if init_commit > 0 {
                        crate::mpk::pkey_mprotect(
                            base,
                            init_commit,
                            libc::PROT_READ | libc::PROT_WRITE,
                            pkey,
                        ) == 0
                    } else {
                        true
                    };
                    let trim_ok = if prev_rw_bytes > init_commit {
                        libc::mprotect(
                            base.cast::<u8>().add(init_commit).cast(),
                            prev_rw_bytes - init_commit,
                            libc::PROT_NONE,
                        ) == 0
                    } else {
                        true
                    };
                    rw_ok && trim_ok
                } else if init_commit == prev_rw_bytes {
                    // Warm pooled reservation already has exact zeroed RW prefix `[0..init_commit)`.
                    true
                } else if init_commit > prev_rw_bytes {
                    libc::mprotect(
                        base.cast::<u8>().add(prev_rw_bytes).cast(),
                        init_commit - prev_rw_bytes,
                        libc::PROT_READ | libc::PROT_WRITE,
                    ) == 0
                } else {
                    libc::mprotect(
                        base.cast::<u8>().add(init_commit).cast(),
                        prev_rw_bytes - init_commit,
                        libc::PROT_NONE,
                    ) == 0
                }
            };
            #[cfg(windows)]
            let commit_ok = if init_commit > 0 {
                unsafe { crate::os_windows::commit_rw_pages(base, init_commit) }
            } else {
                true
            };
            if !commit_ok {
                #[cfg(unix)]
                unsafe {
                    let _ = libc::munmap(base, reserve_bytes);
                }
                #[cfg(windows)]
                unsafe {
                    let _ = crate::os_windows::release_region(base);
                }
                return Err(Error::msg("failed to commit initial linear memory pages"));
            }
            interrupt.set_region(base as usize, init_commit);
        }
        let flags = if ty.is_64() { 2 } else { 0 };
        let desc = Box::new(StoreMemDesc {
            base: base.cast::<u8>(),
            len_bytes: AtomicU64::new(init_bytes),
            max_pages: eff_max_pages,
            flags,
        });
        charge.commit();
        Ok(Self {
            ty,
            desc,
            account,
            reserve_bytes,
            committed_bytes: init_commit,
            interrupt,
            #[cfg(target_os = "linux")]
            aliasable,
            view_generation: None,
            pool_permit,
            mpk_pkey,
        })
    }

    pub(crate) fn grow(&mut self, delta_pages: u64, max_bytes_limit: usize) -> Option<u64> {
        let page_bytes = self.ty.page_size();
        let cur_bytes = self.desc.len_bytes.load(Ordering::Acquire);
        let cur_pages = cur_bytes / page_bytes;

        let new_pages = cur_pages.checked_add(delta_pages)?;
        if new_pages > self.desc.max_pages {
            return None;
        }
        let new_bytes = new_pages.checked_mul(page_bytes)?;
        let new_bytes_usize = usize::try_from(new_bytes).ok()?;
        if new_bytes_usize > max_bytes_limit || new_bytes_usize > self.reserve_bytes {
            return None;
        }
        let os_page = host_page_size();
        let target_commit = if new_bytes_usize == 0 {
            0
        } else {
            new_bytes_usize.checked_add(os_page - 1)? & !(os_page - 1)
        };
        if target_commit > self.reserve_bytes {
            return None;
        }
        let prev_committed = self.committed_bytes;
        if target_commit > prev_committed {
            let added = target_commit - prev_committed;
            let charge = self.account.reserve(added).ok()?;
            crate::mpk::ensure_host_access(self.mpk_pkey);
            // SAFETY: Within the reserved virtual range `[base, base + reserve_bytes)`.
            #[cfg(unix)]
            let commit_ok = unsafe {
                if let Some(pkey) = self.mpk_pkey {
                    crate::mpk::pkey_mprotect(
                        self.desc.base.add(prev_committed).cast(),
                        added,
                        libc::PROT_READ | libc::PROT_WRITE,
                        pkey,
                    )
                } else {
                    libc::mprotect(
                        self.desc.base.add(prev_committed).cast(),
                        added,
                        libc::PROT_READ | libc::PROT_WRITE,
                    )
                }
            } == 0;
            #[cfg(windows)]
            let commit_ok = unsafe {
                crate::os_windows::commit_rw_pages(self.desc.base.add(prev_committed).cast(), added)
            };
            if !commit_ok {
                return None;
            }
            charge.commit();
            self.committed_bytes = target_commit;
            self.interrupt
                .set_region(self.desc.base as usize, self.committed_bytes);
        }
        // Defensively zero any newly exposed bytes inside a previously committed OS page
        // (possible when `page_size_log2 == 0` grows across sub-page boundaries).
        let zero_end = new_bytes_usize.min(prev_committed);
        if zero_end > cur_bytes as usize {
            unsafe {
                std::ptr::write_bytes(
                    self.desc.base.add(cur_bytes as usize),
                    0,
                    zero_end - cur_bytes as usize,
                );
            }
        }
        self.desc.len_bytes.store(new_bytes, Ordering::Release);
        if let Some(generation) = self.view_generation.take() {
            generation.store(false, Ordering::Release);
        }
        Some(cur_pages)
    }

    #[cfg(not(target_os = "linux"))]
    pub(crate) fn fixed_view(&mut self) -> Result<PrivateMemoryView> {
        Err(Error::msg("native memory views require Linux"))
    }

    #[cfg(target_os = "linux")]
    pub(crate) fn fixed_view(&mut self) -> Result<PrivateMemoryView> {
        if !self.aliasable {
            return Err(Error::msg(
                "private memory views are disabled on this Engine",
            ));
        }
        let len = self.committed_bytes;
        let base = if len == 0 {
            0
        } else {
            // A second mapping pins these physical pages independently of Store lifetime.
            let p = unsafe { libc::mremap(self.desc.base.cast(), 0, len, libc::MREMAP_MAYMOVE) };
            if p == libc::MAP_FAILED {
                return Err(Error::msg(format!(
                    "creating private memory view: {}",
                    std::io::Error::last_os_error()
                )));
            }
            p as usize
        };
        let generation = self
            .view_generation
            .get_or_insert_with(|| Arc::new(AtomicBool::new(true)))
            .clone();
        Ok(PrivateMemoryView(Arc::new(PrivateViewMapping {
            account: self.account.clone(),
            base,
            len,
            generation,
        })))
    }

    pub(crate) fn clear_contents(&mut self) {
        if self.committed_bytes == 0 {
            return;
        }
        crate::mpk::ensure_host_access(self.mpk_pkey);
        // DONTNEED drops private pages, but shared anonymous mappings retain
        // their backing contents. REMOVE punches holes in that Linux backing.
        #[cfg(target_os = "linux")]
        if self.aliasable {
            if unsafe {
                libc::madvise(
                    self.desc.base.cast(),
                    self.committed_bytes,
                    libc::MADV_REMOVE,
                )
            } != 0
            {
                self.data_mut().fill(0);
            }
            return;
        }
        unsafe { reset_private_pages(self.desc.base.cast(), self.committed_bytes) };
    }

    #[inline]
    pub(crate) fn data(&self) -> &[u8] {
        let len = self.desc.len_bytes.load(Ordering::Acquire) as usize;
        if len == 0 {
            &[]
        } else {
            crate::mpk::ensure_host_access(self.mpk_pkey);
            // SAFETY: `[base, base + len)` is committed RW memory owned by this Store.
            unsafe { std::slice::from_raw_parts(self.desc.base, len) }
        }
    }

    #[inline]
    pub(crate) fn data_mut(&mut self) -> &mut [u8] {
        let len = self.desc.len_bytes.load(Ordering::Acquire) as usize;
        if len == 0 {
            &mut []
        } else {
            crate::mpk::ensure_host_access(self.mpk_pkey);
            // SAFETY: Exclusive `&mut self` guarantees no concurrent Wasm execution.
            unsafe { std::slice::from_raw_parts_mut(self.desc.base, len) }
        }
    }
}

impl Drop for PrivateMemoryData {
    fn drop(&mut self) {
        if !self.desc.base.is_null() {
            let base = self.desc.base;
            self.desc.base = std::ptr::null_mut();
            self.interrupt.remove_region(base as usize);
            #[cfg(target_os = "linux")]
            let is_aliasable = self.aliasable;
            #[cfg(not(target_os = "linux"))]
            let is_aliasable = false;
            // Scrub committed pages and return the `4 GiB + 32 MiB` reservation to the Engine
            // pool BEFORE `self.pool_permit` drops and releases the active-memory slot count.
            if !is_aliasable
                && self.reserve_bytes == PRIVATE_RESERVE_BYTES
                && let Some(ref permit) = self.pool_permit
                && permit.has_warm_room()
            {
                #[cfg(unix)]
                let (clean_ok, resident_rw_bytes) = if self.committed_bytes > 0 {
                    let os_page = host_page_size();
                    let keep = if self.mpk_pkey.is_none() {
                        (permit.memory_keep_resident() & !(os_page - 1)).min(self.committed_bytes)
                    } else {
                        0
                    };
                    // Only re-enable RW via `mprotect` if an interrupt actually protected pages;
                    // otherwise `[0..committed_bytes)` is already RW.
                    let rw_ok = if self.interrupt.ever_protected() {
                        unsafe {
                            libc::mprotect(
                                base.cast(),
                                self.committed_bytes,
                                libc::PROT_READ | libc::PROT_WRITE,
                            ) == 0
                        }
                    } else {
                        true
                    };
                    if rw_ok {
                        crate::mpk::ensure_host_access(self.mpk_pkey);
                        if keep > 0 {
                            // Zero the warm resident prefix in userspace (zero syscalls/TLB shootdowns).
                            unsafe { std::ptr::write_bytes(base, 0, keep) };
                            let tail = self.committed_bytes - keep;
                            if tail > 0 {
                                let tail_ptr = unsafe { base.add(keep) };
                                unsafe { reset_private_pages(tail_ptr.cast(), tail) };
                                let rc = unsafe {
                                    libc::mprotect(tail_ptr.cast(), tail, libc::PROT_NONE)
                                };
                                (rc == 0, keep)
                            } else {
                                (true, keep)
                            }
                        } else {
                            unsafe { reset_private_pages(base.cast(), self.committed_bytes) };
                            let rc = unsafe {
                                if self.mpk_pkey.is_some() {
                                    crate::mpk::pkey_mprotect(
                                        base.cast(),
                                        self.committed_bytes,
                                        libc::PROT_NONE,
                                        0,
                                    )
                                } else {
                                    libc::mprotect(
                                        base.cast(),
                                        self.committed_bytes,
                                        libc::PROT_NONE,
                                    )
                                }
                            };
                            (rc == 0, 0)
                        }
                    } else {
                        (false, 0)
                    }
                } else {
                    (true, 0)
                };
                #[cfg(windows)]
                let (clean_ok, resident_rw_bytes) = if self.committed_bytes > 0 {
                    // `MEM_DECOMMIT` works even on `PAGE_NOACCESS` pages, drops physical RAM +
                    // commit charge, restores inaccessible guard semantics, and guarantees zero
                    // pages on next `MEM_COMMIT`.
                    (
                        unsafe {
                            crate::os_windows::decommit_pages(base.cast(), self.committed_bytes)
                        },
                        0,
                    )
                } else {
                    (true, 0)
                };
                if clean_ok {
                    permit.push_warm(PooledMemoryReservation {
                        base,
                        reserve_bytes: self.reserve_bytes,
                        resident_rw_bytes,
                    });
                    return;
                }
            }
            // SAFETY: Matches reservation in `PrivateMemoryData::new`.
            #[cfg(unix)]
            unsafe {
                let _ = libc::munmap(base.cast(), self.reserve_bytes);
            }
            #[cfg(windows)]
            unsafe {
                let _ = crate::os_windows::release_region(base.cast());
            }
        }
    }
}

// =========================================================================
// SharedMemory (Wasm Threads: shared across Stores & OS threads)
// =========================================================================

struct Waiter {
    notified: Mutex<bool>,
    cv: Condvar,
}

#[derive(Default)]
struct SnapshotRwState {
    readers: usize,
    writer: bool,
    writers_waiting: usize,
}

/// Owned, reader-reentrant read/write lock serializing `StoreSnapshot` capture/restore
/// (exclusive writer) against concurrent guest Wasm execution and safe `SharedMemory` operations
/// (shared readers) so snapshot copies never race with atomic accesses of incompatible widths.
pub(crate) struct SnapshotRwLock {
    state: Mutex<SnapshotRwState>,
    cv: Condvar,
}

thread_local! {
    static HELD_SHARED_READ_LOCKS: std::cell::RefCell<Vec<(usize, usize)>> =
        const { std::cell::RefCell::new(Vec::new()) };
}

impl SnapshotRwLock {
    fn new() -> Self {
        Self {
            state: Mutex::new(SnapshotRwState::default()),
            cv: Condvar::new(),
        }
    }

    #[inline]
    fn addr(&self) -> usize {
        self as *const Self as usize
    }

    fn is_read_held_by_current_thread(&self) -> bool {
        let addr = self.addr();
        HELD_SHARED_READ_LOCKS.with(|cell| cell.borrow().iter().any(|(a, _)| *a == addr))
    }

    fn lock_read(&self) {
        let addr = self.addr();
        let already_held = HELD_SHARED_READ_LOCKS.with(|cell| {
            let mut held = cell.borrow_mut();
            if let Some((_, depth)) = held.iter_mut().find(|(a, _)| *a == addr) {
                *depth += 1;
                true
            } else {
                false
            }
        });
        if already_held {
            return;
        }
        let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
        while st.writer || st.writers_waiting > 0 {
            st = self.cv.wait(st).unwrap_or_else(|e| e.into_inner());
        }
        st.readers += 1;
        drop(st);
        HELD_SHARED_READ_LOCKS.with(|cell| {
            cell.borrow_mut().push((addr, 1));
        });
    }

    fn unlock_read(&self) {
        let addr = self.addr();
        let release_lock = HELD_SHARED_READ_LOCKS.with(|cell| {
            let mut held = cell.borrow_mut();
            if let Some(pos) = held.iter().position(|(a, _)| *a == addr) {
                if held[pos].1 > 1 {
                    held[pos].1 -= 1;
                    return false;
                }
                held.swap_remove(pos);
                true
            } else {
                false
            }
        });
        if release_lock {
            let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
            st.readers = st.readers.saturating_sub(1);
            if st.readers == 0 {
                self.cv.notify_all();
            }
        }
    }

    fn lock_write(&self) -> Result<()> {
        if self.is_read_held_by_current_thread() {
            return Err(Error::msg(
                "cannot capture or restore StoreSnapshot while a SharedMemory is actively accessed on the same thread",
            ));
        }
        let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
        st.writers_waiting += 1;
        while st.writer || st.readers > 0 {
            st = self.cv.wait(st).unwrap_or_else(|e| e.into_inner());
        }
        st.writers_waiting -= 1;
        st.writer = true;
        Ok(())
    }

    fn unlock_write(&self) {
        let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
        st.writer = false;
        self.cv.notify_all();
    }
}

struct SnapshotReadGuard<'a>(&'a SnapshotRwLock);

impl<'a> SnapshotReadGuard<'a> {
    #[inline]
    fn enter(lock: &'a SnapshotRwLock) -> Self {
        lock.lock_read();
        Self(lock)
    }
}

impl Drop for SnapshotReadGuard<'_> {
    #[inline]
    fn drop(&mut self) {
        self.0.unlock_read();
    }
}

/// Owned shared read guards over a Store's deduplicated, address-ordered `SharedMemoryInner`s.
/// Zero allocation and zero synchronization overhead when `shared_memories.is_empty()`.
pub(crate) struct SharedMemoryReadGuards(Vec<Arc<SharedMemoryInner>>);

impl SharedMemoryReadGuards {
    #[inline]
    pub(crate) fn acquire(shared_memories: &[Arc<SharedMemoryInner>]) -> Self {
        if shared_memories.is_empty() {
            return Self(Vec::new());
        }
        Self::acquire_slow(shared_memories)
    }

    #[cold]
    fn acquire_slow(shared_memories: &[Arc<SharedMemoryInner>]) -> Self {
        let mut sorted: Vec<Arc<SharedMemoryInner>> = shared_memories.to_vec();
        sorted.sort_unstable_by_key(|sm| Arc::as_ptr(sm) as usize);
        sorted.dedup_by_key(|sm| Arc::as_ptr(sm) as usize);
        for sm in &sorted {
            sm.snapshot_rwlock.lock_read();
        }
        Self(sorted)
    }
}

impl Drop for SharedMemoryReadGuards {
    #[inline]
    fn drop(&mut self) {
        if !self.0.is_empty() {
            for sm in self.0.iter().rev() {
                sm.snapshot_rwlock.unlock_read();
            }
        }
    }
}

/// Owned exclusive write guards over a Store's deduplicated, address-ordered `SharedMemoryInner`s
/// used during `StoreSnapshot` capture and restore.
pub(crate) struct SharedMemoryWriteGuards(Vec<Arc<SharedMemoryInner>>);

impl SharedMemoryWriteGuards {
    pub(crate) fn acquire(shared_memories: &[Arc<SharedMemoryInner>]) -> Result<Self> {
        if shared_memories.is_empty() {
            return Ok(Self(Vec::new()));
        }
        let mut sorted: Vec<Arc<SharedMemoryInner>> = shared_memories.to_vec();
        sorted.sort_unstable_by_key(|sm| Arc::as_ptr(sm) as usize);
        sorted.dedup_by_key(|sm| Arc::as_ptr(sm) as usize);
        for sm in &sorted {
            if sm.snapshot_rwlock.is_read_held_by_current_thread() {
                return Err(Error::msg(
                    "cannot capture or restore StoreSnapshot while a SharedMemory is actively accessed on the same thread",
                ));
            }
        }
        let mut acquired: Vec<Arc<SharedMemoryInner>> = Vec::with_capacity(sorted.len());
        for sm in sorted {
            if let Err(err) = sm.snapshot_rwlock.lock_write() {
                for prev in acquired.iter().rev() {
                    prev.snapshot_rwlock.unlock_write();
                }
                return Err(err);
            }
            acquired.push(sm);
        }
        Ok(Self(acquired))
    }
}

impl Drop for SharedMemoryWriteGuards {
    fn drop(&mut self) {
        for sm in self.0.iter().rev() {
            sm.snapshot_rwlock.unlock_write();
        }
    }
}

type NotifyHostWait = dyn Fn() -> bool + Send + Sync;

enum QueuedWaiter {
    Wasm(Arc<Waiter>),
    Host(Arc<NotifyHostWait>),
}

/// Removes the embedder's waiter from the memory's atomic notification queue on drop.
pub struct SharedWaitRegistration {
    memory: SharedMemory,
    addr: usize,
    notify: Arc<NotifyHostWait>,
}

impl Drop for SharedWaitRegistration {
    fn drop(&mut self) {
        let mut queues = self
            .memory
            .inner
            .wait_queues
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        if let Some(waiters) = queues.get_mut(&self.addr) {
            waiters
                .retain(|w| !matches!(w, QueuedWaiter::Host(cb) if Arc::ptr_eq(cb, &self.notify)));
            if waiters.is_empty() {
                queues.remove(&self.addr);
            }
        }
    }
}

pub(crate) struct SharedMemoryInner {
    account: MemoryAccount,
    pub(crate) ty: MemoryType,
    /// Stable `StoreMemDesc` shared by all threads/instances pointing to this shared memory.
    pub(crate) desc: Box<StoreMemDesc>,
    #[cfg(unix)]
    reserve_bytes: usize,
    committed_bytes: AtomicUsize,
    grow_mu: Mutex<()>,
    pub(crate) snapshot_rwlock: SnapshotRwLock,
    generation: AtomicU64,
    wait_queues: Mutex<HashMap<usize, VecDeque<QueuedWaiter>>>,
    _pool_permit: Option<PoolMemoryPermit>,
}

// SAFETY: Shared memory backing is a fixed-base `mmap` with atomic `len_bytes`, mutex-serialized
// `mprotect` growth, and mutex+condvar wait queues.
unsafe impl Send for SharedMemoryInner {}
unsafe impl Sync for SharedMemoryInner {}

impl Drop for SharedMemoryInner {
    fn drop(&mut self) {
        if !self.desc.base.is_null() {
            #[cfg(unix)]
            unsafe {
                let _ = libc::munmap(self.desc.base.cast(), self.reserve_bytes);
            }
            #[cfg(windows)]
            unsafe {
                let _ = crate::os_windows::release_region(self.desc.base.cast());
            }
        }
    }
}

impl SharedMemoryInner {
    pub(crate) fn new(
        ty: MemoryType,
        budget: Option<&LinearMemoryBudget>,
        pool_permit: Option<PoolMemoryPermit>,
    ) -> Result<Arc<Self>> {
        if !ty.is_shared() {
            return Err(Error::msg("SharedMemory::new requires a shared MemoryType"));
        }
        let max_pages = ty
            .maximum()
            .ok_or_else(|| Error::msg("shared memory must declare a maximum size"))?;
        if ty.minimum() > max_pages {
            return Err(Error::msg("shared memory minimum exceeds maximum"));
        }
        let page_bytes = ty.page_size();
        let init_bytes = ty
            .minimum()
            .checked_mul(page_bytes)
            .ok_or_else(|| Error::msg("shared memory initial byte size overflow"))?;
        let os_page = host_page_size();
        let init_bytes_usize = usize::try_from(init_bytes)
            .map_err(|_| Error::msg("shared memory exceeds host address space"))?;
        let init_commit = if init_bytes_usize == 0 {
            0
        } else {
            init_bytes_usize
                .checked_add(os_page - 1)
                .ok_or_else(|| Error::msg("shared memory commit size overflow"))?
                & !(os_page - 1)
        };
        let account = MemoryAccount::new(budget);
        let charge = account.reserve(init_commit)?;
        let max_bytes = max_pages
            .checked_mul(page_bytes)
            .ok_or_else(|| Error::msg("shared memory max byte size overflow"))?;
        let reserve_bytes = (max_bytes as usize)
            .saturating_add(32 << 20)
            .max(PRIVATE_RESERVE_BYTES);

        #[cfg(unix)]
        let base = {
            let p = unsafe {
                libc::mmap(
                    std::ptr::null_mut(),
                    reserve_bytes,
                    libc::PROT_NONE,
                    ALIAS_MAPPING_FLAGS | libc::MAP_ANONYMOUS,
                    -1,
                    0,
                )
            };
            if p == libc::MAP_FAILED {
                return Err(Error::msg(
                    "failed to reserve virtual address space for shared memory",
                ));
            }
            p
        };
        #[cfg(windows)]
        let base = {
            let p = unsafe { crate::os_windows::reserve_region(reserve_bytes) };
            if p.is_null() {
                return Err(Error::msg(
                    "failed to reserve virtual address space for shared memory",
                ));
            }
            p
        };
        #[cfg(target_os = "linux")]
        if init_bytes <= 1024 * 1024 {
            let nohp_len = (1024 * 1024).min(reserve_bytes);
            unsafe {
                let _ = libc::madvise(base, nohp_len, libc::MADV_NOHUGEPAGE);
            }
        }
        if init_commit > 0 {
            #[cfg(unix)]
            let commit_ok =
                unsafe { libc::mprotect(base, init_commit, libc::PROT_READ | libc::PROT_WRITE) }
                    == 0;
            #[cfg(windows)]
            let commit_ok = unsafe { crate::os_windows::commit_rw_pages(base, init_commit) };
            if !commit_ok {
                #[cfg(unix)]
                unsafe {
                    let _ = libc::munmap(base, reserve_bytes);
                }
                #[cfg(windows)]
                unsafe {
                    let _ = crate::os_windows::release_region(base);
                }
                return Err(Error::msg("failed to commit initial shared memory pages"));
            }
        }
        let flags = 1 | if ty.is_64() { 2 } else { 0 };
        let desc = Box::new(StoreMemDesc {
            base: base.cast::<u8>(),
            len_bytes: AtomicU64::new(init_bytes),
            max_pages,
            flags,
        });
        charge.commit();
        Ok(Arc::new(Self {
            account,
            ty,
            desc,
            #[cfg(unix)]
            reserve_bytes,
            committed_bytes: AtomicUsize::new(init_commit),
            grow_mu: Mutex::new(()),
            snapshot_rwlock: SnapshotRwLock::new(),
            generation: AtomicU64::new(0),
            wait_queues: Mutex::new(HashMap::new()),
            _pool_permit: pool_permit,
        }))
    }

    pub(crate) fn size_pages(&self) -> u64 {
        self.desc.len_bytes.load(Ordering::Acquire) / self.ty.page_size()
    }

    pub(crate) fn data_size(&self) -> usize {
        self.desc.len_bytes.load(Ordering::Acquire) as usize
    }

    pub(crate) fn grow(&self, delta_pages: u64) -> Result<u64> {
        self.grow_with_limit(delta_pages, usize::MAX)
    }

    pub(crate) fn grow_with_limit(&self, delta_pages: u64, limit_bytes: usize) -> Result<u64> {
        let _snap_guard = SnapshotReadGuard::enter(&self.snapshot_rwlock);
        self.grow_with_limit_unlocked(delta_pages, limit_bytes)
    }

    /// Grows this shared memory when the caller ALREADY holds an exclusive `snapshot_rwlock`
    /// write guard (e.g. during `StoreSnapshot` restore).
    pub(crate) fn grow_with_limit_unlocked(
        &self,
        delta_pages: u64,
        limit_bytes: usize,
    ) -> Result<u64> {
        let _guard = self.grow_mu.lock().unwrap_or_else(|e| e.into_inner());
        let page_bytes = self.ty.page_size();
        let cur_bytes = self.desc.len_bytes.load(Ordering::Acquire);
        let cur_pages = cur_bytes / page_bytes;
        if delta_pages == 0 {
            self.generation.fetch_add(1, Ordering::Release);
            return Ok(cur_pages);
        }
        let new_pages = cur_pages
            .checked_add(delta_pages)
            .ok_or_else(|| Error::msg("shared memory grow overflow"))?;
        if new_pages > self.desc.max_pages {
            return Err(Error::msg("shared memory grow exceeds maximum"));
        }
        let new_bytes = new_pages
            .checked_mul(page_bytes)
            .ok_or_else(|| Error::msg("shared memory grow byte overflow"))?;
        if new_bytes > limit_bytes as u64 {
            return Err(Error::msg("shared memory growth exceeds Store limit"));
        }
        let new_bytes_usize = usize::try_from(new_bytes)
            .map_err(|_| Error::msg("shared memory grow exceeds host address space"))?;
        let os_page = host_page_size();
        let target_commit = if new_bytes_usize == 0 {
            0
        } else {
            new_bytes_usize
                .checked_add(os_page - 1)
                .ok_or_else(|| Error::msg("shared memory commit overflow"))?
                & !(os_page - 1)
        };
        let prev_committed = self.committed_bytes.load(Ordering::Acquire);
        if target_commit > prev_committed {
            let added = target_commit - prev_committed;
            let charge = self.account.reserve(added)?;
            #[cfg(unix)]
            let commit_ok = unsafe {
                libc::mprotect(
                    self.desc.base.add(prev_committed).cast(),
                    added,
                    libc::PROT_READ | libc::PROT_WRITE,
                )
            } == 0;
            #[cfg(windows)]
            let commit_ok = unsafe {
                crate::os_windows::commit_rw_pages(self.desc.base.add(prev_committed).cast(), added)
            };
            if !commit_ok {
                return Err(Error::msg("shared memory commit failed"));
            }
            charge.commit();
            self.committed_bytes.store(target_commit, Ordering::Release);
        }
        let zero_end = new_bytes_usize.min(prev_committed);
        if zero_end > cur_bytes as usize {
            self.zero_range_atomic(cur_bytes as usize, zero_end);
        }
        self.desc.len_bytes.store(new_bytes, Ordering::Release);
        self.generation.fetch_add(1, Ordering::Release);
        Ok(cur_pages)
    }

    /// Reads an aligned 64-bit word from committed shared memory using uniform 64-bit atomics.
    ///
    /// # Safety
    /// `word_off` must be 8-byte aligned and `word_off + 8 <= committed_bytes`.
    #[inline]
    unsafe fn aligned_word(&self, word_off: usize) -> &AtomicU64 {
        debug_assert_eq!(word_off & 7, 0);
        unsafe { AtomicU64::from_ptr(self.desc.base.add(word_off).cast::<u64>()) }
    }

    /// Loads a 32-bit or 64-bit naturally aligned `atomic.wait` word through the containing
    /// 8-byte aligned `AtomicU64`, ensuring every host-side Rust atomic operation on
    /// `SharedMemory` uses strictly uniform 64-bit aligned width (preventing mixed-width Rust
    /// atomic UB with concurrent [`SharedMemory::read_bytes`] / [`SharedMemory::write_bytes`]).
    ///
    /// # Safety
    /// `host_ptr` must lie within committed `[base, base + len_bytes)` and be naturally aligned
    /// for 8 bytes (`is_64 == true`) or 4 bytes (`is_64 == false`).
    #[inline]
    unsafe fn load_wait_word(&self, host_ptr: *const u8, is_64: bool) -> u64 {
        let byte_off = (host_ptr as usize) - (self.desc.base as usize);
        let word_off = byte_off & !7;
        let word = unsafe { self.aligned_word(word_off) }.load(Ordering::SeqCst);
        if is_64 {
            debug_assert_eq!(byte_off & 7, 0);
            word
        } else {
            debug_assert_eq!(byte_off & 3, 0);
            let sub = byte_off & 7;
            let bytes = word.to_ne_bytes();
            u64::from(u32::from_ne_bytes([
                bytes[sub],
                bytes[sub + 1],
                bytes[sub + 2],
                bytes[sub + 3],
            ]))
        }
    }

    fn zero_range_atomic(&self, start: usize, end: usize) {
        let mut cur = start;
        while cur < end {
            let word_off = cur & !7;
            let sub = cur & 7;
            let take = (8 - sub).min(end - cur);
            // SAFETY: `[start, end)` lies within `committed_bytes` which is OS-page aligned
            // (a multiple of 8 bytes), so `[word_off, word_off + 8)` is committed and 8B aligned.
            let atom = unsafe { self.aligned_word(word_off) };
            if sub == 0 && take == 8 {
                atom.store(0, Ordering::Release);
            } else {
                let mut old = atom.load(Ordering::Acquire);
                loop {
                    let mut bytes = old.to_ne_bytes();
                    bytes[sub..sub + take].fill(0);
                    let new_word = u64::from_ne_bytes(bytes);
                    match atom.compare_exchange_weak(
                        old,
                        new_word,
                        Ordering::AcqRel,
                        Ordering::Acquire,
                    ) {
                        Ok(_) => break,
                        Err(actual) => old = actual,
                    }
                }
            }
            cur += take;
        }
    }

    /// Wasm `memory.atomic.wait32` / `memory.atomic.wait64`.
    /// Returns: `0` = ok (notified), `1` = not-equal, `2` = timed-out.
    pub(crate) fn atomic_wait(
        &self,
        host_ptr: *const u8,
        expected: u64,
        timeout_ns: i64,
        is_64: bool,
    ) -> i32 {
        self.atomic_wait_interruptible(host_ptr, expected, timeout_ns, is_64, None)
    }

    /// Wasm `memory.atomic.wait32` / `memory.atomic.wait64` that checks an optional Store
    /// interrupt poll word under `wait_queues` before blocking so concurrent process-wide
    /// termination / interruption can never miss a wakeup.
    pub(crate) fn atomic_wait_interruptible(
        &self,
        host_ptr: *const u8,
        expected: u64,
        timeout_ns: i64,
        is_64: bool,
        interrupt_word: Option<*const u32>,
    ) -> i32 {
        let addr = host_ptr as usize;
        let waiter = Arc::new(Waiter {
            notified: Mutex::new(false),
            cv: Condvar::new(),
        });
        {
            let _snap_guard = SnapshotReadGuard::enter(&self.snapshot_rwlock);
            let mut queues = self.wait_queues.lock().unwrap_or_else(|e| e.into_inner());
            if let Some(pw) = interrupt_word
                && unsafe { AtomicU32::from_ptr(pw.cast_mut()) }.load(Ordering::Acquire) != 0
            {
                return 0;
            }
            // SAFETY: Alignment & bounds were checked by compiled Wasm or `SharedMemory` wrapper.
            let actual = unsafe { self.load_wait_word(host_ptr, is_64) };
            let matches = if is_64 {
                actual == expected
            } else {
                (actual as u32) == (expected as u32)
            };
            if !matches {
                return 1; // not-equal
            }
            if timeout_ns == 0 {
                return 2; // timed-out immediately without blocking
            }
            queues
                .entry(addr)
                .or_default()
                .push_back(QueuedWaiter::Wasm(Arc::clone(&waiter)));
        }

        let mut notified = waiter.notified.lock().unwrap_or_else(|e| e.into_inner());
        let woken = if timeout_ns < 0 {
            while !*notified {
                notified = waiter.cv.wait(notified).unwrap_or_else(|e| e.into_inner());
            }
            true
        } else {
            let deadline = Instant::now() + Duration::from_nanos(timeout_ns as u64);
            loop {
                if *notified {
                    break true;
                }
                let Some(rem) = deadline.checked_duration_since(Instant::now()) else {
                    break false;
                };
                if rem.is_zero() {
                    break false;
                }
                let (g, _) = waiter
                    .cv
                    .wait_timeout(notified, rem)
                    .unwrap_or_else(|e| e.into_inner());
                notified = g;
            }
        };
        drop(notified);

        if !woken {
            // Remove ourselves from queue if we timed out before any notify popped us.
            let mut queues = self.wait_queues.lock().unwrap_or_else(|e| e.into_inner());
            if let Some(q) = queues.get_mut(&addr) {
                if let Some(pos) = q
                    .iter()
                    .position(|w| matches!(w, QueuedWaiter::Wasm(w) if Arc::ptr_eq(w, &waiter)))
                {
                    q.remove(pos);
                }
                if q.is_empty() {
                    queues.remove(&addr);
                }
            }
            // Check whether a concurrent `notify` popped and marked us between wait & lock.
            if *waiter.notified.lock().unwrap_or_else(|e| e.into_inner()) {
                return 0;
            }
            return 2;
        }
        0
    }

    /// Wasm `memory.atomic.notify`. Returns the number of woken waiters.
    pub(crate) fn atomic_notify(&self, host_ptr: *const u8, count: u32) -> u32 {
        if count == 0 {
            return 0;
        }
        let addr = host_ptr as usize;
        let mut woken = 0;
        while woken < count {
            let notify = {
                let mut queues = self.wait_queues.lock().unwrap_or_else(|e| e.into_inner());
                let Some(queue) = queues.get_mut(&addr) else {
                    break;
                };
                let waiter = queue.pop_front().expect("nonempty wait queue");
                if queue.is_empty() {
                    queues.remove(&addr);
                }
                match waiter {
                    QueuedWaiter::Wasm(w) => {
                        *w.notified.lock().unwrap_or_else(|e| e.into_inner()) = true;
                        w.cv.notify_one();
                        woken += 1;
                        None
                    }
                    QueuedWaiter::Host(notify) => Some(notify),
                }
            };
            // Embedder callbacks can retire their registration or notify another
            // waiter. Both operations take the queue lock themselves.
            if let Some(notify) = notify {
                woken += u32::from(notify());
            }
        }
        woken
    }

    /// Wakes every currently blocked `memory.atomic.wait32` / `memory.atomic.wait64` and host
    /// wait registration across all addresses in this shared memory.
    pub(crate) fn notify_all_waiters(&self) -> u32 {
        let mut host_callbacks = Vec::new();
        let mut woken = 0u32;
        {
            let mut queues = self.wait_queues.lock().unwrap_or_else(|e| e.into_inner());
            for (_, mut queue) in queues.drain() {
                while let Some(waiter) = queue.pop_front() {
                    match waiter {
                        QueuedWaiter::Wasm(w) => {
                            *w.notified.lock().unwrap_or_else(|e| e.into_inner()) = true;
                            w.cv.notify_one();
                            woken = woken.saturating_add(1);
                        }
                        QueuedWaiter::Host(notify) => host_callbacks.push(notify),
                    }
                }
            }
        }
        for notify in host_callbacks {
            woken = woken.saturating_add(u32::from(notify()));
        }
        woken
    }
}

/// Thread-safe handle to a Wasm shared linear memory.
#[derive(Clone)]
pub struct SharedMemory {
    pub(crate) inner: Arc<SharedMemoryInner>,
}

impl PartialEq for SharedMemory {
    fn eq(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.inner, &other.inner)
    }
}
impl Eq for SharedMemory {}

/// A Store-private fixed view, detached automatically on successful linear memory growth.
#[derive(Clone, Debug)]
pub struct PrivateMemoryView(Arc<PrivateViewMapping>);

#[derive(Debug)]
struct PrivateViewMapping {
    account: MemoryAccount,
    base: usize,
    len: usize,
    generation: Arc<AtomicBool>,
}

impl Drop for PrivateViewMapping {
    fn drop(&mut self) {
        #[cfg(target_os = "linux")]
        if self.len != 0 {
            unsafe {
                libc::munmap(self.base as *mut libc::c_void, self.len);
            }
        }
    }
}
impl PartialEq for PrivateMemoryView {
    fn eq(&self, rhs: &Self) -> bool {
        Arc::ptr_eq(&self.0, &rhs.0)
    }
}
impl Eq for PrivateMemoryView {}

impl PrivateMemoryView {
    /// Active extent in bytes, or None for a detached view.
    pub fn byte_length(&self) -> Option<usize> {
        self.0
            .generation
            .load(Ordering::Acquire)
            .then_some(self.0.len)
    }

    /// Alias the private pages in a disjoint arena range reserved by the embedding.
    ///
    /// # Safety
    /// Keep the entire destination range exclusively reserved until restoration.
    /// For the entire lifetime of every view and its clones, serialize all reads
    /// and writes (including from JS and guest Wasm) with accesses in the originating
    /// Store. An alias must never be written while a `Memory::data` slice exists,
    /// nor accessed at all while a `Memory::data_mut` borrow of that range exists.
    /// Do not pass the private backing to another JS agent or parallel runtime.
    pub unsafe fn map_into(
        &self,
        destination: &SharedMemory,
        offset: usize,
    ) -> Result<SharedMemoryView> {
        let length = self
            .byte_length()
            .ok_or_else(|| Error::msg("private memory view is detached"))?;
        unsafe {
            SharedMemoryView::map(
                self.0.base as *mut u8,
                destination,
                offset,
                length,
                &self.0.account,
            )
        }
    }
}

/// A fixed-length alias of shared Wasm pages in an embedding-owned shared arena.
/// The source and destination reservations outlive the mapping.
pub struct SharedMemoryView {
    _source_charge: MemoryAccount,
    #[cfg(target_os = "linux")]
    destination: SharedMemory,
    #[cfg(target_os = "linux")]
    offset: usize,
    #[cfg(target_os = "linux")]
    length: usize,
    #[cfg(target_os = "linux")]
    backup: usize,
}

impl SharedMemoryView {
    #[cfg(not(target_os = "linux"))]
    unsafe fn map(
        _: *mut u8,
        _: &SharedMemory,
        _: usize,
        _: usize,
        _: &MemoryAccount,
    ) -> Result<Self> {
        Err(Error::msg("native memory views require Linux"))
    }

    #[cfg(target_os = "linux")]
    unsafe fn map(
        source: *mut u8,
        destination: &SharedMemory,
        offset: usize,
        length: usize,
        source_account: &MemoryAccount,
    ) -> Result<Self> {
        if !offset.is_multiple_of(WASM_PAGE_BYTES as usize)
            || offset
                .checked_add(length)
                .is_none_or(|end| end > destination.data_size())
        {
            return Err(Error::msg("invalid arena extent for Wasm memory view"));
        }
        let mut backup = std::ptr::null_mut();
        if length != 0 {
            let dst = unsafe { destination.inner.desc.base.add(offset) }.cast::<libc::c_void>();
            // Linux mremap(old_size = 0) duplicates a shareable mapping. Keeping
            // this alias lets us put the original arena pages back on release.
            backup = unsafe { libc::mremap(dst, 0, length, libc::MREMAP_MAYMOVE) };
            if backup == libc::MAP_FAILED {
                return Err(Error::msg(format!(
                    "preserving shared arena pages: {}",
                    std::io::Error::last_os_error()
                )));
            }
            let view = unsafe {
                libc::mremap(
                    source.cast(),
                    0,
                    length,
                    libc::MREMAP_MAYMOVE | libc::MREMAP_FIXED,
                    dst,
                )
            };
            if view == libc::MAP_FAILED {
                let error = std::io::Error::last_os_error();
                // A failed fixed remap can discard the destination VMA. Reinstall
                // the saved mapping before exposing this arena to safe reads again.
                let saved = Self {
                    _source_charge: source_account.clone(),
                    destination: destination.clone(),
                    offset,
                    length,
                    backup: backup as usize,
                };
                saved.restore()?;
                return Err(Error::msg(format!("mapping shared memory view: {error}")));
            }
        }
        Ok(SharedMemoryView {
            _source_charge: source_account.clone(),
            destination: destination.clone(),
            offset,
            length,
            backup: backup as usize,
        })
    }
    /// Restore the original destination pages before the embedding reuses its range.
    /// On an OS error the embedding must retire the range permanently.
    #[cfg(not(target_os = "linux"))]
    pub fn restore(self) -> Result<()> {
        Err(Error::msg("native memory views require Linux"))
    }

    #[cfg(target_os = "linux")]
    pub fn restore(mut self) -> Result<()> {
        if self.length == 0 {
            return Ok(());
        }
        let target = unsafe { self.destination.inner.desc.base.add(self.offset) };
        let result = unsafe {
            libc::mremap(
                self.backup as *mut libc::c_void,
                self.length,
                self.length,
                libc::MREMAP_MAYMOVE | libc::MREMAP_FIXED,
                target.cast::<libc::c_void>(),
            )
        };
        if result == libc::MAP_FAILED {
            let error = std::io::Error::last_os_error();
            // A fixed remap failure may leave a hole in the arena. Preserve the
            // committed contiguous extent promised by SharedMemory::data, even
            // when these exact pages have to be quarantined by the allocator.
            let replacement = unsafe {
                libc::mmap(
                    target.cast(),
                    self.length,
                    libc::PROT_READ | libc::PROT_WRITE,
                    ALIAS_MAPPING_FLAGS | libc::MAP_ANONYMOUS | libc::MAP_FIXED,
                    -1,
                    0,
                )
            };
            if replacement == libc::MAP_FAILED {
                std::process::abort();
            }
            return Err(Error::msg(format!(
                "restoring shared-memory alias: {error}"
            )));
        }
        self.length = 0;
        Ok(())
    }
}

impl Drop for SharedMemoryView {
    fn drop(&mut self) {
        // restore consumes this object. If it failed (or the caller retired the arena),
        // the kernel still owns the duplicate mapping at its destination; only release the backup.
        #[cfg(target_os = "linux")]
        if self.length != 0 {
            unsafe {
                libc::munmap(self.backup as *mut libc::c_void, self.length);
            }
        }
    }
}

impl std::fmt::Debug for SharedMemory {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SharedMemory")
            .field("ty", &self.inner.ty)
            .finish()
    }
}

impl SharedMemory {
    pub fn new(engine: &Engine, ty: MemoryType) -> Result<Self> {
        let config = engine.config();
        if !config.wasm_threads || !config.shared_memory {
            return Err(Error::msg(
                "shared memory requires Engine threads and shared memory support",
            ));
        }
        if ty.is_64() && !config.wasm_memory64 {
            return Err(Error::msg(
                "64-bit shared memory requires Engine memory64 support",
            ));
        }
        if let crate::InstanceAllocationStrategy::Pooling(pool) = &config.allocation_strategy {
            pool.check_memory_max(ty.maximum(), ty.page_size())?;
        }
        let pool_permit = engine.acquire_memory_slot()?;
        Ok(Self {
            inner: SharedMemoryInner::new(ty, None, pool_permit)?,
        })
    }

    /// Map the current pages into a disjoint, exclusively reserved span of another
    /// shared memory. Growing the source leaves this view's extent unchanged.
    ///
    /// # Safety
    /// The caller must own the entire destination span, prevent all access while
    /// installing or restoring the mapping, and keep the range reserved until
    /// restoration succeeds. Both ranges must be contiguous native mappings.
    pub unsafe fn map_fixed_view(
        &self,
        destination: &Self,
        offset: usize,
        length: usize,
    ) -> Result<SharedMemoryView> {
        if length > self.data_size()
            || !length.is_multiple_of(WASM_PAGE_BYTES as usize)
            || self == destination
            || !offset.is_multiple_of(WASM_PAGE_BYTES as usize)
            || offset
                .checked_add(length)
                .is_none_or(|end| end > destination.data_size())
        {
            return Err(Error::msg("invalid shared memory view range"));
        }
        unsafe {
            SharedMemoryView::map(
                self.inner.desc.base,
                destination,
                offset,
                length,
                &self.inner.account,
            )
        }
    }
    pub fn ty(&self) -> MemoryType {
        self.inner.ty.clone()
    }

    /// Number of successful growth operations, including zero-page growth.
    pub fn growth_generation(&self) -> u64 {
        self.inner.generation.load(Ordering::Acquire)
    }

    pub fn size(&self) -> u64 {
        self.inner.size_pages()
    }

    pub fn data_size(&self) -> usize {
        self.inner.data_size()
    }

    pub fn grow(&self, delta: u64) -> Result<u64> {
        self.inner.grow(delta)
    }

    /// Grow by pages while applying an embedding limit under the same lock as
    /// concurrent Wasm and host growth.
    pub fn grow_with_limit(&self, delta: u64, limit_bytes: usize) -> Result<u64> {
        self.inner.grow_with_limit(delta, limit_bytes)
    }

    pub fn data(&self) -> &[std::cell::UnsafeCell<u8>] {
        let len = self.inner.data_size();
        if len == 0 {
            &[]
        } else {
            // SAFETY: `[base, base + len)` is committed shared memory; `UnsafeCell<u8>` matches Wasmtime's API.
            unsafe {
                std::slice::from_raw_parts(
                    self.inner.desc.base.cast::<std::cell::UnsafeCell<u8>>(),
                    len,
                )
            }
        }
    }

    /// Reads `dst.len()` bytes from this shared memory starting at `offset` using uniform 8-byte
    /// aligned `AtomicU64` loads synchronized with `SnapshotReadGuard`.
    ///
    /// Because every host-side Rust access to [`SharedMemory`] (including `atomic_wait` and
    /// `subscribe_wait`) uses strictly uniform 64-bit aligned atomic operations, concurrent host
    /// reads/writes and Wasm `memory.atomic.wait32`/`wait64` never incur mixed-width Rust atomic
    /// undefined behavior.
    pub fn read_bytes(&self, offset: usize, dst: &mut [u8]) -> Result<()> {
        let _snap_guard = SnapshotReadGuard::enter(&self.inner.snapshot_rwlock);
        let len = self.inner.desc.len_bytes.load(Ordering::Acquire) as usize;
        let end = offset
            .checked_add(dst.len())
            .filter(|&e| e <= len)
            .ok_or_else(|| Error::from(crate::error::Trap::MemoryOutOfBounds))?;
        if dst.is_empty() {
            return Ok(());
        }
        let mut cur = offset;
        let mut out_pos = 0usize;
        while cur < end {
            let word_off = cur & !7;
            let sub = cur & 7;
            let take = (8 - sub).min(end - cur);
            // SAFETY: `cur < end <= len <= committed_bytes`, and `committed_bytes` is OS-page
            // aligned (a multiple of 8 bytes), so `[word_off, word_off + 8)` is committed and
            // 8-byte aligned.
            let word = unsafe { self.inner.aligned_word(word_off) }.load(Ordering::Acquire);
            let bytes = word.to_ne_bytes();
            dst[out_pos..out_pos + take].copy_from_slice(&bytes[sub..sub + take]);
            cur += take;
            out_pos += take;
        }
        Ok(())
    }

    /// Writes `src` into this shared memory starting at `offset` using uniform 8-byte aligned
    /// `AtomicU64` stores (for full aligned 8-byte words) and `AtomicU64` CAS RMW loops (for
    /// partial head/tail edges), synchronized with `SnapshotReadGuard`.
    ///
    /// Because every host-side Rust access to [`SharedMemory`] uses strictly uniform 64-bit
    /// aligned atomic operations, concurrent host writes and Wasm `memory.atomic.wait32`/`wait64`
    /// never incur mixed-width Rust atomic undefined behavior.
    pub fn write_bytes(&self, offset: usize, src: &[u8]) -> Result<()> {
        let _snap_guard = SnapshotReadGuard::enter(&self.inner.snapshot_rwlock);
        let len = self.inner.desc.len_bytes.load(Ordering::Acquire) as usize;
        let end = offset
            .checked_add(src.len())
            .filter(|&e| e <= len)
            .ok_or_else(|| Error::from(crate::error::Trap::MemoryOutOfBounds))?;
        if src.is_empty() {
            return Ok(());
        }
        let mut cur = offset;
        let mut in_pos = 0usize;
        while cur < end {
            let word_off = cur & !7;
            let sub = cur & 7;
            let take = (8 - sub).min(end - cur);
            // SAFETY: `cur < end <= len <= committed_bytes`, and `committed_bytes` is OS-page
            // aligned (a multiple of 8 bytes), so `[word_off, word_off + 8)` is committed and
            // 8-byte aligned.
            let atom = unsafe { self.inner.aligned_word(word_off) };
            if sub == 0 && take == 8 {
                let word = u64::from_ne_bytes(src[in_pos..in_pos + 8].try_into().unwrap());
                atom.store(word, Ordering::Release);
            } else {
                let mut old = atom.load(Ordering::Acquire);
                loop {
                    let mut bytes = old.to_ne_bytes();
                    bytes[sub..sub + take].copy_from_slice(&src[in_pos..in_pos + take]);
                    let new_word = u64::from_ne_bytes(bytes);
                    match atom.compare_exchange_weak(
                        old,
                        new_word,
                        Ordering::AcqRel,
                        Ordering::Acquire,
                    ) {
                        Ok(_) => break,
                        Err(actual) => old = actual,
                    }
                }
            }
            cur += take;
            in_pos += take;
        }
        Ok(())
    }

    /// Wakes every currently blocked `memory.atomic.wait32` / `memory.atomic.wait64` and host
    /// waiter across all addresses in this shared memory (used for process-wide termination).
    pub fn notify_all_waiters(&self) -> u32 {
        self.inner.notify_all_waiters()
    }

    /// Atomically compare a word and enqueue a host waiter on the same FIFO as
    /// Wasm memory.atomic.wait. The callback runs after dequeueing and returns false for an expired waiter.
    pub fn subscribe_wait32(
        &self,
        addr: u64,
        expected: i32,
        notify: impl Fn() -> bool + Send + Sync + 'static,
    ) -> Result<Option<SharedWaitRegistration>> {
        self.subscribe_wait(addr, u64::from(expected as u32), false, Arc::new(notify))
    }

    /// The 64-bit counterpart of `subscribe_wait32`.
    pub fn subscribe_wait64(
        &self,
        addr: u64,
        expected: i64,
        notify: impl Fn() -> bool + Send + Sync + 'static,
    ) -> Result<Option<SharedWaitRegistration>> {
        self.subscribe_wait(addr, expected as u64, true, Arc::new(notify))
    }

    fn subscribe_wait(
        &self,
        addr: u64,
        expected: u64,
        wide: bool,
        notify: Arc<NotifyHostWait>,
    ) -> Result<Option<SharedWaitRegistration>> {
        let width = if wide { 8 } else { 4 };
        if !addr.is_multiple_of(width)
            || addr
                .checked_add(width)
                .is_none_or(|end| end > self.inner.desc.len_bytes.load(Ordering::Acquire))
        {
            return Err(Error::msg(
                "shared wait address is unaligned or out of bounds",
            ));
        }
        let _snap_guard = SnapshotReadGuard::enter(&self.inner.snapshot_rwlock);
        let ptr = unsafe { self.inner.desc.base.add(addr as usize) };
        let mut queues = self
            .inner
            .wait_queues
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        // The width and extent were checked above and linear memory never shrinks.
        let value = unsafe { self.inner.load_wait_word(ptr, wide) };
        if value != expected {
            return Ok(None);
        }
        queues
            .entry(ptr as usize)
            .or_default()
            .push_back(QueuedWaiter::Host(Arc::clone(&notify)));
        Ok(Some(SharedWaitRegistration {
            memory: self.clone(),
            addr: ptr as usize,
            notify,
        }))
    }

    pub fn atomic_notify(&self, addr: u64, count: u32) -> Result<u32> {
        let len = self.inner.desc.len_bytes.load(Ordering::Acquire);
        if (addr & 3) != 0 || addr.saturating_add(4) > len {
            return Err(Error::msg(
                "shared memory atomic_notify out of bounds or unaligned",
            ));
        }
        let ptr = unsafe { self.inner.desc.base.add(addr as usize) };
        Ok(self.inner.atomic_notify(ptr, count))
    }

    pub fn atomic_wait32(&self, addr: u64, expected: u32) -> Result<i32> {
        let len = self.inner.desc.len_bytes.load(Ordering::Acquire);
        if (addr & 3) != 0 || addr.saturating_add(4) > len {
            return Err(Error::msg(
                "shared memory atomic_wait32 out of bounds or unaligned",
            ));
        }
        let ptr = unsafe { self.inner.desc.base.add(addr as usize) };
        Ok(self.inner.atomic_wait(ptr, u64::from(expected), -1, false))
    }

    pub fn atomic_wait64(&self, addr: u64, expected: u64) -> Result<i32> {
        let len = self.inner.desc.len_bytes.load(Ordering::Acquire);
        if (addr & 7) != 0 || addr.saturating_add(8) > len {
            return Err(Error::msg(
                "shared memory atomic_wait64 out of bounds or unaligned",
            ));
        }
        let ptr = unsafe { self.inner.desc.base.add(addr as usize) };
        Ok(self.inner.atomic_wait(ptr, expected, -1, true))
    }

    pub fn data_ptr(&self) -> *mut u8 {
        self.inner.desc.base
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reset_private_pages_zeroes_committed_pages_in_place() {
        let page = host_page_size();
        let len = page * 2;
        #[cfg(unix)]
        let ptr = {
            let p = unsafe {
                libc::mmap(
                    std::ptr::null_mut(),
                    len,
                    libc::PROT_READ | libc::PROT_WRITE,
                    libc::MAP_PRIVATE | libc::MAP_ANONYMOUS,
                    -1,
                    0,
                )
            };
            assert_ne!(p, libc::MAP_FAILED);
            p
        };
        #[cfg(windows)]
        let ptr = {
            let p = unsafe { crate::os_windows::alloc_rw_region(len) };
            assert!(!p.is_null());
            p
        };

        unsafe {
            let slice = std::slice::from_raw_parts_mut(ptr.cast::<u8>(), len);
            slice.fill(0xA5);
            reset_private_pages(ptr, len);
            assert!(slice.iter().all(|&b| b == 0));
            // Must remain committed and writable after reset.
            slice[0] = 0x5A;
            slice[len - 1] = 0x3C;
            assert_eq!(slice[0], 0x5A);
            assert_eq!(slice[len - 1], 0x3C);
        }

        #[cfg(unix)]
        unsafe {
            let _ = libc::munmap(ptr, len);
        }
        #[cfg(windows)]
        unsafe {
            let _ = crate::os_windows::release_region(ptr);
        }
    }

    #[test]
    fn shared_memory_uniform_atomic_read_write_bytes_and_notify_all() {
        let mut cfg = crate::Config::new();
        cfg.wasm_threads(true);
        let engine = Engine::new(&cfg).unwrap();
        let sm = SharedMemory::new(&engine, MemoryType::shared(1, 2)).unwrap();

        // Unaligned head + aligned middle + unaligned tail spanning 3 aligned 8-byte words.
        let pattern: Vec<u8> = (0u8..21)
            .map(|i| i.wrapping_mul(11).wrapping_add(3))
            .collect();
        sm.write_bytes(3, &pattern).unwrap();

        // Adjacent bytes outside [3..24) must remain untouched (0).
        let mut full = [0xFFu8; 32];
        sm.read_bytes(0, &mut full).unwrap();
        assert_eq!(&full[0..3], &[0, 0, 0]);
        assert_eq!(&full[3..24], pattern.as_slice());
        assert_eq!(&full[24..32], &[0; 8]);

        // Empty slice at exact end succeeds; 1 byte past end fails with MemoryOutOfBounds.
        let end = sm.data_size();
        sm.read_bytes(end, &mut []).unwrap();
        sm.write_bytes(end, &[]).unwrap();
        let err = sm.read_bytes(end, &mut [0u8; 1]).unwrap_err();
        assert_eq!(
            err.downcast_ref::<crate::Trap>(),
            Some(&crate::Trap::MemoryOutOfBounds)
        );
        let err = sm.write_bytes(end, &[1u8]).unwrap_err();
        assert_eq!(
            err.downcast_ref::<crate::Trap>(),
            Some(&crate::Trap::MemoryOutOfBounds)
        );

        // Concurrent atomic_wait32 at addr 64 woken by notify_all_waiters().
        sm.write_bytes(64, &0x1234_5678u32.to_le_bytes()).unwrap();
        let sm_wait = sm.clone();
        let t = std::thread::spawn(move || sm_wait.atomic_wait32(64, 0x1234_5678).unwrap());
        loop {
            if sm.notify_all_waiters() > 0 {
                break;
            }
            std::thread::yield_now();
        }
        assert_eq!(t.join().unwrap(), 0);
    }
}
