// Compiled into the generated Blot core crate. No references to the entire
// reservation are formed: concurrent workers may access disjoint byte ranges.
use super::{R, Trap};
use std::ptr;
use std::sync::{Mutex, MutexGuard};

#[derive(Clone, Copy, Default)]
pub struct BlotMemory<const WRITABLE: bool = true> {
    ptr: *mut u8,
    len: usize,
    // Workers may address the same bytes. Only worker mem0 accesses take
    // this per-instance lock; computation and reads of RO views stay parallel.
    worker_lock: *const Mutex<()>,
}

impl<const W: bool> BlotMemory<W> {
    /// # Safety
    /// The caller keeps the span allocated and readable (and writable for W)
    /// for every access through this descriptor or a copy. Distinct writable
    /// reservations must be disjoint, and concurrent accesses race-free.
    pub unsafe fn new(ptr: *mut u8, len: usize) -> Self {
        Self {
            ptr,
            len,
            worker_lock: ptr::null(),
        }
    }

    /// # Safety
    /// The lock must live for every access through the returned descriptor.
    pub unsafe fn for_worker(mut self, lock: &Mutex<()>) -> Self {
        self.worker_lock = lock;
        self
    }

    fn lock(&self) -> Option<MutexGuard<'_, ()>> {
        unsafe { self.worker_lock.as_ref() }.map(|lock| lock.lock().unwrap())
    }

    pub fn len(self) -> usize {
        self.len
    }

    pub fn as_mut_ptr(self) -> *mut u8 {
        self.ptr
    }

    pub fn active(self, len: usize) -> Self {
        Self {
            len: len.min(self.len),
            ..self
        }
    }

    pub fn overlaps(self, start: usize, end: usize) -> bool {
        let base = self.ptr.addr();
        self.len != 0 && start != end && base < end && start < base + self.len
    }

    fn range(self, address: u32, offset: u64, count: usize) -> R<*mut u8> {
        let at = usize::try_from(offset)
            .ok()
            .and_then(|offset| offset.checked_add(address as usize))
            .filter(|&at| at <= self.len && count <= self.len - at)
            .ok_or(Trap::OutOfBounds)?;
        Ok(self.ptr.wrapping_add(at))
    }

    pub fn load<const N: usize>(self, address: u32, offset: u64) -> R<[u8; N]> {
        let ptr = self.range(address, offset, N)?;
        if N == 0 {
            return Ok([0; N]);
        }
        let _guard = self.lock();
        Ok(unsafe { ptr.cast::<[u8; N]>().read_unaligned() })
    }
}

impl BlotMemory<true> {
    pub fn store<const N: usize>(self, address: u32, offset: u64, bytes: [u8; N]) -> R<()> {
        let dst = self.range(address, offset, N)?;
        if N != 0 {
            let _guard = self.lock();
            unsafe { dst.cast::<[u8; N]>().write_unaligned(bytes) };
        }
        Ok(())
    }

    pub fn fill(self, address: u32, value: u8, count: u32) -> R<()> {
        let dst = self.range(address, 0, count as usize)?;
        if count != 0 {
            let _guard = self.lock();
            unsafe { dst.write_bytes(value, count as usize) };
        }
        Ok(())
    }

    pub fn copy_from<const W: bool>(
        self,
        dst: u32,
        source: BlotMemory<W>,
        src: u32,
        count: u32,
    ) -> R<()> {
        let n = count as usize;
        let to = self.range(dst, 0, n)?;
        let from = source.range(src, 0, n)?;
        if n != 0 {
            // A guest has only one worker-shared reservation, memory zero.
            let _guard = if self.worker_lock.is_null() {
                source.lock()
            } else {
                self.lock()
            };
            if self.ptr == source.ptr {
                unsafe { ptr::copy(from, to, n) };
            } else {
                unsafe { ptr::copy_nonoverlapping(from, to, n) };
            }
        }
        Ok(())
    }

    pub fn init(self, address: u64, data: &[u8]) -> R<()> {
        let dst = self.range(0, address, data.len())?;
        if !data.is_empty() {
            let _guard = self.lock();
            unsafe { ptr::copy(data.as_ptr(), dst, data.len()) };
        }
        Ok(())
    }
}
