//! Cross-platform, async-signal-safe graceful shutdown signal handling (`SIGINT`/`SIGTERM` on
//! Unix, Console Ctrl events on Windows) with zero external dependencies beyond `libc` on Unix.
//!
//! # Architecture
//!
//! - **Unix (`#[cfg(unix)]`)**: installs `SIGINT` and `SIGTERM` handlers via `sigaction(2)` using
//!   strictly async-signal-safe operations inside the handler (preserving `errno`, setting an
//!   atomic flag, and writing 1 byte to a process-lifetime non-blocking `O_CLOEXEC` self-pipe).
//!   A single lightweight background watcher thread blocks in `poll(2)` on the pipe's read end,
//!   flips registered [`AtomicBool`] flags, and invokes user wake callbacks outside signal context
//!   with panic containment. Multiple [`ShutdownSignal`] guards share one reference-counted signal
//!   installation; dropping the last guard restores the previous `sigaction` dispositions when
//!   still owned while keeping the self-pipe open so an in-flight signal handler can never write
//!   to a recycled descriptor.
//! - **Windows (`#[cfg(windows)]`)**: installs a process handler via `SetConsoleCtrlHandler`
//!   catching `CTRL_C_EVENT`, `CTRL_BREAK_EVENT`, `CTRL_CLOSE_EVENT`, and `CTRL_SHUTDOWN_EVENT`,
//!   dispatching callbacks on a Rust-owned worker thread with panic containment, waiting for
//!   active guards to drain within the OS grace window on close/shutdown events, and uninstalling
//!   cleanly when the last guard drops.

use std::io;
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock};

type WakeCallback = Arc<dyn Fn() + Send + Sync>;

struct SignalListener {
    id: u64,
    flag: Arc<AtomicBool>,
    callback: Option<WakeCallback>,
    fired: bool,
}

static NEXT_LISTENER_ID: AtomicU64 = AtomicU64::new(1);

fn listeners() -> &'static Mutex<Vec<SignalListener>> {
    static LISTENERS: OnceLock<Mutex<Vec<SignalListener>>> = OnceLock::new();
    LISTENERS.get_or_init(|| Mutex::new(Vec::new()))
}

fn lifecycle_lock() -> &'static Mutex<()> {
    static LOCK: OnceLock<Mutex<()>> = OnceLock::new();
    LOCK.get_or_init(|| Mutex::new(()))
}

fn invoke_callback_safely(cb: &WakeCallback) {
    let _ = catch_unwind(AssertUnwindSafe(|| cb()));
}

fn dispatch_all_listeners() {
    let callbacks: Vec<WakeCallback> = {
        let mut guard = listeners().lock().unwrap_or_else(|e| e.into_inner());
        let mut cbs = Vec::new();
        for listener in guard.iter_mut() {
            listener.flag.store(true, Ordering::Release);
            if !listener.fired {
                listener.fired = true;
                if let Some(cb) = &listener.callback {
                    cbs.push(Arc::clone(cb));
                }
            }
        }
        cbs
    };
    for cb in callbacks {
        invoke_callback_safely(&cb);
    }
}

fn dispatch_single_listener(id: u64) {
    let cb: Option<WakeCallback> = {
        let mut guard = listeners().lock().unwrap_or_else(|e| e.into_inner());
        let mut found = None;
        for listener in guard.iter_mut() {
            if listener.id == id {
                listener.flag.store(true, Ordering::Release);
                if !listener.fired {
                    listener.fired = true;
                    found = listener.callback.clone();
                }
                break;
            }
        }
        found
    };
    if let Some(cb) = cb {
        invoke_callback_safely(&cb);
    }
}

fn detach_listener(id: u64) -> Option<SignalListener> {
    let mut guard = listeners().lock().unwrap_or_else(|e| e.into_inner());
    guard
        .iter()
        .position(|l| l.id == id)
        .map(|pos| guard.swap_remove(pos))
}

