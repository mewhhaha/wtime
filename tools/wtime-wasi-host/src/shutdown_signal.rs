//! Cross-platform, async-signal-safe graceful shutdown signal handling (`SIGINT`/`SIGTERM` on
//! Unix, Console Ctrl events on Windows) with zero external dependencies beyond `libc` on Unix.
//!
//! # Architecture
//!
//! - **Unix (`#[cfg(unix)]`)**: installs `SIGINT` and `SIGTERM` handlers via `sigaction(2)` using
//!   strictly async-signal-safe operations inside the handler (an atomic store plus a 1-byte write
//!   to a non-blocking `O_CLOEXEC` self-pipe). A single lightweight background watcher thread blocks
//!   in `poll(2)` on the pipe's read end, flips registered [`AtomicBool`] flags, and invokes any
//!   user wake callbacks outside signal context. Multiple [`ShutdownSignal`] guards share one
//!   reference-counted signal installation; dropping the last guard restores the previous
//!   `sigaction` handlers, joins the watcher thread, and closes both pipe descriptors cleanly.
//! - **Windows (`#[cfg(windows)]`)**: installs a process handler via `SetConsoleCtrlHandler`
//!   catching `CTRL_C_EVENT`, `CTRL_BREAK_EVENT`, `CTRL_CLOSE_EVENT`, and `CTRL_SHUTDOWN_EVENT`,
//!   setting registered [`AtomicBool`] flags and invoking wake callbacks, and uninstalling cleanly
//!   when the last guard drops.

use std::io;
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
        cb();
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
        cb();
    }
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
        if let Err(err) = platform::acquire() {
            let mut guard = listeners().lock().unwrap_or_else(|e| e.into_inner());
            guard.retain(|l| l.id != id);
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
        let _lifecycle = lifecycle_lock().lock().unwrap_or_else(|e| e.into_inner());
        {
            let mut guard = listeners().lock().unwrap_or_else(|e| e.into_inner());
            guard.retain(|l| l.id != self.id);
        }
        platform::release();
    }
}

#[cfg(unix)]
mod platform {
    use std::io;
    use std::mem::MaybeUninit;
    use std::os::fd::{AsRawFd, FromRawFd, OwnedFd, RawFd};
    use std::sync::atomic::{AtomicBool, AtomicI32, Ordering};
    use std::sync::{Arc, Mutex, OnceLock};
    use std::thread::{self, JoinHandle};

    use super::dispatch_all_listeners;

    static SIGNAL_RECEIVED: AtomicBool = AtomicBool::new(false);
    static PIPE_WRITE_FD: AtomicI32 = AtomicI32::new(-1);

    struct UnixPlatformState {
        active_count: usize,
        prev_sigint: Option<libc::sigaction>,
        prev_sigterm: Option<libc::sigaction>,
        pipe_write: Option<OwnedFd>,
        watcher_stop: Option<Arc<AtomicBool>>,
        watcher: Option<JoinHandle<()>>,
    }

