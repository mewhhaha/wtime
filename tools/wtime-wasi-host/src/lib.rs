#![warn(missing_docs)]
//! Standalone WASI Preview 1 (`wasi_snapshot_preview1`) host implementation for
//! [`wtime_aot_host`] with an OS handle-relative confined filesystem sandbox.
//!
//! # Security Architecture
//!
//! - **Zero ambient capabilities by default**: a newly constructed [`WasiHostCtxBuilder`] exposes
//!   no command-line arguments, no environment variables, no preopened directories, null `stdin`
//!   (immediate EOF), and bounded in-memory capturing `stdout`/`stderr` pipes.
//! - **OS handle-relative filesystem confinement**: every preopened directory and every opened
//!   subdirectory retains an open OS directory descriptor (`OwnedFd` on Unix, Win32/NT directory
//!   handle on Windows).
//!   - On **Linux**, lookups use `openat2(..., RESOLVE_BENEATH | RESOLVE_NO_MAGICLINKS)` (falling
//!     back to component-by-component dirfd-stack traversal only on `ENOSYS`).
//!   - On **macOS**, lookups walk component by component with a stack of open directory descriptors
//!     (`openat(..., O_RDONLY | O_DIRECTORY | O_NOFOLLOW | O_CLOEXEC)`), never passing `".."` to
//!     the kernel and rejecting absolute paths, `..` escapes, and symlink escapes.
//!   - On **Windows**, relative guest paths are tokenized into ordered raw components without
//!     lexically cancelling `..` (rejecting drive prefixes, UNC/extended prefixes, NUL bytes, DOS
//!     device names including superscript forms, and NTFS ADS), walked component by component via
//!     handle-anchored `NtCreateFile(RootDirectory, FILE_OPEN_REPARSE_POINT)` over a retained
//!     directory handle stack (honoring per-directory `FileCaseSensitiveInfo`), and mutated
//!     atomically relative to verified parent handles (`NtCreateFile`, `SetFileInformationByHandle`,
//!     `NtSetInformationFile`, `FSCTL_SET_REPARSE_POINT`).
//! - **Native `wtime-aot-host` integration**: registers all 46 `wasi_snapshot_preview1` imports on
//!   [`wtime_aot_host::Linker`] via [`add_to_linker`], uses real OS polling (`poll(2)` on Unix,
//!   `PeekNamedPipe` / `NtQueryInformationFile(FilePipeLocalInformation)` / `WaitForSingleObject`
//!   / `Sleep` on Windows) in `poll_oneoff`, and surfaces `proc_exit` cleanly via a downcastable
//!   [`WasiExit`] error.
//!
//! # Example
//!
//! ```no_run
//! use wtime_aot_host::{Config, Engine, Linker, Module, Store};
//! use wtime_wasi_host::{
//!     DirPerms, FilePerms, WasiHostCtx, WasiHostCtxBuilder, add_to_linker, run_wasi_start,
//! };
//!
//! fn run(wasm_bytes: &[u8]) -> wtime_aot_host::Result<(i32, String)> {
//!     let engine = Engine::new(&Config::new())?;
//!     let module = Module::new(&engine, wasm_bytes)?;
//!     let mut linker = Linker::new(&engine);
//!     add_to_linker(&mut linker, |ctx: &mut WasiHostCtx| ctx)?;
//!
//!     let ctx = WasiHostCtxBuilder::new()
//!         .args(["demo", "--flag"])
//!         .env("MODE", "sandbox")
//!         .preopened_dir("/tmp", "/work", DirPerms::READ, FilePerms::READ)
//!         .map_err(wtime_aot_host::Error::new)?
//!         .build();
//!
//!     let mut store = Store::new(&engine, ctx);
//!     let instance = linker.instantiate(&mut store, &module)?;
//!     let code = run_wasi_start(&mut store, &instance, |ctx| ctx)?;
//!     Ok((code, store.data().stdout_string()))
//! }
//! ```

mod clock;
mod os_fs;
#[cfg(any(test, windows))]
mod os_fs_windows;
pub mod os_reactor;
mod preview1;
mod random;
mod shutdown_signal;
mod state;
mod stdio;
mod threads;
mod types;

use std::error::Error as StdError;
use std::fmt;
use std::io;
use std::path::Path;
use std::sync::{Arc, Mutex, MutexGuard};

use wtime_aot_host::{AsContextMut, Error, Instance, Linker, Memory, Result as HostResult};

