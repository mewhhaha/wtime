//! SHA-256 (FIPS 180-4), for the build cache's content keys.

use sha2::{Digest, Sha256 as Engine};

/// Incremental SHA-256 with runtime-selected hardware acceleration.
#[derive(Clone, Default)]
pub struct Sha256(Engine);

impl Sha256 {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn update(&mut self, bytes: &[u8]) {
        self.0.update(bytes);
    }

    pub fn finish(self) -> [u8; 32] {
        self.0.finalize().into()
    }

    pub fn hex(self) -> String {
        to_hex(&self.finish())
    }
}

pub fn to_hex(digest: &[u8; 32]) -> String {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut out = String::with_capacity(64);
    for &b in digest {
        out.push(HEX[(b >> 4) as usize] as char);
        out.push(HEX[(b & 0xf) as usize] as char);
    }
    out
}

pub fn digest(bytes: &[u8]) -> [u8; 32] {
    let mut hash = Sha256::new();
    hash.update(bytes);
    hash.finish()
}

pub fn hex(bytes: &[u8]) -> String {
    to_hex(&digest(bytes))
}

/// Chunk size for parallel 256 KiB Merkle SHA-256 artifact sidecars (`merkle256k:<64-hex>`).
pub const MERKLE_CHUNK_BYTES: usize = 256 << 10;
const MERKLE_PREFIX: &str = "merkle256k:";

/// Computes a deterministic SHA-256 Merkle root over `chunk_bytes`-sized chunks with domain tag
/// `domain` in parallel across up to 16 threads using dynamic work-stealing. Uses fallible
/// allocation and `spawn_scoped` with inline fallback.
pub fn parallel_merkle_digest_with_chunk(
    domain: &[u8],
    bytes: &[u8],
    chunk_bytes: usize,
) -> Option<[u8; 32]> {
    merkle_digest_with_workers(domain, bytes, chunk_bytes, 16)
}

/// Keep background hashing within the caller's worker budget.
pub(crate) fn merkle_digest_with_workers(
    domain: &[u8],
    bytes: &[u8],
    chunk_bytes: usize,
    workers: usize,
) -> Option<[u8; 32]> {
    use std::sync::atomic::{AtomicUsize, Ordering};
    if bytes.len() <= chunk_bytes {
        let mut h = Sha256::new();
        h.update(domain);
        h.update(&(bytes.len() as u64).to_le_bytes());
        h.update(&digest(bytes));
        return Some(h.finish());
    }
    let n_chunks = bytes.len().div_ceil(chunk_bytes);
    let mut leaf_hashes: Vec<[u8; 32]> = Vec::new();
    leaf_hashes.try_reserve_exact(n_chunks).ok()?;
    leaf_hashes.resize(n_chunks, [0u8; 32]);
    let n_threads = std::thread::available_parallelism()
        .map_or(1, |n| n.get())
        .min(workers.max(1))
        .min(n_chunks);
    let next_chunk = AtomicUsize::new(0);
    let mut local_slots: Vec<Vec<(usize, [u8; 32])>> = Vec::new();
    local_slots.try_reserve_exact(n_threads).ok()?;
    for _ in 0..n_threads {
        local_slots.push(Vec::new());
    }
    std::thread::scope(|s| {
        let next_ref = &next_chunk;
        let run_worker = |out: &mut Vec<(usize, [u8; 32])>| {
            loop {
                let idx = next_ref.fetch_add(1, Ordering::Relaxed);
                if idx >= n_chunks {
                    break;
                }
                let off = idx * chunk_bytes;
                let end = (off + chunk_bytes).min(bytes.len());
                out.push((idx, digest(&bytes[off..end])));
            }
        };
        let mut rem = local_slots.as_mut_slice();
        while let Some((first, rest)) = rem.split_first_mut() {
            rem = rest;
            if rem.is_empty() {
                run_worker(first);
            } else {
                let _ = std::thread::Builder::new().spawn_scoped(s, move || run_worker(first));
            }
        }
    });
    for slot_vec in &local_slots {
        for &(idx, d) in slot_vec {
            leaf_hashes[idx] = d;
        }
    }
    let mut root = Sha256::new();
    root.update(domain);
    root.update(&(bytes.len() as u64).to_le_bytes());
    for leaf in &leaf_hashes {
        root.update(leaf);
    }
    Some(root.finish())
}

/// Computes a deterministic SHA-256 Merkle root over 256 KiB chunks with domain tag `domain`
/// in parallel across up to 16 threads. Uses fallible allocation and `spawn_scoped` with inline fallback.
pub fn parallel_merkle_digest_with_domain(domain: &[u8], bytes: &[u8]) -> Option<[u8; 32]> {
    parallel_merkle_digest_with_chunk(domain, bytes, MERKLE_CHUNK_BYTES)
}

