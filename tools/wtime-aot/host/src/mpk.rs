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

use std::cell::Cell;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

use crate::error::{Error, Result};

/// Maximum number of user-allocatable x86-64 hardware protection keys (`1..=15`; key `0` is default).
pub const MAX_HARDWARE_PKEYS: usize = 15;

static ANY_MPK_POOL_CREATED: AtomicBool = AtomicBool::new(false);

thread_local! {
    /// Host thread's saved `PKRU` before entering an active non-fiber `PkeyGuestGuard`.
    static ACTIVE_HOST_PKRU: Cell<Option<u32>> = const { Cell::new(None) };
}

/// Returns `true` once any `Engine` in this process has activated an [`MpkPool`].
#[inline(always)]
pub(crate) fn any_pool_created() -> bool {
    ANY_MPK_POOL_CREATED.load(Ordering::Acquire)
}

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
            // NOTE: `xor ecx, ecx` modifies EFLAGS, so `preserves_flags` MUST NOT be set.
            std::arch::asm!(
                "xor ecx, ecx",
                "rdpkru",
                out("eax") eax,
                out("ecx") _,
                out("edx") _,
                options(nomem, nostack),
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
        // NOTE: Omit `preserves_flags` (`xor` clobbers EFLAGS) and omit `nomem` so LLVM treats
        // `wrpkru` as a compiler memory barrier preventing protected linear-memory loads/stores
        // from being reordered across PKRU permission transitions.
        std::arch::asm!(
            "xor ecx, ecx",
            "xor edx, edx",
            "wrpkru",
            in("eax") pkru,
            out("ecx") _,
            out("edx") _,
            options(nostack),
        );
    }
    #[cfg(not(all(target_os = "linux", target_arch = "x86_64")))]
    {
        let _ = pkru;
    }
}

/// Reads the current thread's hardware `PKRU` register (`0` on non-PKU hosts).
///
/// # Safety
/// Caller must ensure `is_supported()` is true when interpreting the returned value on x86-64 Linux.
#[doc(hidden)]
#[inline]
pub unsafe fn debug_read_pkru() -> u32 {
    unsafe { read_pkru() }
}