pub use clock::{DeterministicClock, WasiClock};
pub use os_fs::DirReadEntry;
pub use os_reactor::{OsReactor, ReactorEvent, ReactorInterest, ReactorToken, ReactorWaker};
pub use random::RandomSource;
pub use shutdown_signal::ShutdownSignal;
pub use stdio::{DEFAULT_MAX_PIPE_BYTES, MemoryPipe, StdinStream, StdoutStream};
pub use threads::{
    DEFAULT_MAX_WASI_THREADS, WASI_THREAD_SPAWN, WASI_THREAD_START, WASI_THREADS_MODULE,
    WasiThreadError, WasiThreadTermination, WasiThreadsConfig, WasiThreadsCtx,
    add_wasi_threads_to_linker, add_wasi_threads_to_linker_with_store_factory,
    add_wasi_threads_to_linker_with_store_init,
};
pub use types::{
    ClockId, DirPerms, Errno, FilePerms, FileType, WASI_SNAPSHOT_PREVIEW1, fdflags, fstflags,
    lookupflags, oflags, poll, rights, whence,
};

use os_fs::{OsDir, OsDirCursor};
use random::RandomEngine;
use state::{FdEntry, PreopenSpec, WasiState, WasiStateInit};

/// Structured exit status returned when a WASI guest terminates via `proc_exit`.
///
/// Attached directly inside [`wtime_aot_host::Error`] when a guest calls
/// `wasi_snapshot_preview1::proc_exit`, allowing embedders to distinguish normal guest exits from
/// WebAssembly traps via [`WasiExit::from_error`].
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct WasiExit {
    /// Exit status code passed by the guest to `proc_exit`.
    pub code: i32,
}

impl WasiExit {
    /// Extracts a [`WasiExit`] from a [`wtime_aot_host::Error`] produced by `proc_exit`.
    ///
    /// Returns `None` for normal WebAssembly traps (such as `unreachable`, out-of-bounds memory
    /// accesses, out-of-fuel, or epoch/interrupt preemption) and unrelated host errors.
    pub fn from_error(err: &Error) -> Option<Self> {
        err.downcast_ref::<Self>().copied()
    }
}

impl fmt::Display for WasiExit {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "WASI guest exited with status {}", self.code)
    }
}

impl StdError for WasiExit {}

/// Builder for constructing an isolated [`WasiHostCtx`].
///
/// By default a new builder grants **zero ambient capabilities**:
/// - empty `args` and `env`,
/// - null `stdin` (immediate EOF),
/// - in-memory capturing `stdout` and `stderr` pipes (capped at [`DEFAULT_MAX_PIPE_BYTES`]),
/// - no preopened directories,
/// - real host system clocks ([`WasiClock::system`]) and OS CSPRNG entropy ([`RandomSource::Os`]).
#[derive(Default)]
pub struct WasiHostCtxBuilder {
    args: Vec<Vec<u8>>,
    envs: Vec<Vec<u8>>,
    stdin: StdinStream,
    stdout: Option<StdoutStream>,
    stderr: Option<StdoutStream>,
    preopens: Vec<PreopenSpec>,
    clock: WasiClock,
    random: RandomSource,
}

impl WasiHostCtxBuilder {
    /// Creates a new builder with zero ambient capabilities.
    pub fn new() -> Self {
        Self {
            args: Vec::new(),
            envs: Vec::new(),
            stdin: StdinStream::Null,
            stdout: Some(StdoutStream::capture()),
            stderr: Some(StdoutStream::capture()),
            preopens: Vec::new(),
            clock: WasiClock::system(),
            random: RandomSource::Os,
        }
    }

    /// Appends a single command-line argument.
    pub fn arg(&mut self, arg: impl AsRef<str>) -> &mut Self {
        self.args.push(arg.as_ref().as_bytes().to_vec());
        self
    }

    /// Appends an iterator of command-line arguments.
    pub fn args<I, S>(&mut self, args: I) -> &mut Self
    where
        I: IntoIterator<Item = S>,
        S: AsRef<str>,
    {
        for a in args {
            self.arg(a);
        }
        self
    }

    /// Inherits command-line arguments from the host process (`std::env::args`).
    pub fn inherit_args(&mut self) -> &mut Self {
        for a in std::env::args() {
            self.args.push(a.into_bytes());
        }
        self
    }

    /// Appends a single `KEY=VALUE` environment variable.
    pub fn env(&mut self, key: impl AsRef<str>, value: impl AsRef<str>) -> &mut Self {
        let mut entry = Vec::with_capacity(key.as_ref().len() + 1 + value.as_ref().len());
        entry.extend_from_slice(key.as_ref().as_bytes());
        entry.push(b'=');
        entry.extend_from_slice(value.as_ref().as_bytes());
        self.envs.push(entry);
        self
    }

