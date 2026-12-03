//! Opt-in x86-64 Linux hardware Memory Protection Keys (MPK / PKU) linear-memory isolation.
//!
//! When enabled via [`crate::PoolingAllocationConfig::memory_protection_keys`] or
//! [`crate::Config::memory_protection_keys`] (`Enabled::Yes` or `Enabled::Auto` on a PKU-capable
//! x86-64 Linux host):
//! - Each [`crate::Engine`] allocates an isolated pool of kernel protection keys (`SYS_pkey_alloc`,
//!   keys `1..=15`) and frees them on drop (`SYS_pkey_free`).
//! - Each [`crate::Store`] leases a protection key (`1..=15`) and tags its private linear memory
//!   pages via `SYS_pkey_mprotect(..., pkey)`.
//! - Host Rust code runs with `PKRU` allowing host access (pkey `0` + active Store memories).
//! - Immediately before entering compiled Wasm code, an RAII `PkeyGuestGuard` updates the hardware
//!   `PKRU` register via `wrpkru` to deny both read and write (`AD=1, WD=1`) for every non-zero
//!   protection key other than the active Store's key, keeping pkey `0` (stack, code, GC heap,
//!   globals) and the active Store's linear memory RW-accessible.
//! - On normal return, host callback escape (`store_host_call_cb`), fiber suspension, OR
//!   `siglongjmp` trap unwind, `PKRU` is deterministically restored to its saved host value.

use std::sync::{Arc, Mutex};

use crate::error::{Error, Result};

/// Maximum number of user-allocatable x86-64 hardware protection keys (`1..=15`; key `0` is default).
pub const MAX_HARDWARE_PKEYS: usize = 15;

/// Returns `true` if the current host CPU, OS kernel, and process sandbox support x86-64 Linux
/// hardware Memory Protection Keys (PKU / MPK).
pub fn is_supported() -> bool {
    #[cfg(all(target_os = "linux", target_arch = "x86_64"))]
    {
        static SUPPORTED: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
        *SUPPORTED.get_or_init(|| {
            // Verify CPUID leaf 7 subleaf 0 ECX bit 3 (PKU) & bit 4 (OSPKE: OS CR4.PKE enabled).
            let max_leaf = std::arch::x86_64::__cpuid(0).eax;
            if max_leaf < 7 {
                return false;
            }
            let ecx = std::arch::x86_64::__cpuid_count(7, 0).ecx;
            if (ecx & ((1 << 3) | (1 << 4))) != ((1 << 3) | (1 << 4)) {
                return false;
            }
            // Probe the kernel directly so seccomp / disabled CR4.PKE (`ospke`) fail closed.
            let pkey = unsafe { libc::syscall(libc::SYS_pkey_alloc, 0usize, 0usize) };
            if pkey <= 0 || pkey > MAX_HARDWARE_PKEYS as libc::c_long {
                if pkey >= 0 {
                    unsafe {
                        let _ = libc::syscall(libc::SYS_pkey_free, pkey as libc::c_int);
                    }
                }
                return false;
            }
            unsafe {
                let _ = libc::syscall(libc::SYS_pkey_free, pkey as libc::c_int);
            }
            true
        })
    }
    #[cfg(not(all(target_os = "linux", target_arch = "x86_64")))]
    {
        false
    }
}

/// Reads the current thread's x86-64 `PKRU` register (`0` on non-PKU targets).
#[inline(always)]
pub(crate) unsafe fn read_pkru() -> u32 {
    #[cfg(all(target_os = "linux", target_arch = "x86_64"))]
    {
        let eax: u32;
        unsafe {
            std::arch::asm!(
                "xor ecx, ecx",
                "rdpkru",
                out("eax") eax,
                out("ecx") _,
                out("edx") _,
                options(nomem, nostack, preserves_flags),
            );
        }
        eax
    }
    #[cfg(not(all(target_os = "linux", target_arch = "x86_64")))]
    {
        0
    }
}

/// Writes the current thread's x86-64 `PKRU` register (no-op on non-PKU targets).
#[inline(always)]
pub(crate) unsafe fn write_pkru(pkru: u32) {
    #[cfg(all(target_os = "linux", target_arch = "x86_64"))]
    unsafe {
        std::arch::asm!(
            "xor ecx, ecx",
            "xor edx, edx",
            "wrpkru",
            in("eax") pkru,
            out("ecx") _,
            out("edx") _,
            options(nomem, nostack, preserves_flags),
        );
    }
    #[cfg(not(all(target_os = "linux", target_arch = "x86_64")))]
    {
        let _ = pkru;
    }
}

/// Ensures the current host OS thread's `PKRU` allows RW host access to `pkey` (Linux
/// `SYS_pkey_alloc` only updates the calling thread's `PKRU`, leaving pre-existing sibling threads
/// with access disabled until they clear the key's two `PKRU` bits).
#[inline(always)]
pub(crate) fn ensure_host_access(pkey: Option<u8>) {
    if let Some(k) = pkey {
        let cur = unsafe { read_pkru() };
        let mask = 0b11u32 << (u32::from(k) * 2);
        if (cur & mask) != 0 {
            unsafe { write_pkru(cur & !mask) };
        }
    }
}