/// Writes the current thread's hardware `PKRU` register (no-op on non-PKU hosts).
///
/// # Safety
/// Caller must restore a valid host `PKRU` before accessing protected mappings.
#[doc(hidden)]
#[inline]
pub unsafe fn debug_write_pkru(pkru: u32) {
    unsafe { write_pkru(pkru) }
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
#[cfg(unix)]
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

struct PkeySlot {
    owned: OwnedPkey,
    in_use: bool,
}

struct MpkPoolInner {
    max_keys: usize,
    /// All kernel protection keys currently owned by this `Engine` (freed on `Engine` drop).
    /// Each slot is leased exclusively to at most one live `Store` (`in_use == true`).
    slots: Vec<PkeySlot>,
    /// Unused slot indices in `slots` immediately available for exclusive assignment.
    free: Vec<u8>,
}

/// Engine-scoped pool of strictly exclusive hardware protection keys (`1..=15`).
pub(crate) struct MpkPool {
    required: bool,
    inner: Mutex<MpkPoolInner>,
}

impl MpkPool {
    /// Allocates an initial kernel protection key to verify availability and creates the pool.
    ///
    /// When `required == true` (`Enabled::Yes`), exhausting all available keys fails closed on
    /// `Store` creation. When `required == false` (`Enabled::Auto`), exhaustion falls back cleanly
    /// to unprotected pkey `0` (`Ok(None)`) without ever aliasing another `Store`'s private key.
    pub(crate) fn new(max_keys: usize, required: bool) -> Result<Arc<Self>> {
        if !is_supported() {
            return Err(Error::msg(
                "memory protection keys (MPK) are unsupported on this host",
            ));
        }
        let max_keys = max_keys.clamp(1, MAX_HARDWARE_PKEYS);
        let first = alloc_kernel_pkey().ok_or_else(|| {
            Error::msg("memory protection keys (MPK) exhausted: SYS_pkey_alloc failed")
        })?;
        ANY_MPK_POOL_CREATED.store(true, Ordering::Release);
        Ok(Arc::new(Self {
            required,
            inner: Mutex::new(MpkPoolInner {
                max_keys,
                slots: vec![PkeySlot {
                    owned: first,
                    in_use: false,
                }],
                free: vec![0], // index 0 in `slots`
            }),
        }))
    }

    /// Leases a strictly exclusive protection key for one `Store`, lazily allocating up to
    /// `max_keys` kernel keys. Never aliases another active `Store`'s protection key:
    /// - Under `Enabled::Yes` (`required == true`), returns `Err` when keys are exhausted.
    /// - Under `Enabled::Auto` (`required == false`), returns `Ok(None)` (pkey `0`) cleanly.
    pub(crate) fn try_lease(self: &Arc<Self>) -> Result<Option<MpkLease>> {
        let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(slot_idx) = inner.free.pop() {
            let slot = &mut inner.slots[slot_idx as usize];
            debug_assert!(!slot.in_use);
            slot.in_use = true;
            let pkey = slot.owned.0;
            return Ok(Some(MpkLease {
                pool: Arc::clone(self),
                pkey,
                slot_idx,
            }));
        }
        if inner.slots.len() < inner.max_keys
            && let Some(owned) = alloc_kernel_pkey()
        {
            let pkey = owned.0;
            let slot_idx = inner.slots.len() as u8;
            inner.slots.push(PkeySlot {
                owned,
                in_use: true,
            });
            return Ok(Some(MpkLease {
                pool: Arc::clone(self),
                pkey,
                slot_idx,
            }));
        }
        if self.required {
            Err(Error::msg(
                "memory protection keys (MPK) exhausted: no exclusive protection key available for Store",
            ))
        } else {
            Ok(None)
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

/// Exclusive per-`Store` lease of a hardware protection key (`1..=15`).
///
/// Must be declared AFTER `StoreInner::memories` so all linear memory mappings are reset to pkey
/// `0` or unmapped before this lease returns its exclusive key slot to [`MpkPool`].
pub(crate) struct MpkLease {
    pool: Arc<MpkPool>,
    pkey: u8,
    slot_idx: u8,
}

impl MpkLease {
    #[inline]
    pub(crate) fn pkey(&self) -> u8 {
        self.pkey
    }
}

impl Drop for MpkLease {
    fn drop(&mut self) {
        let mut inner = self.pool.inner.lock().unwrap_or_else(|e| e.into_inner());
        let slot = &mut inner.slots[self.slot_idx as usize];
        debug_assert!(slot.in_use);
        slot.in_use = false;
        inner.free.push(self.slot_idx);
    }
}

#[inline(always)]
fn current_host_pkru() -> u32 {
    if let Some(ctrl_ptr) = crate::fiber::current_fiber_control() {
        return unsafe { (*ctrl_ptr).host_pkru };
    }
    ACTIVE_HOST_PKRU.with(Cell::get).unwrap_or(0)
}

/// RAII guard restricting `PKRU` to `allowed_pkey` (plus pkey `0`) for the duration of a guest
/// Wasm call, and restoring the current polling/calling thread's saved host `PKRU` on normal
/// return OR `siglongjmp` unwind.
pub(crate) struct PkeyGuestGuard {
    saved_pkru: u32,
    prev_tls_host_pkru: Option<u32>,
    on_fiber: bool,
    active: bool,
}

impl PkeyGuestGuard {
    #[inline(always)]
    pub(crate) fn enter(pkey: Option<u8>) -> Self {
        let Some(k) = pkey else {
            return Self {
                saved_pkru: 0,
                prev_tls_host_pkru: None,
                on_fiber: false,
                active: false,
            };
        };
        let on_fiber = crate::fiber::current_fiber_control().is_some();
        let saved_pkru = unsafe { read_pkru() };
        // On a managed guest fiber, `FiberControl::host_pkru` is saved/restored per poll/drop on
        // the host thread so we must not leak a fiber's saved mask into OS-thread TLS across
        // suspension points.
        let prev_tls_host_pkru = if on_fiber {
            None
        } else {
            ACTIVE_HOST_PKRU.with(|slot| slot.replace(Some(saved_pkru)))
        };
        unsafe { write_pkru(guest_pkru_for_pkey(k)) };
        Self {
            saved_pkru,
            prev_tls_host_pkru,
            on_fiber,
            active: true,
        }
    }

    #[inline(always)]
    fn restore_target(&self) -> u32 {
        if let Some(ctrl_ptr) = crate::fiber::current_fiber_control() {
            unsafe { (*ctrl_ptr).host_pkru }
        } else {
            self.saved_pkru
        }
    }

    /// Immediately restores the saved host `PKRU` (used right after `sigsetjmp` trap unwind, since
    /// the Linux signal handler runs with default restrictive `PKRU` and `siglongjmp` does not
    /// restore it).
    #[inline(always)]
    pub(crate) fn restore_now(&self) {
        if self.active {
            unsafe { write_pkru(self.restore_target()) };
        }
    }
}

impl Drop for PkeyGuestGuard {
    #[inline(always)]
    fn drop(&mut self) {
        if self.active {
            unsafe { write_pkru(self.restore_target()) };
            if !self.on_fiber {
                ACTIVE_HOST_PKRU.with(|slot| slot.set(self.prev_tls_host_pkru));
            }
        }
    }
}

/// RAII guard temporarily restoring the current host thread's saved `PKRU` while executing a Rust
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
        unsafe { write_pkru(current_host_pkru()) };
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
        let pool = MpkPool::new(4, true).expect("MpkPool::new");
        let l1 = pool.try_lease().unwrap().unwrap();
        let l2 = pool.try_lease().unwrap().unwrap();
        let l3 = pool.try_lease().unwrap().unwrap();
        let k1 = l1.pkey();
        let k2 = l2.pkey();
        let k3 = l3.pkey();
        assert_ne!(k1, k2);
        assert_ne!(k1, k3);
        assert_ne!(k2, k3);

        let orig = unsafe { read_pkru() };
        // Install a distinctive non-zero host PKRU disabling `k3` to prove both
        // `PkeyHostEscapeGuard` and `PkeyGuestGuard` preserve host PKRU without zeroing it.
        let custom_host =
            (orig & !(0b11u32 << (u32::from(k2) * 2))) | (0b11u32 << (u32::from(k3) * 2));
        unsafe { write_pkru(custom_host) };
        {
            let _guest = PkeyGuestGuard::enter(Some(k1));
            let in_guest = unsafe { read_pkru() };
            // Pkey 0 and k1 are RW (0b00); k2 and k3 are Access+Write Disabled (0b11).
            assert_eq!(in_guest & 0b11, 0);
            assert_eq!((in_guest >> (u32::from(k1) * 2)) & 0b11, 0);
            assert_eq!((in_guest >> (u32::from(k2) * 2)) & 0b11, 0b11);
            assert_eq!((in_guest >> (u32::from(k3) * 2)) & 0b11, 0b11);
            {
                let _escape = PkeyHostEscapeGuard::enter(Some(k1));
                let in_host = unsafe { read_pkru() };
                assert_eq!(in_host, custom_host);
            }
            let back_in_guest = unsafe { read_pkru() };
            assert_eq!((back_in_guest >> (u32::from(k2) * 2)) & 0b11, 0b11);
        }
        let after = unsafe { read_pkru() };
        unsafe { write_pkru(orig) };
        assert_eq!(after, custom_host);
    }

    #[test]
    fn mpk_pool_enforces_strict_exclusive_leases_and_fails_closed_when_required() {
        if !is_supported() {
            return;
        }
        let req = MpkPool::new(2, true).expect("required MpkPool::new(2)");
        let a = req.try_lease().unwrap().expect("lease 1");
        let b = req.try_lease().unwrap().expect("lease 2");
        let ka = a.pkey();
        let kb = b.pkey();
        assert_ne!(ka, kb);
        assert!(
            req.try_lease().is_err(),
            "Enabled::Yes must fail closed on exhaustion"
        );
        drop(a);
        let c = req.try_lease().unwrap().expect("lease after drop");
        assert_eq!(c.pkey(), ka);
        drop(b);
        drop(c);

        let auto = MpkPool::new(2, false).expect("auto MpkPool::new(2)");
        let a = auto.try_lease().unwrap().expect("auto lease 1");
        let b = auto.try_lease().unwrap().expect("auto lease 2");
        let ka = a.pkey();
        assert_ne!(ka, b.pkey());
        assert!(
            auto.try_lease().unwrap().is_none(),
            "Enabled::Auto must fall back to pkey 0 (None) without aliasing another Store's key"
        );
        drop(a);
        let c = auto.try_lease().unwrap().expect("auto lease after drop");
        assert_eq!(c.pkey(), ka);
    }
}
