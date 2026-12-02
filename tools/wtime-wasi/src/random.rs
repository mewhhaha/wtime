//! Safe, zero-dependency entropy sources for WASI `random_get`.

use std::collections::hash_map::RandomState;
use std::hash::{BuildHasher, Hasher};

use crate::types::Errno;

/// Random number generator configured for WASI `random_get`.
#[derive(Clone, Debug, Default)]
pub enum RandomSource {
    /// Operating-system entropy using safe standard-library APIs (`/dev/urandom` on Unix;
    /// OS-seeded [`RandomState`] hashing on other platforms).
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

    #[cfg(unix)]
    {
        use std::fs::File;
        use std::io::Read;
        if let Ok(mut urandom) = File::open("/dev/urandom")
            && urandom.read_exact(dst).is_ok()
        {
            return Ok(());
        }
    }

    // Cross-platform safe fallback (and primary path on Windows):
    // `RandomState::new()` draws fresh OS CSPRNG seed material from Rust `std`
    // (e.g., `ProcessPrng`/`BCryptGenRandom` on Windows, `getrandom` on Unix).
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