/// RAII process shutdown signal guard.
///
/// While alive, OS termination signals (`SIGINT` and `SIGTERM` on Unix; `CTRL_C_EVENT`,
/// `CTRL_BREAK_EVENT`, `CTRL_CLOSE_EVENT`, and `CTRL_SHUTDOWN_EVENT` on Windows) flip the shared
/// [`AtomicBool`] flag returned by [`Self::flag`] to `true` and invoke any registered wake
/// callback instead of terminating the process abruptly.
///
/// Dropping the last active [`ShutdownSignal`] restores the previous OS signal/control handlers
/// and cleanly releases all internal watcher threads and file descriptors.
pub struct ShutdownSignal {
    id: u64,
    flag: Arc<AtomicBool>,
}

impl std::fmt::Debug for ShutdownSignal {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ShutdownSignal")
            .field("id", &self.id)
            .field("triggered", &self.is_triggered())
            .finish()
    }
}

impl ShutdownSignal {
    /// Installs process shutdown signal handling backed by a fresh `Arc<AtomicBool>` initially set
    /// to `false`.
    pub fn install() -> io::Result<Self> {
        Self::install_with_flag(Arc::new(AtomicBool::new(false)))
    }

    /// Installs process shutdown signal handling that sets `flag` to `true` when a termination
    /// signal is received.
    pub fn install_with_flag(flag: Arc<AtomicBool>) -> io::Result<Self> {
        Self::install_inner(flag, None)
    }

    /// Installs process shutdown signal handling that sets `flag` to `true` and invokes
    /// `on_signal` (at most once, outside OS signal handler context) when a termination signal is
    /// received.
    pub fn install_with_callback(
        flag: Arc<AtomicBool>,
        on_signal: impl Fn() + Send + Sync + 'static,
    ) -> io::Result<Self> {
        Self::install_inner(flag, Some(Arc::new(on_signal)))
    }

    fn install_inner(flag: Arc<AtomicBool>, callback: Option<WakeCallback>) -> io::Result<Self> {
        let id = NEXT_LISTENER_ID.fetch_add(1, Ordering::Relaxed);
        let rollback_listener = {
            let _lifecycle = lifecycle_lock().lock().unwrap_or_else(|e| e.into_inner());
            {
                let mut guard = listeners().lock().unwrap_or_else(|e| e.into_inner());
                guard.push(SignalListener {
                    id,
                    flag: Arc::clone(&flag),
                    callback,
                    fired: false,
                });
            }
            match platform::acquire() {
                Ok(()) => None,
                Err(err) => {
                    let removed = detach_listener(id);
                    Some((err, removed))
                }
            }
        };
        if let Some((err, removed)) = rollback_listener {
            // Drop any captured callback state strictly outside `lifecycle_lock` and `listeners`.
            drop(removed);
            return Err(err);
        }
        Ok(Self { id, flag })
    }

    /// Returns a clone of the shared shutdown [`AtomicBool`] flag.
    pub fn flag(&self) -> Arc<AtomicBool> {
        Arc::clone(&self.flag)
    }

    /// Returns `true` if shutdown has been triggered either by an OS signal or by
    /// [`Self::trigger`].
    pub fn is_triggered(&self) -> bool {
        self.flag.load(Ordering::Acquire)
    }

    /// Programmatically triggers this shutdown signal, setting [`Self::flag`] to `true` and
    /// invoking its registered callback (if not already fired).
    pub fn trigger(&self) {
        self.flag.store(true, Ordering::Release);
        dispatch_single_listener(self.id);
    }
}

impl Drop for ShutdownSignal {
    fn drop(&mut self) {
        // Detach the listener and release platform state under `lifecycle_lock`, then drop any
        // captured callback state strictly AFTER releasing both locks so re-entrant callbacks
        // capturing a `ShutdownSignal` cannot deadlock during destruction.
        let removed = {
            let _lifecycle = lifecycle_lock().lock().unwrap_or_else(|e| e.into_inner());
            let removed = detach_listener(self.id);
            platform::release();
            removed
        };
        drop(removed);
    }
}

#[cfg(unix)]
mod platform {
    use std::io;
    use std::mem::MaybeUninit;
    use std::os::fd::RawFd;
    use std::sync::atomic::{AtomicBool, AtomicI32, Ordering};
    use std::sync::{Mutex, OnceLock};
    use std::thread;

    use super::dispatch_all_listeners;