    fn state() -> &'static Mutex<UnixPlatformState> {
        static STATE: OnceLock<Mutex<UnixPlatformState>> = OnceLock::new();
        STATE.get_or_init(|| {
            Mutex::new(UnixPlatformState {
                active_count: 0,
                prev_sigint: None,
                prev_sigterm: None,
                pipe_write: None,
                watcher_stop: None,
                watcher: None,
            })
        })
    }

    #[cfg(target_os = "linux")]
    #[inline]
    unsafe fn errno_ptr() -> *mut libc::c_int {
        unsafe { libc::__errno_location() }
    }

    #[cfg(any(target_os = "macos", target_os = "ios", target_os = "freebsd"))]
    #[inline]
    unsafe fn errno_ptr() -> *mut libc::c_int {
        unsafe { libc::__error() }
    }

    #[cfg(not(any(
        target_os = "linux",
        target_os = "macos",
        target_os = "ios",
        target_os = "freebsd"
    )))]
    #[inline]
    unsafe fn errno_ptr() -> *mut libc::c_int {
        std::ptr::null_mut()
    }

    /// Strictly async-signal-safe `SIGINT`/`SIGTERM` handler: preserves `errno`, records the
    /// atomic signal flag, and writes a single wake byte to the non-blocking self-pipe.
    extern "C" fn unix_signal_handler(_sig: libc::c_int) {
        // SAFETY: `errno_ptr()` returns the thread-local errno pointer (or null on unsupported
        // Unixes); reading and restoring it around `write(2)` is async-signal-safe.
        let saved_errno = unsafe {
            let ptr = errno_ptr();
            if ptr.is_null() { None } else { Some(*ptr) }
        };

        SIGNAL_RECEIVED.store(true, Ordering::Release);
        let fd = PIPE_WRITE_FD.load(Ordering::Acquire);
        if fd >= 0 {
            let byte: u8 = 1;
            // SAFETY: `write(2)` is POSIX async-signal-safe. `fd` remains open until after
            // `sigaction` restores previous handlers and `PIPE_WRITE_FD` is cleared to `-1`.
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

    fn create_self_pipe() -> io::Result<(OwnedFd, OwnedFd)> {
        let mut fds = [0 as libc::c_int; 2];
        // SAFETY: `pipe(2)` initializes `fds[0]` (read end) and `fds[1]` (write end) on success.
        if unsafe { libc::pipe(fds.as_mut_ptr()) } != 0 {
            return Err(io::Error::last_os_error());
        }
        // SAFETY: Both descriptors are freshly allocated and exclusively owned by us.
        let read_fd = unsafe { OwnedFd::from_raw_fd(fds[0]) };
        let write_fd = unsafe { OwnedFd::from_raw_fd(fds[1]) };
        set_cloexec_nonblock(read_fd.as_raw_fd())?;
        set_cloexec_nonblock(write_fd.as_raw_fd())?;
        Ok((read_fd, write_fd))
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

    fn restore_sigaction(signum: libc::c_int, prev: &libc::sigaction) {
        // SAFETY: Restoring a previously captured `libc::sigaction` struct.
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

        let (read_fd, write_fd) = create_self_pipe()?;
        let stop = Arc::new(AtomicBool::new(false));

        SIGNAL_RECEIVED.store(false, Ordering::Release);
        PIPE_WRITE_FD.store(write_fd.as_raw_fd(), Ordering::Release);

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
                restore_sigaction(libc::SIGINT, &prev_sigint);
                PIPE_WRITE_FD.store(-1, Ordering::Release);
                return Err(err);
            }
        };

        let watcher_stop = Arc::clone(&stop);
        let spawn_res = thread::Builder::new()
            .name("wtime-shutdown-signal".to_owned())
            .spawn(move || {
                let raw_read = read_fd.as_raw_fd();
                loop {
                    let mut pfd = libc::pollfd {
                        fd: raw_read,
                        events: libc::POLLIN,
                        revents: 0,
                    };
                    // SAFETY: `pfd` points to 1 valid `pollfd` referencing our open `read_fd`.
                    let rc = unsafe { libc::poll(&mut pfd, 1, -1) };
                    if rc > 0 {
                        drain_pipe(raw_read);
                    }
                    if watcher_stop.load(Ordering::Acquire) {
                        break;
                    }
                    if SIGNAL_RECEIVED.swap(false, Ordering::AcqRel) {
                        dispatch_all_listeners();
                    }
                }
                drop(read_fd);
            });

        let watcher = match spawn_res {
            Ok(handle) => handle,
            Err(err) => {
                restore_sigaction(libc::SIGTERM, &prev_sigterm);
                restore_sigaction(libc::SIGINT, &prev_sigint);
                PIPE_WRITE_FD.store(-1, Ordering::Release);
                return Err(err);
            }
        };

        st.active_count = 1;
        st.prev_sigint = Some(prev_sigint);
        st.prev_sigterm = Some(prev_sigterm);
        st.pipe_write = Some(write_fd);
        st.watcher_stop = Some(stop);
        st.watcher = Some(watcher);
        Ok(())
    }

    pub(super) fn release() {
        let teardown = {
            let mut st = state().lock().unwrap_or_else(|e| e.into_inner());
            if st.active_count == 0 {
                return;
            }
            st.active_count -= 1;
            if st.active_count > 0 {
                return;
            }
            if let Some(prev) = st.prev_sigterm.take() {
                restore_sigaction(libc::SIGTERM, &prev);
            }
            if let Some(prev) = st.prev_sigint.take() {
                restore_sigaction(libc::SIGINT, &prev);
            }
            PIPE_WRITE_FD.store(-1, Ordering::Release);
            SIGNAL_RECEIVED.store(false, Ordering::Release);
            (
                st.watcher_stop.take(),
                st.pipe_write.take(),
                st.watcher.take(),
            )
        };

        let (stop, pipe_write, watcher) = teardown;
        if let Some(stop) = stop {
            stop.store(true, Ordering::Release);
        }
        if let Some(ref wf) = pipe_write {
            let wake: u8 = 0;
            // SAFETY: `wf` is still open until after `watcher.join()`, waking `poll(2)` cleanly.
            let _ = unsafe {
                libc::write(
                    wf.as_raw_fd(),
                    (&wake as *const u8).cast::<libc::c_void>(),
                    1,
                )
            };
        }
        if let Some(handle) = watcher {
            let _ = handle.join();
        }
        drop(pipe_write);
    }
}