/// Computes the hardware `PKRU` value enforced while executing guest Wasm inside a Store tagged
/// with `allowed_pkey` (`1..=15`): pkey `0` and `allowed_pkey` are RW (`0b00`), while every other
/// non-zero protection key has Access Disable + Write Disable (`0b11`).
#[inline(always)]
pub(crate) fn guest_pkru_for_pkey(allowed_pkey: u8) -> u32 {
    debug_assert!((1..=MAX_HARDWARE_PKEYS as u8).contains(&allowed_pkey));
    0xFFFF_FFFCu32 & !(0b11u32 << (u32::from(allowed_pkey) * 2))
}

/// Applies `mprotect` + hardware protection key tagging (`SYS_pkey_mprotect` on Linux x86-64).
/// Passing `pkey == 0` resets pages back to default protection key `0` when MPK is supported.
#[inline]
pub(crate) unsafe fn pkey_mprotect(
    addr: *mut libc::c_void,
    len: usize,
    prot: libc::c_int,
    pkey: u8,
) -> libc::c_int {
    #[cfg(all(target_os = "linux", target_arch = "x86_64"))]
    {
        if pkey != 0 || is_supported() {
            return unsafe {
                libc::syscall(
                    libc::SYS_pkey_mprotect,
                    addr,
                    len,
                    prot as libc::c_long,
                    pkey as libc::c_long,
                ) as libc::c_int
            };
        }
    }
    #[cfg(not(all(target_os = "linux", target_arch = "x86_64")))]
    let _ = pkey;
    unsafe { libc::mprotect(addr, len, prot) }
}

/// RAII handle owning one kernel-allocated protection key (`1..=15`).
struct OwnedPkey(u8);

impl Drop for OwnedPkey {
    fn drop(&mut self) {
        #[cfg(all(target_os = "linux", target_arch = "x86_64"))]
        unsafe {
            let _ = libc::syscall(libc::SYS_pkey_free, self.0 as libc::c_int);
        }
    }
}

struct MpkPoolInner {
    max_keys: usize,
    /// All kernel protection keys currently owned by this `Engine` (freed on `Engine` drop).
    owned: Vec<OwnedPkey>,
    /// Unused pkeys immediately available for exclusive assignment to new `Store`s.
    free: Vec<u8>,
    /// Round-robin cursor used only when more than `max_keys` Stores are live simultaneously.
    stripe_cursor: usize,
}

/// Engine-scoped pool of hardware protection keys (`1..=15`).
pub(crate) struct MpkPool {
    inner: Mutex<MpkPoolInner>,
}

impl MpkPool {
    /// Allocates an initial kernel protection key to verify availability and creates the pool.
    pub(crate) fn new(max_keys: usize) -> Result<Arc<Self>> {
        if !is_supported() {
            return Err(Error::msg(
                "memory protection keys (MPK) are unsupported on this host",
            ));
        }
        let max_keys = max_keys.clamp(1, MAX_HARDWARE_PKEYS);
        let first = alloc_kernel_pkey().ok_or_else(|| {
            Error::msg("memory protection keys (MPK) exhausted: SYS_pkey_alloc failed")
        })?;
        Ok(Arc::new(Self {
            inner: Mutex::new(MpkPoolInner {
                max_keys,
                owned: vec![first],
                free: vec![0], // index 0 in `owned`
                stripe_cursor: 0,
            }),
        }))
    }

    /// Leases a protection key for one `Store`, preferring an exclusively unused key before
    /// lazily allocating up to `max_keys` kernel keys and striping only beyond `max_keys`.
    pub(crate) fn lease(self: &Arc<Self>) -> MpkLease {
        let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(slot_idx) = inner.free.pop() {
            let pkey = inner.owned[slot_idx as usize].0;
            return MpkLease {
                pool: Arc::clone(self),
                pkey,
                exclusive_slot: Some(slot_idx),
            };
        }
        if inner.owned.len() < inner.max_keys
            && let Some(owned) = alloc_kernel_pkey()
        {
            let pkey = owned.0;
            let slot_idx = inner.owned.len() as u8;
            inner.owned.push(owned);
            return MpkLease {
                pool: Arc::clone(self),
                pkey,
                exclusive_slot: Some(slot_idx),
            };
        }
        // More live Stores than available hardware keys: stripe across owned keys.
        let idx = inner.stripe_cursor % inner.owned.len();
        inner.stripe_cursor = inner.stripe_cursor.wrapping_add(1);
        let pkey = inner.owned[idx].0;
        MpkLease {
            pool: Arc::clone(self),
            pkey,
            exclusive_slot: None,
        }
    }
}

fn alloc_kernel_pkey() -> Option<OwnedPkey> {
    #[cfg(all(target_os = "linux", target_arch = "x86_64"))]
    {
        let pkey = unsafe { libc::syscall(libc::SYS_pkey_alloc, 0usize, 0usize) };
        if pkey >= 1 && pkey <= MAX_HARDWARE_PKEYS as libc::c_long {
            return Some(OwnedPkey(pkey as u8));
        }
        if pkey == 0 {
            unsafe {
                let _ = libc::syscall(libc::SYS_pkey_free, 0 as libc::c_int);
            }
        }
        None
    }
    #[cfg(not(all(target_os = "linux", target_arch = "x86_64")))]
    {
        None
    }
}

