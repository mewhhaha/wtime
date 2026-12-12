//! Private Linux x64 code slabs. No writable aliases after publication.

use std::ffi::c_void;
use std::ptr::NonNull;
use wtime_aot::x64::TierPatch;

pub(super) struct Mapping {
    ptr: NonNull<u8>,
    len: usize,
}

// SAFETY: sole ownership of a process-wide anonymous mapping transfers
// from the compiler worker to the instance. No borrowed views escape.
unsafe impl Send for Mapping {}

impl Drop for Mapping {
    fn drop(&mut self) {
        // SAFETY: exactly one matching successful mmap.
        unsafe {
            libc::munmap(self.ptr.as_ptr().cast(), self.len);
        }
    }
}

impl Mapping {
    fn near(call: usize, len: usize) -> Result<Self, String> {
        // x64 calls and shared constants use signed 32-bit displacements.
        // Hints only, never replace an existing mapping. The linker also
        // checks the displacement of every individual relocation.
        for distance in (0..=1024).step_by(32) {
            for hint in [
                call.saturating_add(distance << 20),
                call.saturating_sub(distance << 20),
            ] {
                // SAFETY: anonymous allocation, no file or existing pointers used.
                let raw = unsafe {
                    libc::mmap(
                        hint as *mut c_void,
                        len,
                        libc::PROT_READ | libc::PROT_WRITE,
                        libc::MAP_PRIVATE | libc::MAP_ANONYMOUS,
                        -1,
                        0,
                    )
                };
                if raw == libc::MAP_FAILED {
                    return Err(std::io::Error::last_os_error().to_string());
                }
                let ptr = NonNull::new(raw.cast::<u8>()).ok_or("null mapping")?;
                let mapping = Self { ptr, len };
                if (raw as usize).abs_diff(call) <= 1 << 30 {
                    return Ok(mapping);
                }
            }
        }
        Err("no mapping within range of the baseline".into())
    }

    pub(super) fn load(
        patch: TierPatch<'_>,
        installed: &[usize],
        call: usize,
    ) -> Result<(Self, Vec<(usize, usize)>), String> {
        let text = patch.text_bytes();
        let mapping = Self::near(call, patch.mapped_bytes())?;
        let ptr = mapping.ptr.as_ptr();
        // SAFETY: freshly allocated, exclusive, zero-initialized memory.
        let bytes = unsafe { std::slice::from_raw_parts_mut(ptr, mapping.len) };
        let entries = patch.link_with_targets(call, bytes, installed)?;
        // SAFETY: the compiler splits the mapping on a page boundary. Set
        // data read-only first, then mark the text prefix read-execute.
        unsafe {
            if libc::mprotect(ptr.cast(), mapping.len, libc::PROT_READ) != 0
                || libc::mprotect(ptr.cast(), text, libc::PROT_READ | libc::PROT_EXEC) != 0
            {
                return Err(std::io::Error::last_os_error().to_string());
            }
        }
        Ok((mapping, entries))
    }
}
