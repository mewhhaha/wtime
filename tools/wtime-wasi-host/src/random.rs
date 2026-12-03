//! Entropy sources for WASI `random_get` (OS CSPRNG and deterministic seeded PRNG).

#[cfg(not(any(target_os = "macos", windows)))]
use std::collections::hash_map::RandomState;
#[cfg(not(any(target_os = "macos", windows)))]
use std::hash::{BuildHasher, Hasher};

use crate::types::Errno;

#[cfg(windows)]
mod win_bcrypt {
    use std::ffi::c_void;

    /// `BCRYPT_USE_SYSTEM_PREFERRED_RNG` (`bcrypt.h` = `0x00000002`).
    pub(super) const BCRYPT_USE_SYSTEM_PREFERRED_RNG: u32 = 0x0000_0002;

    #[link(name = "bcrypt")]
    unsafe extern "system" {
        pub(super) fn BCryptGenRandom(
            h_algorithm: *mut c_void,
            pb_buffer: *mut u8,
            cb_buffer: u32,
            dw_flags: u32,
        ) -> i32;
    }
}

/// Random number generator configured for WASI `random_get`.
#[derive(Clone, Debug, Default)]
pub enum RandomSource {
    /// Operating-system CSPRNG (`getrandom` on Linux, `arc4random_buf` on macOS,
    /// `BCryptGenRandom` on Windows, with `/dev/urandom` fallback on other Unix targets).
    #[default]
    Os,
    /// Deterministic PRNG seeded with a 64-bit seed (useful for reproducible testing).
    Deterministic(u64),
}

#[derive(Debug)]
pub(crate) enum RandomEngine {
    Os { counter: u64 },
    Deterministic(SplitMix64),
}

impl RandomEngine {
    pub(crate) fn new(source: &RandomSource) -> Self {
        match source {
            RandomSource::Os => Self::Os { counter: 0 },
            RandomSource::Deterministic(seed) => Self::Deterministic(SplitMix64::new(*seed)),
        }
    }

    pub(crate) fn fill_bytes(&mut self, dst: &mut [u8]) -> Result<(), Errno> {
        match self {
            Self::Deterministic(rng) => {
                rng.fill_bytes(dst);
                Ok(())
            }
            Self::Os { counter } => fill_os_random(dst, counter),
        }
    }
}

/// Deterministic SplitMix64 generator for reproducible `random_get` output.
#[derive(Clone, Debug)]
pub(crate) struct SplitMix64 {
    state: u64,
}

impl SplitMix64 {
    pub(crate) const fn new(seed: u64) -> Self {
        Self { state: seed }
    }

    #[inline]
    pub(crate) fn next_u64(&mut self) -> u64 {
        self.state = self.state.wrapping_add(0x9e37_79b9_7f4a_7c15);
        let mut z = self.state;
        z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
        z ^ (z >> 31)
    }

    pub(crate) fn fill_bytes(&mut self, mut dst: &mut [u8]) {
        while !dst.is_empty() {
            let word = self.next_u64().to_le_bytes();
            let n = dst.len().min(word.len());
            dst[..n].copy_from_slice(&word[..n]);
            dst = &mut dst[n..];
        }
    }
}

fn fill_os_random(dst: &mut [u8], counter: &mut u64) -> Result<(), Errno> {
    if dst.is_empty() {
        return Ok(());
    }

    #[cfg(target_os = "linux")]
    {
        let mut filled = 0usize;
        while filled < dst.len() {
            let rem = &mut dst[filled..];
            // SAFETY: `rem` is a valid writable slice of length `rem.len()`.
            let rc = unsafe { libc::getrandom(rem.as_mut_ptr().cast(), rem.len(), 0) };
            if rc > 0 {
                filled += rc as usize;
                continue;
            }
            if rc == -1 {
                let err = std::io::Error::last_os_error().raw_os_error().unwrap_or(0);
                if err == libc::EINTR {
                    continue;
                }
                break;
            }
            break;
        }
        if filled == dst.len() {
            return Ok(());
        }
    }

    #[cfg(target_os = "macos")]
    {
        let _ = counter;
        // SAFETY: `dst` is a valid writable buffer of `dst.len()` bytes; `arc4random_buf`
        // cannot fail on Darwin.
        unsafe {
            libc::arc4random_buf(dst.as_mut_ptr().cast(), dst.len());
        }
        Ok(())
    }

    #[cfg(windows)]
    {
        let _ = counter;
        let mut offset = 0usize;
        while offset < dst.len() {
            let rem = &mut dst[offset..];
            let chunk = rem.len().min(i32::MAX as usize);
            // SAFETY: `rem` is a valid writable buffer of at least `chunk` bytes.
            let status = unsafe {
                win_bcrypt::BCryptGenRandom(
                    std::ptr::null_mut(),
                    rem.as_mut_ptr(),
                    chunk as u32,
                    win_bcrypt::BCRYPT_USE_SYSTEM_PREFERRED_RNG,
                )
            };
            if status < 0 {
                return Err(Errno::Io);
            }
            offset += chunk;
        }
        Ok(())
    }

    #[cfg(all(unix, not(target_os = "macos")))]
    {
        use std::fs::File;
        use std::io::Read;
        if let Ok(mut urandom) = File::open("/dev/urandom")
            && urandom.read_exact(dst).is_ok()
        {
            return Ok(());
        }
    }

    #[cfg(not(any(target_os = "macos", windows)))]
    {
        let mut offset = 0usize;
        while offset < dst.len() {
            let state = RandomState::new();
            let mut hasher = state.build_hasher();
            *counter = counter.wrapping_add(1);
            hasher.write_u64(*counter);
            let word = hasher.finish().to_le_bytes();
            let n = (dst.len() - offset).min(word.len());
            dst[offset..offset + n].copy_from_slice(&word[..n]);
            offset += n;
        }
        Ok(())
    }
}