    static SIGNAL_RECEIVED: AtomicBool = AtomicBool::new(false);
    static PIPE_WRITE_FD: AtomicI32 = AtomicI32::new(-1);

    /// Process-lifetime self-pipe `(read_fd, write_fd)` and its single persistent watcher thread.
    ///
    /// Keeping the pipe descriptors open for the process lifetime guarantees that an in-flight
    /// `unix_signal_handler` which loaded `PIPE_WRITE_FD` right before the last guard dropped can
    /// NEVER write to a closed/recycled file descriptor or raise `SIGPIPE`, and avoids joining
    /// a watcher thread under `lifecycle_lock` or from inside a callback on the watcher thread.
    struct PersistentPipe {
        write_fd: RawFd,
    }

    struct UnixPlatformState {
        active_count: usize,
        prev_sigint: Option<libc::sigaction>,
        prev_sigterm: Option<libc::sigaction>,
        pipe: Option<PersistentPipe>,
    }

    fn state() -> &'static Mutex<UnixPlatformState> {
        static STATE: OnceLock<Mutex<UnixPlatformState>> = OnceLock::new();
        STATE.get_or_init(|| {
            Mutex::new(UnixPlatformState {
                active_count: 0,
                prev_sigint: None,
                prev_sigterm: None,
                pipe: None,
            })
        })
    }

    #[cfg(any(target_os = "linux", target_os = "hurd"))]
    #[inline]
    unsafe fn errno_ptr() -> *mut libc::c_int {
        unsafe { libc::__errno_location() }
    }

    #[cfg(any(
        target_os = "macos",
        target_os = "ios",
        target_os = "tvos",
        target_os = "watchos",
        target_os = "freebsd",
        target_os = "dragonfly"
    ))]
    #[inline]
    unsafe fn errno_ptr() -> *mut libc::c_int {
        unsafe { libc::__error() }
    }

    #[cfg(any(
        target_os = "android",
        target_os = "netbsd",
        target_os = "openbsd",
        target_os = "cygwin"
    ))]
    #[inline]
    unsafe fn errno_ptr() -> *mut libc::c_int {
        unsafe { libc::__errno() }
    }

    #[cfg(any(target_os = "illumos", target_os = "solaris"))]
    #[inline]
    unsafe fn errno_ptr() -> *mut libc::c_int {
        unsafe { libc::___errno() }
    }

    #[cfg(not(any(
        target_os = "linux",
        target_os = "hurd",
        target_os = "macos",
        target_os = "ios",
        target_os = "tvos",
        target_os = "watchos",
        target_os = "freebsd",
        target_os = "dragonfly",
        target_os = "android",
        target_os = "netbsd",
        target_os = "openbsd",
        target_os = "cygwin",
        target_os = "illumos",
        target_os = "solaris"
    )))]
    #[inline]
    unsafe fn errno_ptr() -> *mut libc::c_int {
        std::ptr::null_mut()
    }

    /// Strictly async-signal-safe `SIGINT`/`SIGTERM` handler: preserves `errno`, records the
    /// atomic signal flag, and writes a single wake byte to the process-lifetime self-pipe.
    extern "C" fn unix_signal_handler(_sig: libc::c_int) {
        // SAFETY: `errno_ptr()` returns the thread-local errno pointer (or null on exotic
        // Unixes); reading and restoring it around `write(2)` is async-signal-safe.
        let saved_errno = unsafe {
            let ptr = errno_ptr();
            if ptr.is_null() { None } else { Some(*ptr) }
        };

        SIGNAL_RECEIVED.store(true, Ordering::Release);
        let fd = PIPE_WRITE_FD.load(Ordering::Acquire);
        if fd >= 0 {
            let byte: u8 = 1;
            // SAFETY: `write(2)` is POSIX async-signal-safe. Both ends of the self-pipe stay open
            // for the entire process lifetime, so `fd` can never be closed or reused by another
            // subsystem and can never trigger `SIGPIPE`.
            let _ = unsafe { libc::write(fd, (&byte as *const u8).cast::<libc::c_void>(), 1) };
        }

        if let Some(prev) = saved_errno {
            // SAFETY: Restoring saved thread-local `errno` before returning from the signal frame.
            unsafe {
                let ptr = errno_ptr();
                if !ptr.is_null() {
                    *ptr = prev;
                }
            }
        }
    }

    #[cfg(not(any(
        target_os = "linux",
        target_os = "android",
        target_os = "freebsd",
        target_os = "netbsd",
        target_os = "openbsd",
        target_os = "dragonfly",
        target_os = "illumos",
        target_os = "solaris"
    )))]
    fn set_cloexec_nonblock(fd: RawFd) -> io::Result<()> {
        // SAFETY: `fcntl` on a newly created pipe descriptor with `F_GETFD`/`F_SETFD`.
        let fd_flags = unsafe { libc::fcntl(fd, libc::F_GETFD) };
        if fd_flags < 0 {
            return Err(io::Error::last_os_error());
        }
        if unsafe { libc::fcntl(fd, libc::F_SETFD, fd_flags | libc::FD_CLOEXEC) } < 0 {
            return Err(io::Error::last_os_error());
        }
        // SAFETY: `fcntl` on a newly created pipe descriptor with `F_GETFL`/`F_SETFL`.
        let status_flags = unsafe { libc::fcntl(fd, libc::F_GETFL) };
        if status_flags < 0 {
            return Err(io::Error::last_os_error());
        }
        if unsafe { libc::fcntl(fd, libc::F_SETFL, status_flags | libc::O_NONBLOCK) } < 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(())
    }

    fn create_self_pipe_raw() -> io::Result<(RawFd, RawFd)> {
        let mut fds = [-1 as libc::c_int; 2];
        #[cfg(any(
            target_os = "linux",
            target_os = "android",
            target_os = "freebsd",
            target_os = "netbsd",
            target_os = "openbsd",
            target_os = "dragonfly",
            target_os = "illumos",
            target_os = "solaris"
        ))]
        {
            // SAFETY: `pipe2(2)` atomically creates `O_CLOEXEC | O_NONBLOCK` descriptors, avoiding
            // any concurrent fork/exec inheritance race.
            if unsafe { libc::pipe2(fds.as_mut_ptr(), libc::O_CLOEXEC | libc::O_NONBLOCK) } != 0 {
                return Err(io::Error::last_os_error());
            }
            Ok((fds[0], fds[1]))
        }
        #[cfg(not(any(
            target_os = "linux",
            target_os = "android",
            target_os = "freebsd",
            target_os = "netbsd",
            target_os = "openbsd",
            target_os = "dragonfly",
            target_os = "illumos",
            target_os = "solaris"
        )))]
        {
            // SAFETY: `pipe(2)` initializes `fds[0]` and `fds[1]` on success.
            if unsafe { libc::pipe(fds.as_mut_ptr()) } != 0 {
                return Err(io::Error::last_os_error());
            }
            if let Err(err) =
                set_cloexec_nonblock(fds[0]).and_then(|()| set_cloexec_nonblock(fds[1]))
            {
                let _ = unsafe { libc::close(fds[0]) };
                let _ = unsafe { libc::close(fds[1]) };
                return Err(err);
            }
            Ok((fds[0], fds[1]))
        }
    }

    fn ensure_persistent_pipe(st: &mut UnixPlatformState) -> io::Result<RawFd> {
        if let Some(ref p) = st.pipe {
            return Ok(p.write_fd);
        }
        let (read_fd, write_fd) = create_self_pipe_raw()?;
        let spawn_res = thread::Builder::new()
            .name("wtime-shutdown-signal".to_owned())
            .spawn(move || {
                loop {
                    let mut pfd = libc::pollfd {
                        fd: read_fd,
                        events: libc::POLLIN,
                        revents: 0,
                    };
                    // SAFETY: `pfd` points to 1 valid `pollfd` referencing our process-lifetime
                    // `read_fd`.
                    let rc = unsafe { libc::poll(&mut pfd, 1, -1) };
                    if rc > 0 {
                        drain_pipe(read_fd);
                    }
                    if SIGNAL_RECEIVED.swap(false, Ordering::AcqRel) {
                        dispatch_all_listeners();
                    }
                }
            });
        if let Err(err) = spawn_res {
            // Watcher never started and `PIPE_WRITE_FD` was never published, so closing both raw
            // descriptors here is completely safe.
            let _ = unsafe { libc::close(read_fd) };
            let _ = unsafe { libc::close(write_fd) };
            return Err(err);
        }
        st.pipe = Some(PersistentPipe { write_fd });
        Ok(write_fd)
    }

    fn install_sigaction(signum: libc::c_int) -> io::Result<libc::sigaction> {
        let mut new_action: libc::sigaction = unsafe { std::mem::zeroed() };
        new_action.sa_sigaction = unix_signal_handler as *const () as usize;
        new_action.sa_flags = libc::SA_RESTART;
        // SAFETY: `sigemptyset` initializes `sa_mask` properly.
        if unsafe { libc::sigemptyset(&mut new_action.sa_mask) } != 0 {
            return Err(io::Error::last_os_error());
        }
        let mut old_action = MaybeUninit::<libc::sigaction>::uninit();
        // SAFETY: `new_action` is fully initialized with a valid async-signal-safe handler and
        // `old_action` is writable storage for the previous disposition.
        if unsafe { libc::sigaction(signum, &new_action, old_action.as_mut_ptr()) } != 0 {
            return Err(io::Error::last_os_error());
        }
        // SAFETY: `sigaction` returned 0, so `old_action` was initialized by the kernel.
        Ok(unsafe { old_action.assume_init() })
    }

    /// Restores `prev` for `signum` ONLY if `unix_signal_handler` is still the active disposition,
    /// avoiding clobbering handlers installed later by another subsystem.
    fn restore_sigaction_if_owned(signum: libc::c_int, prev: &libc::sigaction) {
        let mut current = MaybeUninit::<libc::sigaction>::uninit();
        // SAFETY: Querying current signal disposition without modifying it.
        if unsafe { libc::sigaction(signum, std::ptr::null(), current.as_mut_ptr()) } == 0 {
            // SAFETY: `sigaction` returned 0 so `current` is initialized.
            let cur = unsafe { current.assume_init() };
            let ours = unix_signal_handler as *const () as usize;
            if cur.sa_sigaction != ours {
                return;
            }
        }
        // SAFETY: Restoring a previously captured `libc::sigaction` struct while we own `signum`.
        let _ = unsafe { libc::sigaction(signum, prev, std::ptr::null_mut()) };
    }

    fn drain_pipe(fd: RawFd) {
        let mut buf = [0u8; 64];
        loop {
            // SAFETY: `fd` is a valid non-blocking pipe read end and `buf` is valid stack storage.
            let n = unsafe { libc::read(fd, buf.as_mut_ptr().cast::<libc::c_void>(), buf.len()) };
            if n <= 0 {
                break;
            }
        }
    }

    pub(super) fn acquire() -> io::Result<()> {
        let mut st = state().lock().unwrap_or_else(|e| e.into_inner());
        if st.active_count > 0 {
            st.active_count += 1;
            return Ok(());
        }

        let write_fd = ensure_persistent_pipe(&mut st)?;
        SIGNAL_RECEIVED.store(false, Ordering::Release);
        PIPE_WRITE_FD.store(write_fd, Ordering::Release);

        let prev_sigint = match install_sigaction(libc::SIGINT) {
            Ok(prev) => prev,
            Err(err) => {
                PIPE_WRITE_FD.store(-1, Ordering::Release);
                return Err(err);
            }
        };
        let prev_sigterm = match install_sigaction(libc::SIGTERM) {
            Ok(prev) => prev,
            Err(err) => {
                restore_sigaction_if_owned(libc::SIGINT, &prev_sigint);
                PIPE_WRITE_FD.store(-1, Ordering::Release);
                return Err(err);
            }
        };

        st.active_count = 1;
        st.prev_sigint = Some(prev_sigint);
        st.prev_sigterm = Some(prev_sigterm);
        Ok(())
    }

    pub(super) fn release() {
        let mut st = state().lock().unwrap_or_else(|e| e.into_inner());
        if st.active_count == 0 {
            return;
        }
        st.active_count -= 1;
        if st.active_count > 0 {
            return;
        }
        if let Some(prev) = st.prev_sigterm.take() {
            restore_sigaction_if_owned(libc::SIGTERM, &prev);
        }
        if let Some(prev) = st.prev_sigint.take() {
            restore_sigaction_if_owned(libc::SIGINT, &prev);
        }
        PIPE_WRITE_FD.store(-1, Ordering::Release);
        SIGNAL_RECEIVED.store(false, Ordering::Release);
    }
}

