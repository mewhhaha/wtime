//! Shared Apple Silicon JIT reservation and its platform-independent suballocator.

use std::ops::Range;

/// Matches the AArch64 StoreCdylib ELF segment alignment.
const ALIGN: usize = 0x10000;

/// Sorted, disjoint, coalesced free ranges expressed as offsets from the mapping base.
struct FreeList {
    blocks: Vec<Range<usize>>,
}

impl FreeList {
    fn new(base_addr: usize, map_len: usize) -> Self {
        // mmap only guarantees page alignment. Keep the unaligned prefix and suffix
        // inside the reservation, but never hand them out.
        let start = (ALIGN - base_addr % ALIGN) % ALIGN;
        let end = start + map_len.saturating_sub(start) / ALIGN * ALIGN;
        let blocks = (start < end).then_some(start..end).into_iter().collect();
        Self { blocks }
    }

    fn allocate(&mut self, len: usize) -> Option<Range<usize>> {
        if len == 0 {
            return None;
        }
        let len = len.checked_next_multiple_of(ALIGN)?;
        let index = self.blocks.iter().position(|block| block.len() >= len)?;
        let block = &mut self.blocks[index];
        let range = block.start..block.start + len;
        block.start = range.end;
        if block.start == block.end {
            self.blocks.remove(index);
        }
        Some(range)
    }

    /// Returns exactly one range previously taken by `allocate`.
    fn release(&mut self, range: Range<usize>) {
        let index = self
            .blocks
            .partition_point(|block| block.start < range.start);
        let left = index.checked_sub(1).map(|i| &self.blocks[i]);
        let right = self.blocks.get(index);
        debug_assert!(!range.is_empty());
        debug_assert!(left.is_none_or(|block| block.end <= range.start));
        debug_assert!(right.is_none_or(|block| range.end <= block.start));

        match (
            left.is_some_and(|block| block.end == range.start),
            right.is_some_and(|block| block.start == range.end),
        ) {
            (true, true) => {
                let right = self.blocks.remove(index);
                self.blocks[index - 1].end = right.end;
            }
            (true, false) => self.blocks[index - 1].end = range.end,
            (false, true) => self.blocks[index].start = range.start,
            (false, false) => self.blocks.insert(index, range),
        }
    }
}

#[cfg(all(target_os = "macos", target_arch = "aarch64"))]
pub(crate) use apple::JitArenaLease;

#[cfg(all(target_os = "macos", target_arch = "aarch64"))]
mod apple {
    use std::ptr::NonNull;
    use std::sync::{Mutex, OnceLock};

    use super::{ALIGN, FreeList, Range};
    use crate::error::{Error, Result};

    static ARENA: OnceLock<std::io::Result<JitArena>> = OnceLock::new();

    struct JitArena {
        base: NonNull<u8>,
        free: Mutex<FreeList>,
    }

    // SAFETY: The reservation lives for the process lifetime. The mutex serializes
    // ownership of its disjoint ranges, and write permissions are thread-local.
    unsafe impl Send for JitArena {}
    unsafe impl Sync for JitArena {}

    impl JitArena {
        fn reserve() -> std::io::Result<Self> {
            let mut last_error = None;
            for mib in [512, 256, 128] {
                // Leave room to advance the base to the next ELF alignment boundary.
                let map_len = (mib << 20) + ALIGN;
                let base = unsafe {
                    libc::mmap(
                        std::ptr::null_mut(),
                        map_len,
                        libc::PROT_READ | libc::PROT_WRITE | libc::PROT_EXEC,
                        libc::MAP_PRIVATE | libc::MAP_ANONYMOUS | libc::MAP_JIT,
                        -1,
                        0,
                    )
                };
                if base != libc::MAP_FAILED {
                    // A non-fixed anonymous mapping on macOS cannot start in page zero.
                    let base = NonNull::new(base.cast::<u8>()).expect("null MAP_JIT mapping");
                    return Ok(Self {
                        base,
                        free: Mutex::new(FreeList::new(base.as_ptr().addr(), map_len)),
                    });
                }
                last_error = Some(std::io::Error::last_os_error());
            }
            Err(last_error.expect("at least one MAP_JIT reservation attempt"))
        }
    }