/// Computes a deterministic SHA-256 Merkle root over 256 KiB chunks in parallel across up to 16
/// threads. Uses fallible allocation and `spawn_scoped` with inline fallback.
pub fn parallel_merkle_digest(bytes: &[u8]) -> Option<[u8; 32]> {
    parallel_merkle_digest_with_domain(b"WTIME-MERKLE256K-1", bytes)
}

/// Computes the integrity sidecar digest for a cached build artifact.
///
/// Small artifacts (`<= 256 KiB`) emit plain 64-hex standard FIPS 180-4 SHA-256 (matching
/// `sha256sum`); large artifacts (`> 256 KiB`) emit a self-describing `merkle256k:<64-hex>`
/// parallel SHA-256 Merkle root so multi-MiB `.so` publication and cache-hit verification scale
/// across cores.
pub fn artifact_sidecar_digest(bytes: &[u8]) -> String {
    if bytes.len() > MERKLE_CHUNK_BYTES
        && let Some(root) = parallel_merkle_digest(bytes)
    {
        return format!("{MERKLE_PREFIX}{}", to_hex(&root));
    }
    hex(bytes)
}

/// Verifies `bytes` against an integrity sidecar line (plain 64-hex SHA-256 or `merkle256k:<64-hex>`).
pub fn verify_artifact_sidecar(bytes: &[u8], expected_trimmed: &str) -> bool {
    if let Some(expected_hex) = expected_trimmed.strip_prefix(MERKLE_PREFIX) {
        expected_hex.len() == 64
            && parallel_merkle_digest(bytes).is_some_and(|root| to_hex(&root) == expected_hex)
    } else {
        expected_trimmed.len() == 64 && hex(bytes) == expected_trimmed
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn known_digests() {
        assert_eq!(
            hex(b""),
            "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855"
        );
        assert_eq!(
            hex(b"abc"),
            "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
        );
        assert_eq!(
            hex(b"abcdbcdecdefdefgefghfghighijhijkijkljklmklmnlmnomnopnopq"),
            "248d6a61d20638b8e5c026930c3e6039a33ce45964ff2167f6ecedd419db06c1"
        );
        let mut million = Sha256::new();
        for _ in 0..1000 {
            million.update(&[b'a'; 1000]);
        }
        assert_eq!(
            million.hex(),
            "cdc76e5c9914fb9281a1c7e284d73e67f1809a48a497200e046d39ccc7112cd0"
        );
        // Boundary lengths around 55/56/63/64/65/128 bytes
        for len in [55usize, 56, 57, 63, 64, 65, 119, 120, 128, 129] {
            let data: Vec<u8> = (0..len).map(|i| (i * 31) as u8).collect();
            let one_shot = hex(&data);
            let mut inc = Sha256::new();
            for ch in data.chunks(7) {
                inc.update(ch);
            }
            assert_eq!(one_shot, inc.hex(), "mismatch at len {len}");
        }
        // Verify sidecar helper on both small (plain 64-hex) and large (>256 KiB merkle256k) payloads.
        let small_dig = artifact_sidecar_digest(b"hello-small");
        assert_eq!(small_dig.len(), 64);
        assert!(verify_artifact_sidecar(b"hello-small", &small_dig));
        assert!(!verify_artifact_sidecar(b"hello-smalL", &small_dig));

        let mut big = vec![0x5au8; MERKLE_CHUNK_BYTES * 2 + 17];
        for (i, b) in big.iter_mut().enumerate() {
            *b = (i.wrapping_mul(131) ^ (i >> 8)) as u8;
        }
        let big_dig = artifact_sidecar_digest(&big);
        assert!(big_dig.starts_with(MERKLE_PREFIX));
        assert!(verify_artifact_sidecar(&big, &big_dig));
        // Flip a byte in the middle chunk and confirm tamper detection.
        big[MERKLE_CHUNK_BYTES + 5] ^= 0x01;
        assert!(!verify_artifact_sidecar(&big, &big_dig));

        // Verify multi-chunk Merkle root against scalar `digest` leaf by leaf.
        let mut huge = vec![0u8; MERKLE_CHUNK_BYTES * 5 + 37];
        for (i, b) in huge.iter_mut().enumerate() {
            *b = (i.wrapping_mul(29) ^ (i >> 7)) as u8;
        }
        let huge_dig = artifact_sidecar_digest(&huge);
        assert!(verify_artifact_sidecar(&huge, &huge_dig));
        let mut manual = Sha256::new();
        manual.update(b"WTIME-MERKLE256K-1");
        manual.update(&(huge.len() as u64).to_le_bytes());
        for ch in huge.chunks(MERKLE_CHUNK_BYTES) {
            manual.update(&digest(ch));
        }
        assert_eq!(huge_dig, format!("{MERKLE_PREFIX}{}", manual.hex()));
    }
}