    /// Appends an iterator of `(key, value)` environment variable pairs.
    pub fn envs<I, K, V>(&mut self, envs: I) -> &mut Self
    where
        I: IntoIterator<Item = (K, V)>,
        K: AsRef<str>,
        V: AsRef<str>,
    {
        for (k, v) in envs {
            self.env(k, v);
        }
        self
    }

    /// Inherits environment variables from the host process (`std::env::vars`).
    pub fn inherit_env(&mut self) -> &mut Self {
        for (k, v) in std::env::vars() {
            self.env(k, v);
        }
        self
    }

    /// Sets the guest standard input (FD 0) stream explicitly.
    pub fn stdin(&mut self, stream: StdinStream) -> &mut Self {
        self.stdin = stream;
        self
    }

    /// Configures guest `stdin` from an in-memory byte slice or vector.
    pub fn stdin_bytes(&mut self, bytes: impl Into<Vec<u8>>) -> &mut Self {
        self.stdin = StdinStream::from_bytes(bytes);
        self
    }

    /// Configures guest `stdin` to read from a shared [`MemoryPipe`].
    pub fn stdin_pipe(&mut self, pipe: MemoryPipe) -> &mut Self {
        self.stdin = StdinStream::Pipe(pipe);
        self
    }

    /// Configures guest `stdin` to inherit the host process's standard input.
    pub fn inherit_stdin(&mut self) -> &mut Self {
        self.stdin = StdinStream::Inherit;
        self
    }

    /// Configures guest `stdin` as an empty stream (immediate EOF).
    pub fn null_stdin(&mut self) -> &mut Self {
        self.stdin = StdinStream::Null;
        self
    }

    /// Sets the guest standard output (FD 1) stream explicitly.
    pub fn stdout(&mut self, stream: StdoutStream) -> &mut Self {
        self.stdout = Some(stream);
        self
    }

    /// Configures guest `stdout` to write into a shared [`MemoryPipe`].
    pub fn stdout_pipe(&mut self, pipe: MemoryPipe) -> &mut Self {
        self.stdout = Some(StdoutStream::Pipe(pipe));
        self
    }

    /// Configures guest `stdout` to inherit the host process's standard output.
    pub fn inherit_stdout(&mut self) -> &mut Self {
        self.stdout = Some(StdoutStream::InheritStdout);
        self
    }

    /// Configures guest `stdout` to discard all written bytes.
    pub fn null_stdout(&mut self) -> &mut Self {
        self.stdout = Some(StdoutStream::Null);
        self
    }

    /// Sets the guest standard error (FD 2) stream explicitly.
    pub fn stderr(&mut self, stream: StdoutStream) -> &mut Self {
        self.stderr = Some(stream);
        self
    }

    /// Configures guest `stderr` to write into a shared [`MemoryPipe`].
    pub fn stderr_pipe(&mut self, pipe: MemoryPipe) -> &mut Self {
        self.stderr = Some(StdoutStream::Pipe(pipe));
        self
    }

    /// Configures guest `stderr` to inherit the host process's standard error.
    pub fn inherit_stderr(&mut self) -> &mut Self {
        self.stderr = Some(StdoutStream::InheritStderr);
        self
    }

    /// Configures guest `stderr` to discard all written bytes.
    pub fn null_stderr(&mut self) -> &mut Self {
        self.stderr = Some(StdoutStream::Null);
        self
    }

    /// Convenience helper to inherit host `stdin`, `stdout`, and `stderr`.
    pub fn inherit_stdio(&mut self) -> &mut Self {
        self.inherit_stdin().inherit_stdout().inherit_stderr()
    }