    /// Owns an aligned range until the last reference to the loaded image is dropped.
    pub(crate) struct JitArenaLease {
        arena: &'static JitArena,
        range: Range<usize>,
        written: Vec<Range<usize>>,
    }

    impl JitArenaLease {
        pub(crate) fn allocate(len: usize) -> Result<Self> {
            let arena = ARENA
                .get_or_init(JitArena::reserve)
                .as_ref()
                .map_err(|error| {
                    Error::msg(format!("mmap for StoreCdylib JIT arena failed: {error}"))
                })?;
            let range = arena
                .free
                .lock()
                .unwrap_or_else(|error| error.into_inner())
                .allocate(len)
                .ok_or_else(|| {
                    Error::msg(format!(
                        "StoreCdylib JIT arena has no contiguous space for {len} bytes"
                    ))
                })?;
            Ok(Self {
                arena,
                range,
                written: Vec::new(),
            })
        }

        pub(crate) fn base(&self) -> *mut u8 {
            // SAFETY: allocate returns a nonempty range within the live mapping.
            unsafe { self.arena.base.as_ptr().add(self.range.start) }
        }

        pub(crate) fn write_segments(&mut self, segments: &[(usize, &[u8], bool)]) {
            self.written.reserve(segments.len());
            let _guard = WriteGuard::new();
            for &(offset, bytes, executable) in segments {
                assert!(offset <= self.range.len() && bytes.len() <= self.range.len() - offset);
                if bytes.is_empty() {
                    continue;
                }
                self.written.push(offset..offset + bytes.len());
                // SAFETY: The bounds check keeps the destination in the exclusive
                // lease, which is writable on this thread while the guard lives.
                // The input bytes do not alias the exclusive destination.
                unsafe {
                    let dst = self.base().add(offset);
                    std::ptr::copy_nonoverlapping(bytes.as_ptr(), dst, bytes.len());
                    if executable {
                        sys_icache_invalidate(dst.cast(), bytes.len());
                    }
                }
            }
        }
    }

    impl Drop for JitArenaLease {
        fn drop(&mut self) {
            if !self.written.is_empty() {
                let _guard = WriteGuard::new();
                // Clear only bytes previously written so gaps stay zero without
                // faulting in untouched pages. MADV_FREE can leave bytes resident.
                for range in &self.written {
                    // SAFETY: Each recorded range is still part of this exclusive lease.
                    unsafe { self.base().add(range.start).write_bytes(0, range.len()) };
                }
                // SAFETY: The lease spans whole pages. Advice may reclaim their
                // backing memory while leaving the MAP_JIT reservation intact.
                unsafe {
                    let _ = libc::madvise(self.base().cast(), self.range.len(), libc::MADV_FREE);
                }
            }
            self.arena
                .free
                .lock()
                .unwrap_or_else(|error| error.into_inner())
                .release(self.range.clone());
        }
    }

    struct WriteGuard;

    impl WriteGuard {
        fn new() -> Self {
            // SAFETY: The write scope runs entirely on this thread and never calls JIT code.
            unsafe { libc::pthread_jit_write_protect_np(0) };
            Self
        }
    }

    impl Drop for WriteGuard {
        fn drop(&mut self) {
            // SAFETY: All writes in this scope are complete, including on unwind.
            unsafe { libc::pthread_jit_write_protect_np(1) };
        }
    }

    // Declared by Apple's <libkern/OSCacheControl.h>, outside the libc crate bindings.
    unsafe extern "C" {
        fn sys_icache_invalidate(start: *mut libc::c_void, len: libc::size_t);
    }
}

#[cfg(test)]
mod tests {
    use std::sync::{Barrier, Mutex};

    use super::*;