#[cfg(windows)]
mod platform {
    use std::io;
    use std::sync::{Condvar, Mutex, OnceLock};
    use std::thread;
    use std::time::{Duration, Instant};

    use super::dispatch_all_listeners;

    type HandlerRoutine = unsafe extern "system" fn(ctrl_type: u32) -> i32;

    const CTRL_C_EVENT: u32 = 0;
    const CTRL_BREAK_EVENT: u32 = 1;
    const CTRL_CLOSE_EVENT: u32 = 2;
    const CTRL_SHUTDOWN_EVENT: u32 = 6;

    /// Maximum time `windows_ctrl_handler` waits for active `ShutdownSignal` guards to drop after
    /// `CTRL_CLOSE_EVENT` or `CTRL_SHUTDOWN_EVENT` before returning control to Windows.
    const WINDOWS_CLOSE_DRAIN_WAIT: Duration = Duration::from_secs(4);

    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn SetConsoleCtrlHandler(handler_routine: Option<HandlerRoutine>, add: i32) -> i32;
    }

    struct WinDispatchState {
        pending_dispatch: bool,
        worker_started: bool,
        active_count: usize,
    }

    struct WinSignalHub {
        mu: Mutex<WinDispatchState>,
        dispatch_cv: Condvar,
        drain_cv: Condvar,
    }

    fn hub() -> &'static WinSignalHub {
        static HUB: OnceLock<WinSignalHub> = OnceLock::new();
        HUB.get_or_init(|| WinSignalHub {
            mu: Mutex::new(WinDispatchState {
                pending_dispatch: false,
                worker_started: false,
                active_count: 0,
            }),
            dispatch_cv: Condvar::new(),
            drain_cv: Condvar::new(),
        })
    }

    fn ensure_dispatcher_worker(st: &mut WinDispatchState) -> io::Result<()> {
        if st.worker_started {
            return Ok(());
        }
        thread::Builder::new()
            .name("wtime-shutdown-signal".to_owned())
            .spawn(|| {
                let h = hub();
                loop {
                    {
                        let mut guard = h.mu.lock().unwrap_or_else(|e| e.into_inner());
                        while !guard.pending_dispatch {
                            guard = h.dispatch_cv.wait(guard).unwrap_or_else(|e| e.into_inner());
                        }
                        guard.pending_dispatch = false;
                    }
                    dispatch_all_listeners();
                }
            })?;
        st.worker_started = true;
        Ok(())
    }

    unsafe extern "system" fn windows_ctrl_handler(ctrl_type: u32) -> i32 {
        match ctrl_type {
            CTRL_C_EVENT | CTRL_BREAK_EVENT | CTRL_CLOSE_EVENT | CTRL_SHUTDOWN_EVENT => {
                let h = hub();
                let mut guard = h.mu.lock().unwrap_or_else(|e| e.into_inner());
                guard.pending_dispatch = true;
                h.dispatch_cv.notify_one();

                // For `CTRL_CLOSE_EVENT` and `CTRL_SHUTDOWN_EVENT`, Windows can terminate the
                // process immediately once this handler returns. Hold the handler until all active
                // `ShutdownSignal` guards drop (graceful drain completed) or the grace window ends.
                if matches!(ctrl_type, CTRL_CLOSE_EVENT | CTRL_SHUTDOWN_EVENT) {
                    let deadline = Instant::now() + WINDOWS_CLOSE_DRAIN_WAIT;
                    while guard.active_count > 0 {
                        let Some(rem) = deadline.checked_duration_since(Instant::now()) else {
                            break;
                        };
                        if rem.is_zero() {
                            break;
                        }
                        let (next, _) = h
                            .drain_cv
                            .wait_timeout(guard, rem)
                            .unwrap_or_else(|e| e.into_inner());
                        guard = next;
                    }
                }
                1
            }
            _ => 0,
        }
    }

    pub(super) fn acquire() -> io::Result<()> {
        let h = hub();
        let mut st = h.mu.lock().unwrap_or_else(|e| e.into_inner());
        if st.active_count > 0 {
            st.active_count += 1;
            return Ok(());
        }
        ensure_dispatcher_worker(&mut st)?;
        // SAFETY: `windows_ctrl_handler` matches the Win32 `PHANDLER_ROUTINE` ABI.
        let ok = unsafe { SetConsoleCtrlHandler(Some(windows_ctrl_handler), 1) };
        if ok == 0 {
            return Err(io::Error::last_os_error());
        }
        st.active_count = 1;
        Ok(())
    }

    pub(super) fn release() {
        let h = hub();
        let mut st = h.mu.lock().unwrap_or_else(|e| e.into_inner());
        if st.active_count == 0 {
            return;
        }
        st.active_count -= 1;
        if st.active_count == 0 {
            // SAFETY: Removing the exact handler previously added with `add = 1`.
            let _ = unsafe { SetConsoleCtrlHandler(Some(windows_ctrl_handler), 0) };
            h.drain_cv.notify_all();
        }
    }
}