    /// Preopens a host directory at `guest_path` with OS handle-relative capability confinement.
    ///
    /// Immediately opens and retains an OS directory descriptor (`O_RDONLY | O_DIRECTORY |
    /// O_CLOEXEC` on Unix) pointing at `host_path`. Every subsequent guest `path_*` call executes
    /// relative to that retained descriptor (`openat2(..., RESOLVE_BENEATH | RESOLVE_NO_MAGICLINKS)`
    /// on Linux, component-by-component `openat(..., O_DIRECTORY | O_NOFOLLOW)` on macOS).
    pub fn preopened_dir(
        &mut self,
        host_path: impl AsRef<Path>,
        guest_path: impl Into<String>,
        dir_perms: DirPerms,
        file_perms: FilePerms,
    ) -> io::Result<&mut Self> {
        let mut guest = guest_path.into();
        if guest.is_empty() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "preopened_dir guest_path must not be empty",
            ));
        }
        while guest.len() > 1 && guest.ends_with('/') {
            guest.pop();
        }
        let os_dir = OsDir::open_preopen(host_path.as_ref())?;
        self.preopens.push(PreopenSpec {
            os_dir,
            guest_path: guest,
            dir_perms,
            file_perms,
        });
        Ok(self)
    }

    /// Sets the clock backend used for `clock_res_get`, `clock_time_get`, and `poll_oneoff`.
    pub fn clock(&mut self, clock: WasiClock) -> &mut Self {
        self.clock = clock;
        self
    }

    /// Configures a deterministic virtual clock starting at the given nanosecond timestamps.
    pub fn deterministic_clock(&mut self, realtime_ns: u64, monotonic_ns: u64) -> &mut Self {
        self.clock = WasiClock::deterministic(realtime_ns, monotonic_ns);
        self
    }

    /// Sets the entropy source used for `random_get`.
    pub fn random(&mut self, random: RandomSource) -> &mut Self {
        self.random = random;
        self
    }

    /// Configures a deterministic seeded PRNG for `random_get`.
    pub fn deterministic_random(&mut self, seed: u64) -> &mut Self {
        self.random = RandomSource::Deterministic(seed);
        self
    }

    /// Finalizes the builder into a [`WasiHostCtx`] suitable for storing inside a
    /// [`wtime_aot_host::Store`].
    pub fn build(&mut self) -> WasiHostCtx {
        let stdout = self.stdout.take().unwrap_or_else(StdoutStream::capture);
        let stderr = self.stderr.take().unwrap_or_else(StdoutStream::capture);
        let stdin = std::mem::replace(&mut self.stdin, StdinStream::Null);
        let args = std::mem::take(&mut self.args);
        let envs = std::mem::take(&mut self.envs);
        let preopens = std::mem::take(&mut self.preopens);
        let random = RandomEngine::new(&self.random);
        let clock = self.clock.clone();

        WasiHostCtx {
            state: Arc::new(Mutex::new(WasiState::new(WasiStateInit {
                args,
                envs,
                stdin,
                stdout,
                stderr,
                preopens,
                clock,
                random,
            }))),
            memory: None,
        }
    }
}

/// Incremental, bounded OS directory stream cursor opened from a directory FD on [`WasiHostCtx`].
///
/// Retains an independent OS directory stream (`fdopendir` on Unix) and reads at most one bounded
/// batch per [`Self::read_batch`] call without rescanning or materializing the full directory.
pub struct DirReadCursor {
    inner: Mutex<OsDirCursor>,
}

impl fmt::Debug for DirReadCursor {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("DirReadCursor").finish_non_exhaustive()
    }
}

impl DirReadCursor {
    /// Reads the next bounded batch of entries (at most `max_entries` entries and stopping once
    /// accumulated entry metadata reaches `max_bytes`), skipping `"."` and `".."`.
    ///
    /// Returns `(entries, eof)` where `eof == true` indicates the directory stream has reached its
    /// end and its underlying OS directory stream has been closed.
    pub fn read_batch(
        &self,
        max_entries: usize,
        max_bytes: usize,
    ) -> Result<(Vec<DirReadEntry>, bool), Errno> {
        let mut guard = self.inner.lock().map_err(|_| Errno::Io)?;
        guard.read_batch(max_entries, max_bytes)
    }
}

/// WASI Preview 1 host state stored inside a [`wtime_aot_host::Store`].
///
/// Use [`Self::clone_for_thread`] when constructing child [`wtime_aot_host::Store`] contexts for
/// `wasi:threads` so all threads in the same guest process share a single synchronized descriptor
/// table, preopened directory set, stdio streams, clocks, RNG, and exit status.
pub struct WasiHostCtx {
    pub(crate) state: Arc<Mutex<WasiState>>,
    pub(crate) memory: Option<Memory>,
}

impl Default for WasiHostCtx {
    fn default() -> Self {
        WasiHostCtxBuilder::new().build()
    }
}

impl WasiHostCtx {
    pub(crate) fn lock_state(&self) -> MutexGuard<'_, WasiState> {
        self.state.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Creates a sibling [`WasiHostCtx`] handle for a spawned `wasi:threads` child
    /// [`wtime_aot_host::Store`] sharing the exact same underlying descriptor table, preopened
    /// directories, stdio streams, args/env, clocks, RNG, and exit status.
    ///
    /// Files opened, read, written, seeked, or closed on any thread are immediately visible across
    /// all threads sharing this context. Any per-Store fallback linear [`Memory`] set via
    /// [`Self::set_memory`] is cleared on the returned handle because private `Memory` handles are
    /// Store-scoped.
    pub fn clone_for_thread(&self) -> Self {
        Self {
            state: Arc::clone(&self.state),
            memory: None,
        }
    }