#[cfg(windows)]
mod platform {
    use std::io;
    use std::sync::{Mutex, OnceLock};

    use super::dispatch_all_listeners;

    type HandlerRoutine = unsafe extern "system" fn(ctrl_type: u32) -> i32;

    const CTRL_C_EVENT: u32 = 0;
    const CTRL_BREAK_EVENT: u32 = 1;
    const CTRL_CLOSE_EVENT: u32 = 2;
    const CTRL_SHUTDOWN_EVENT: u32 = 6;

    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn SetConsoleCtrlHandler(handler_routine: Option<HandlerRoutine>, add: i32) -> i32;
    }

    fn active_count() -> &'static Mutex<usize> {
        static COUNT: OnceLock<Mutex<usize>> = OnceLock::new();
        COUNT.get_or_init(|| Mutex::new(0))
    }

    unsafe extern "system" fn windows_ctrl_handler(ctrl_type: u32) -> i32 {
        match ctrl_type {
            CTRL_C_EVENT | CTRL_BREAK_EVENT | CTRL_CLOSE_EVENT | CTRL_SHUTDOWN_EVENT => {
                dispatch_all_listeners();
                1
            }
            _ => 0,
        }
    }

    pub(super) fn acquire() -> io::Result<()> {
        let mut count = active_count().lock().unwrap_or_else(|e| e.into_inner());
        if *count > 0 {
            *count += 1;
            return Ok(());
        }
        // SAFETY: `windows_ctrl_handler` matches the Win32 `PHANDLER_ROUTINE` ABI.
        let ok = unsafe { SetConsoleCtrlHandler(Some(windows_ctrl_handler), 1) };
        if ok == 0 {
            return Err(io::Error::last_os_error());
        }
        *count = 1;
        Ok(())
    }

    pub(super) fn release() {
        let mut count = active_count().lock().unwrap_or_else(|e| e.into_inner());
        if *count == 0 {
            return;
        }
        *count -= 1;
        if *count == 0 {
            // SAFETY: Removing the exact handler previously added with `add = 1`.
            let _ = unsafe { SetConsoleCtrlHandler(Some(windows_ctrl_handler), 0) };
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

        // Re-installing after Drop verifies clean handler restoration and watcher teardown.
        let sig2 = ShutdownSignal::install().expect("reinstall shutdown signal after drop");
        assert!(!sig2.is_triggered());
        drop(sig2);
    }
}