#[cfg(not(any(unix, windows)))]
mod platform {
    use std::io;

    pub(super) fn acquire() -> io::Result<()> {
        Ok(())
    }

    pub(super) fn release() {}
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicUsize, Ordering};
    #[cfg(unix)]
    use std::time::{Duration, Instant};

    use super::*;

    fn test_lock() -> &'static Mutex<()> {
        static LOCK: OnceLock<Mutex<()>> = OnceLock::new();
        LOCK.get_or_init(|| Mutex::new(()))
    }

    #[test]
    fn programmatic_trigger_sets_flag_and_fires_callback_once() {
        let _guard = test_lock().lock().unwrap_or_else(|e| e.into_inner());
        let flag = Arc::new(AtomicBool::new(false));
        let calls = Arc::new(AtomicUsize::new(0));
        let calls_cb = Arc::clone(&calls);
        let sig = ShutdownSignal::install_with_callback(Arc::clone(&flag), move || {
            calls_cb.fetch_add(1, Ordering::AcqRel);
        })
        .expect("install shutdown signal");

        assert!(!sig.is_triggered());
        assert!(!flag.load(Ordering::Acquire));

        sig.trigger();
        assert!(sig.is_triggered());
        assert!(flag.load(Ordering::Acquire));
        assert_eq!(calls.load(Ordering::Acquire), 1);

        // Subsequent triggers are idempotent and do not re-fire the callback.
        sig.trigger();
        assert_eq!(calls.load(Ordering::Acquire), 1);
        drop(sig);
    }

    #[cfg(unix)]
    #[test]
    fn unix_sigterm_sets_flag_invokes_callback_and_restores_cleanly() {
        let _guard = test_lock().lock().unwrap_or_else(|e| e.into_inner());
        let flag = Arc::new(AtomicBool::new(false));
        let calls = Arc::new(AtomicUsize::new(0));
        let calls_cb = Arc::clone(&calls);

        {
            let sig = ShutdownSignal::install_with_callback(Arc::clone(&flag), move || {
                calls_cb.fetch_add(1, Ordering::AcqRel);
            })
            .expect("install unix shutdown signal");

            // SAFETY: Raising SIGTERM to our own process while `ShutdownSignal` owns the handler.
            let rc = unsafe { libc::raise(libc::SIGTERM) };
            assert_eq!(rc, 0, "raise(SIGTERM) failed");

            let deadline = Instant::now() + Duration::from_secs(2);
            while (!sig.is_triggered() || calls.load(Ordering::Acquire) == 0)
                && Instant::now() < deadline
            {
                std::thread::sleep(Duration::from_millis(5));
            }
            assert!(sig.is_triggered(), "SIGTERM must flip ShutdownSignal flag");
            assert!(flag.load(Ordering::Acquire));
            assert_eq!(calls.load(Ordering::Acquire), 1);
        }

        // Re-installing after Drop verifies clean handler restoration and watcher reuse.
        let sig2 = ShutdownSignal::install().expect("reinstall shutdown signal after drop");
        assert!(!sig2.is_triggered());
        drop(sig2);
    }

    #[cfg(unix)]
    #[test]
    fn unix_panicking_and_reentrant_callbacks_do_not_deadlock_or_disable_delivery() {
        let _guard = test_lock().lock().unwrap_or_else(|e| e.into_inner());
        let flag1 = Arc::new(AtomicBool::new(false));
        let flag2 = Arc::new(AtomicBool::new(false));
        let reentrant_done = Arc::new(AtomicBool::new(false));
        let reentrant_done_cb = Arc::clone(&reentrant_done);

        // Listener 1 panics inside its callback.
        let sig1 = ShutdownSignal::install_with_callback(Arc::clone(&flag1), || {
            panic!("simulated callback panic");
        })
        .expect("install panicking listener");

        // Listener 2 installs and drops a fresh ShutdownSignal re-entrantly from the watcher thread.
        let sig2 = ShutdownSignal::install_with_callback(Arc::clone(&flag2), move || {
            let nested = ShutdownSignal::install().expect("re-entrant install");
            drop(nested);
            reentrant_done_cb.store(true, Ordering::Release);
        })
        .expect("install re-entrant listener");

        // SAFETY: Raising SIGTERM while our handlers own it.
        assert_eq!(unsafe { libc::raise(libc::SIGTERM) }, 0);

        let deadline = Instant::now() + Duration::from_secs(2);
        while !reentrant_done.load(Ordering::Acquire) && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(5));
        }
        assert!(flag1.load(Ordering::Acquire));
        assert!(flag2.load(Ordering::Acquire));
        assert!(
            reentrant_done.load(Ordering::Acquire),
            "second listener must run even if earlier callback panicked"
        );
        drop(sig1);
        drop(sig2);

        // Verify a subsequent signal still works after the panic!
        let flag3 = Arc::new(AtomicBool::new(false));
        let sig3 = ShutdownSignal::install_with_flag(Arc::clone(&flag3)).expect("reinstall");
        assert_eq!(unsafe { libc::raise(libc::SIGTERM) }, 0);
        let deadline = Instant::now() + Duration::from_secs(2);
        while !flag3.load(Ordering::Acquire) && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(5));
        }
        assert!(flag3.load(Ordering::Acquire));
        drop(sig3);
    }

    #[cfg(unix)]
    #[test]
    fn unix_teardown_does_not_clobber_third_party_handler_installed_later() {
        extern "C" fn third_party_handler(_sig: libc::c_int) {}

        let _guard = test_lock().lock().unwrap_or_else(|e| e.into_inner());
        let sig = ShutdownSignal::install().expect("install shutdown signal");

        // Another subsystem installs its own SIGTERM handler while `sig` is alive.
        let mut custom: libc::sigaction = unsafe { std::mem::zeroed() };
        custom.sa_sigaction = third_party_handler as *const () as usize;
        assert_eq!(unsafe { libc::sigemptyset(&mut custom.sa_mask) }, 0);
        let mut prev = std::mem::MaybeUninit::<libc::sigaction>::uninit();
        assert_eq!(
            unsafe { libc::sigaction(libc::SIGTERM, &custom, prev.as_mut_ptr()) },
            0
        );

        // Dropping `sig` must NOT overwrite `third_party_handler`.
        drop(sig);
        let mut after = std::mem::MaybeUninit::<libc::sigaction>::uninit();
        assert_eq!(
            unsafe { libc::sigaction(libc::SIGTERM, std::ptr::null(), after.as_mut_ptr()) },
            0
        );
        let after = unsafe { after.assume_init() };
        assert_eq!(
            after.sa_sigaction, third_party_handler as *const () as usize,
            "dropping ShutdownSignal must preserve third-party handler installed later"
        );

        // Restore SIG_DFL cleanly for subsequent tests.
        let mut dfl: libc::sigaction = unsafe { std::mem::zeroed() };
        dfl.sa_sigaction = libc::SIG_DFL;
        assert_eq!(unsafe { libc::sigemptyset(&mut dfl.sa_mask) }, 0);
        let _ = unsafe { libc::sigaction(libc::SIGTERM, &dfl, std::ptr::null_mut()) };
    }
}