    #[test]
    fn aligns_addresses_and_lengths_with_an_unaligned_mapping_base() {
        let base = 0x4000;
        let mut free = FreeList::new(base, 4 * ALIGN);
        let first = free.allocate(1).unwrap();
        let second = free.allocate(ALIGN + 1).unwrap();
        assert_eq!(first, 0xc000..0x1c000);
        assert_eq!((base + first.start) % ALIGN, 0);
        assert_eq!((base + second.start) % ALIGN, 0);
        assert_eq!(second, first.end..first.end + 2 * ALIGN);
        assert!(free.allocate(1).is_none());
        assert!(FreeList::new(base, ALIGN).allocate(1).is_none());
    }

    #[test]
    fn fragmentation_and_invalid_requests_leave_free_ranges_intact() {
        let mut free = FreeList::new(0, 5 * ALIGN);
        let leases: Vec<_> = (0..5).map(|_| free.allocate(1).unwrap()).collect();
        for index in [0, 2, 4] {
            free.release(leases[index].clone());
        }
        assert!(free.allocate(0).is_none());
        assert!(free.allocate(usize::MAX).is_none());
        assert!(free.allocate(2 * ALIGN).is_none());
        for index in [0, 2, 4] {
            assert_eq!(free.allocate(1).unwrap(), leases[index]);
        }
        assert!(free.allocate(1).is_none());
    }

    #[test]
    fn release_coalesces_with_left_right_and_both_neighbors() {
        let mut free = FreeList::new(0, 5 * ALIGN);
        let leases: Vec<_> = (0..5).map(|_| free.allocate(1).unwrap()).collect();
        free.release(leases[0].clone());
        free.release(leases[3].clone());
        free.release(leases[1].clone()); // Left only.
        free.release(leases[2].clone()); // Both.
        assert_eq!(free.blocks.len(), 1);
        assert_eq!(free.blocks[0], 0..4 * ALIGN);

        let first_four = free.allocate(4 * ALIGN).unwrap();
        free.release(leases[4].clone());
        free.release(first_four); // Right only.
        assert_eq!(free.allocate(5 * ALIGN), Some(0..5 * ALIGN));
    }

    #[test]
    fn concurrent_allocations_never_overlap_and_recover_full_capacity() {
        const THREADS: usize = 8;
        const ITERATIONS: usize = 400;
        const CAPACITY: usize = 4 * THREADS * ALIGN;
        let free = Mutex::new(FreeList::new(0, CAPACITY));
        let active = Mutex::new(Vec::<Range<usize>>::new());
        let ready = Barrier::new(THREADS);

        std::thread::scope(|scope| {
            for worker in 0..THREADS {
                let (free, active, ready) = (&free, &active, &ready);
                scope.spawn(move || {
                    for i in 0..ITERATIONS {
                        let len = (1 + (worker + i) % 3) * ALIGN;
                        let lease = free.lock().unwrap().allocate(len);
                        let overlap = lease.as_ref().is_some_and(|lease| {
                            let mut active = active.lock().unwrap();
                            let overlap = active
                                .iter()
                                .any(|other| lease.start < other.end && other.start < lease.end);
                            active.push(lease.clone());
                            overlap
                        });
                        if i == 0 {
                            // Make the initial leases coexist before any worker frees one.
                            ready.wait();
                        }
                        assert!(!overlap, "concurrent leases overlap");
                        let Some(lease) = lease else {
                            assert_ne!(i, 0);
                            continue;
                        };
                        std::thread::yield_now();
                        {
                            let mut active = active.lock().unwrap();
                            let index = active.iter().position(|other| *other == lease).unwrap();
                            active.swap_remove(index);
                        }
                        free.lock().unwrap().release(lease);
                    }
                });
            }
        });

        assert!(active.into_inner().unwrap().is_empty());
        assert_eq!(
            free.into_inner().unwrap().allocate(CAPACITY),
            Some(0..CAPACITY)
        );
    }
}