/// Per-`Store` lease of a hardware protection key (`1..=15`).
///
/// Must be declared AFTER `StoreInner::memories` so all linear memory mappings are reset to pkey
/// `0` or unmapped before this lease returns its exclusive key slot to [`MpkPool`].
pub(crate) struct MpkLease {
    pool: Arc<MpkPool>,
    pkey: u8,
    exclusive_slot: Option<u8>,
}

impl MpkLease {
    #[inline]
    pub(crate) fn pkey(&self) -> u8 {
        self.pkey
    }
}

impl Drop for MpkLease {
    fn drop(&mut self) {
        if let Some(slot_idx) = self.exclusive_slot.take() {
            let mut inner = self.pool.inner.lock().unwrap_or_else(|e| e.into_inner());
            inner.free.push(slot_idx);
        }
    }
}

/// RAII guard restricting `PKRU` to `allowed_pkey` (plus pkey `0`) for the duration of a guest
/// Wasm call, and restoring the saved `PKRU` on normal return OR `siglongjmp` unwind.
pub(crate) struct PkeyGuestGuard {
    saved_pkru: u32,
    active: bool,
}

impl PkeyGuestGuard {
    #[inline(always)]
    pub(crate) fn enter(pkey: Option<u8>) -> Self {
        let Some(k) = pkey else {
            return Self {
                saved_pkru: 0,
                active: false,
            };
        };
        let saved_pkru = unsafe { read_pkru() } & !(0b11u32 << (u32::from(k) * 2));
        unsafe { write_pkru(guest_pkru_for_pkey(k)) };
        Self {
            saved_pkru,
            active: true,
        }
    }

    /// Immediately restores the saved `PKRU` (used right after `sigsetjmp` trap unwind, since the
    /// Linux signal handler runs with default restrictive `PKRU` and `siglongjmp` does not restore it).
    #[inline(always)]
    pub(crate) fn restore_now(&self) {
        if self.active {
            unsafe { write_pkru(self.saved_pkru) };
        }
    }
}

impl Drop for PkeyGuestGuard {
    #[inline(always)]
    fn drop(&mut self) {
        if self.active {
            unsafe { write_pkru(self.saved_pkru) };
        }
    }
}

/// RAII guard temporarily lifting guest `PKRU` restrictions (`PKRU = 0`) while executing a Rust
/// host callback (`store_host_call_cb`) or suspending a guest fiber back to the host executor,
/// and re-applying `guest_pkru_for_pkey(k)` on return to guest Wasm.
pub(crate) struct PkeyHostEscapeGuard {
    resume_pkru: u32,
    active: bool,
}

impl PkeyHostEscapeGuard {
    #[inline(always)]
    pub(crate) fn enter(pkey: Option<u8>) -> Self {
        let Some(k) = pkey else {
            return Self {
                resume_pkru: 0,
                active: false,
            };
        };
        // Host code runs with all pkeys accessible (`0`); re-enforce guest `PKRU` on return.
        unsafe { write_pkru(0) };
        Self {
            resume_pkru: guest_pkru_for_pkey(k),
            active: true,
        }
    }
}

impl Drop for PkeyHostEscapeGuard {
    #[inline(always)]
    fn drop(&mut self) {
        if self.active {
            unsafe { write_pkru(self.resume_pkru) };
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hardware_pkru_guard_enforces_per_key_bits_and_restores_on_escape_and_drop() {
        if !is_supported() {
            return;
        }
        let pool = MpkPool::new(4).expect("MpkPool::new");
        let l1 = pool.lease();
        let l2 = pool.lease();
        let k1 = l1.pkey();
        let k2 = l2.pkey();
        assert_ne!(k1, k2);

        let before = unsafe { read_pkru() };
        {
            let _guest = PkeyGuestGuard::enter(Some(k1));
            let in_guest = unsafe { read_pkru() };
            // Pkey 0 and k1 are RW (0b00); k2 is Access+Write Disabled (0b11).
            assert_eq!(in_guest & 0b11, 0);
            assert_eq!((in_guest >> (u32::from(k1) * 2)) & 0b11, 0);
            assert_eq!((in_guest >> (u32::from(k2) * 2)) & 0b11, 0b11);
            {
                let _escape = PkeyHostEscapeGuard::enter(Some(k1));
                let in_host = unsafe { read_pkru() };
                assert_eq!((in_host >> (u32::from(k2) * 2)) & 0b11, 0);
            }
            let back_in_guest = unsafe { read_pkru() };
            assert_eq!((back_in_guest >> (u32::from(k2) * 2)) & 0b11, 0b11);
        }
        let after = unsafe { read_pkru() };
        assert_eq!(after, before & !(0b11u32 << (u32::from(k1) * 2)));
    }
}