    /// Opens an incremental [`DirReadCursor`] for directory descriptor `fd`, enforcing
    /// [`rights::FD_READDIR`] capability checks.
    pub fn open_dir_cursor(&self, fd: u32) -> Result<DirReadCursor, Errno> {
        let state = self.state.lock().map_err(|_| Errno::Io)?;
        let entry = state.fds.get(&fd).ok_or(Errno::Badf)?;
        match entry {
            FdEntry::Dir(d) => {
                if (d.rights_base & rights::FD_READDIR) == 0 {
                    return Err(Errno::NotCapable);
                }
                let inner = d.os_dir.open_cursor()?;
                Ok(DirReadCursor {
                    inner: Mutex::new(inner),
                })
            }
            _ => Err(Errno::NotDir),
        }
    }

    /// Explicitly configures a fallback linear [`Memory`] used when the calling Wasm instance does
    /// not export `"memory"` directly.
    pub fn set_memory(&mut self, memory: Memory) {
        self.memory = Some(memory);
    }

    /// Returns the exit code passed by the guest to `proc_exit`, if `proc_exit` was called.
    pub fn exit_code(&self) -> Option<i32> {
        self.lock_state().exit_code
    }

    /// Clears any recorded `proc_exit` status before re-invoking a guest function.
    pub fn clear_exit_code(&mut self) {
        self.lock_state().exit_code = None;
    }

    /// Returns all bytes captured in the in-memory `stdout` pipe (empty if not capturing).
    pub fn stdout_bytes(&self) -> Vec<u8> {
        let pipe = self.lock_state().stdout_pipe.clone();
        pipe.as_ref().map(MemoryPipe::contents).unwrap_or_default()
    }

    /// Returns captured `stdout` decoded lossily as UTF-8.
    pub fn stdout_string(&self) -> String {
        String::from_utf8_lossy(&self.stdout_bytes()).into_owned()
    }

    /// Returns all bytes captured in the in-memory `stderr` pipe (empty if not capturing).
    pub fn stderr_bytes(&self) -> Vec<u8> {
        let pipe = self.lock_state().stderr_pipe.clone();
        pipe.as_ref().map(MemoryPipe::contents).unwrap_or_default()
    }

    /// Returns captured `stderr` decoded lossily as UTF-8.
    pub fn stderr_string(&self) -> String {
        String::from_utf8_lossy(&self.stderr_bytes()).into_owned()
    }

    /// Classifies the result of invoking a WASI guest entry point, converting a `proc_exit(code)`
    /// termination into `Ok(code)` while preserving real traps and host errors as `Err`.
    pub fn classify_exit(&self, result: HostResult<()>) -> HostResult<i32> {
        match result {
            Ok(()) => Ok(self.exit_code().unwrap_or(0)),
            Err(err) => {
                if let Some(exit) = WasiExit::from_error(&err) {
                    return Ok(exit.code);
                }
                Err(err)
            }
        }
    }
}

/// Registers all 46 `wasi_snapshot_preview1` imports onto `linker`.
///
/// The `get_ctx` accessor extracts `&mut WasiHostCtx` from the [`wtime_aot_host::Store`] user
/// data `T`.
pub fn add_to_linker<T: 'static>(
    linker: &mut Linker<T>,
    get_ctx: impl Fn(&mut T) -> &mut WasiHostCtx + Send + Sync + 'static,
) -> HostResult<()> {
    preview1::register_all(linker, get_ctx)
}

/// Invokes a WASI command module's exported `_start` function and returns its exit code.
///
/// Clears any previous [`WasiHostCtx::exit_code`], invokes `_start`, and converts a
/// `proc_exit(code)` termination into `Ok(code)` while preserving genuine WebAssembly traps and
/// resource-limit errors as `Err`.
pub fn run_wasi_start<T>(
    mut store: impl AsContextMut<Data = T>,
    instance: &Instance,
    get_ctx: impl Fn(&mut T) -> &mut WasiHostCtx,
) -> HostResult<i32> {
    let start = instance
        .get_export(&mut store, "_start")
        .and_then(wtime_aot_host::Extern::into_func)
        .ok_or_else(|| Error::msg("WASI module does not export function '_start'"))?
        .typed::<(), ()>(&store)?;
    get_ctx(store.as_context_mut().data_mut()).clear_exit_code();
    let res = start.call(&mut store, ());
    get_ctx(store.as_context_mut().data_mut()).classify_exit(res)
}
