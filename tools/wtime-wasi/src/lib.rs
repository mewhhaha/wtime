#![forbid(unsafe_code)]
#![warn(missing_docs)]
//! Standalone WASI Preview 1 (`wasi_snapshot_preview1`) host implementation for [`wtime_runtime`].
//!
//! `wtime-wasi` stays strictly outside the zero-dependency core workspace while preserving the
//! same `#![forbid(unsafe_code)]`, zero-external-dependency guarantees. It provides capability-based
//! filesystem sandboxing, deterministic or host clocks, safe OS or seeded randomness, and
//! in-memory or inherited stdio streams.
//!
//! # Example
//!
//! ```
//! use wtime_runtime::{Config, Engine, Linker, Store};
//! use wtime_wasi::{WasiCtxBuilder, instantiate_wasi, register_wasi_preview1, run_wasi_start};
//!
//! // Minimal WASI module that writes "hi\n" to stdout (fd 1) and exits with code 0.
//! # let mut wasm = vec![0x00, 0x61, 0x73, 0x6d, 0x01, 0x00, 0x00, 0x00];
//! # // type 0: (i32) -> ()  [proc_exit], type 1: () -> () [_start]
//! # wasm.extend_from_slice(&[0x01, 0x08, 0x02, 0x60, 0x01, 0x7f, 0x00, 0x60, 0x00, 0x00]);
//! # // import "wasi_snapshot_preview1"."proc_exit" func type 0
//! # let mut imp = vec![0x01];
//! # imp.push(22); imp.extend_from_slice(b"wasi_snapshot_preview1");
//! # imp.push(9); imp.extend_from_slice(b"proc_exit");
//! # imp.extend_from_slice(&[0x00, 0x00]);
//! # wasm.push(0x02); wasm.push(imp.len() as u8); wasm.extend_from_slice(&imp);
//! # // func 1: type 1
//! # wasm.extend_from_slice(&[0x03, 0x02, 0x01, 0x01]);
//! # // memory 0: min 1 page
//! # wasm.extend_from_slice(&[0x05, 0x03, 0x01, 0x00, 0x01]);
//! # // export "memory" -> mem 0, "_start" -> func 1
//! # wasm.extend_from_slice(&[
//! #     0x07, 0x13, 0x02,
//! #     0x06, b'm', b'e', b'm', b'o', b'r', b'y', 0x02, 0x00,
//! #     0x06, b'_', b's', b't', b'a', b'r', b't', 0x00, 0x01,
//! # ]);
//! # // code: call proc_exit(0)
//! # wasm.extend_from_slice(&[0x0a, 0x08, 0x01, 0x06, 0x00, 0x41, 0x00, 0x10, 0x00, 0x0b]);
//! let engine = Engine::new(Config::default())?;
//! let module = engine.compile(&wasm)?;
//! let mut store = Store::new(&engine);
//! let mut linker = Linker::new(&engine);
//!
//! let ctx = WasiCtxBuilder::new().args(["demo"]).build();
//! register_wasi_preview1(&mut store, &mut linker, &ctx)?;
//!
//! let instance = instantiate_wasi(&mut store, &linker, &module, &ctx)?;
//! let exit_code = run_wasi_start(&mut store, instance, &ctx)?;
//! assert_eq!(exit_code, 0);
//! # Ok::<(), wtime_runtime::Error>(())
//! ```

mod clock;
mod fs_sandbox;
mod preview1;
mod random;
mod state;
mod stdio;
mod types;

use std::fmt;
use std::fs;
use std::io;
use std::path::Path;
use std::sync::{Arc, Mutex};

use wtime_runtime::{
    Error, ErrorKind, External, Instance, Linker, Memory, Module, RunOutcome, Store, TrapCode,
};

pub use clock::{DeterministicClock, WasiClock};
pub use random::RandomSource;
pub use stdio::{DEFAULT_MAX_PIPE_BYTES, MemoryPipe, StdinStream, StdoutStream};
pub use types::{
    ClockId, DirPerms, Errno, FilePerms, FileType, WASI_SNAPSHOT_PREVIEW1, fdflags, fstflags,
    lookupflags, oflags, poll, rights, whence,
};

use random::RandomEngine;
use state::{PROC_EXIT_TRAP_PREFIX, PreopenSpec, WasiState, WasiStateInit};

/// Structured exit status returned when a WASI guest terminates via `proc_exit`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct WasiExit {
    /// Exit status code passed by the guest to `wasi_snapshot_preview1::proc_exit`.
    pub code: i32,
}

impl WasiExit {
    /// Extracts a [`WasiExit`] from a [`wtime_runtime::Error`] produced by `proc_exit`.
    ///
    /// Returns `None` for normal WebAssembly traps (such as `unreachable` or out-of-bounds
    /// memory accesses) and non-trap errors.
    pub fn from_error(err: &Error) -> Option<Self> {
        if err.kind != ErrorKind::Trap || err.trap_code != Some(TrapCode::Other) {
            return None;
        }
        let rest = err.message.strip_prefix(PROC_EXIT_TRAP_PREFIX)?;
        let code = rest.parse::<i32>().ok()?;
        Some(Self { code })
    }
}

impl fmt::Display for WasiExit {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "WASI guest exited with status {}", self.code)
    }
}

/// Builder for constructing an isolated [`WasiCtx`].
///
/// By default a new builder grants **zero ambient capabilities**:
/// - empty `args` and `env`,
/// - null `stdin` (immediate EOF),
/// - in-memory capturing `stdout` and `stderr` pipes (capped at [`DEFAULT_MAX_PIPE_BYTES`]),
/// - no preopened directories,
/// - real host system clocks ([`WasiClock::system`]) and safe OS entropy ([`RandomSource::Os`]).
#[derive(Default)]
pub struct WasiCtxBuilder {
    args: Vec<Vec<u8>>,
    envs: Vec<Vec<u8>>,
    stdin: StdinStream,
    stdout: Option<StdoutStream>,
    stderr: Option<StdoutStream>,
    preopens: Vec<PreopenSpec>,
    clock: WasiClock,
    random: RandomSource,
}

impl WasiCtxBuilder {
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

    /// Preopens a host directory at `guest_path` with capability-sandboxed permissions.
    ///
    /// `host_path` is canonicalized immediately and verified to be an existing directory.
    /// Every subsequent guest `path_*` operation against this preopen canonicalizes paths
    /// component-by-component and rejects absolute paths, `..` traversal escapes, and
    /// symlink escapes outside the canonicalized host root with [`Errno::NotCapable`].
    pub fn preopened_dir(
        &mut self,
        host_path: impl AsRef<Path>,
        guest_path: impl Into<String>,
        dir_perms: DirPerms,
        file_perms: FilePerms,
    ) -> io::Result<&mut Self> {
        let host_canonical = fs::canonicalize(host_path.as_ref())?;
        if !host_canonical.is_dir() {
            return Err(io::Error::new(
                io::ErrorKind::NotADirectory,
                "preopened_dir host_path is not a directory",
            ));
        }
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
        self.preopens.push(PreopenSpec {
            host_canonical,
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

    /// Finalizes the builder into a shareable [`WasiCtx`] handle.
    pub fn build(&mut self) -> WasiCtx {
        let stdout = self.stdout.take().unwrap_or_else(StdoutStream::capture);
        let stderr = self.stderr.take().unwrap_or_else(StdoutStream::capture);
        let stdin = std::mem::replace(&mut self.stdin, StdinStream::Null);
        let args = std::mem::take(&mut self.args);
        let envs = std::mem::take(&mut self.envs);
        let preopens = std::mem::take(&mut self.preopens);
        let random = RandomEngine::new(&self.random);
        let clock = self.clock.clone();

        WasiCtx {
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
        }
    }
}

/// Shared handle to a configured WASI Preview 1 host context.
///
/// Cloning a `WasiCtx` clones only the internal `Arc` handle; all clones share the same
/// file descriptor table, stdio buffers, clock state, attached guest memory, and exit status.
#[derive(Clone)]
pub struct WasiCtx {
    state: Arc<Mutex<WasiState>>,
}

impl WasiCtx {
    pub(crate) fn shared_state(&self) -> &Arc<Mutex<WasiState>> {
        &self.state
    }

    /// Registers all `wasi_snapshot_preview1` imports for this context on `linker`.
    pub fn add_to_linker(&self, store: &mut Store, linker: &mut Linker) -> Result<(), Error> {
        register_wasi_preview1(store, linker, self)
    }

    /// Explicitly binds the guest linear [`Memory`] used by WASI host calls.
    pub fn set_memory(&self, memory: Memory) {
        if let Ok(mut guard) = self.state.lock() {
            guard.memory = Some(memory);
        }
    }

    /// Extracts the exported `"memory"` from `instance` and binds it on this context.
    pub fn attach_instance(&self, store: &Store, instance: Instance) -> Result<Memory, Error> {
        let External::Memory(memory) = instance.export(store, "memory")? else {
            return Err(Error::new(
                ErrorKind::Link,
                "WASI instance export 'memory' is not a linear memory",
            ));
        };
        self.set_memory(memory);
        Ok(memory)
    }

    /// Returns the exit code passed by the guest to `proc_exit`, if `proc_exit` was called.
    pub fn exit_code(&self) -> Option<i32> {
        self.state.lock().ok().and_then(|g| g.exit_code)
    }

    /// Clears any recorded `proc_exit` status before re-invoking a guest function.
    pub fn clear_exit_code(&self) {
        if let Ok(mut guard) = self.state.lock() {
            guard.exit_code = None;
        }
    }

    /// Returns all bytes captured in the in-memory `stdout` pipe (empty if not capturing).
    pub fn stdout_bytes(&self) -> Vec<u8> {
        self.state
            .lock()
            .ok()
            .and_then(|g| g.stdout_pipe.as_ref().map(MemoryPipe::contents))
            .unwrap_or_default()
    }

    /// Returns captured `stdout` decoded lossily as UTF-8.
    pub fn stdout_string(&self) -> String {
        String::from_utf8_lossy(&self.stdout_bytes()).into_owned()
    }

    /// Returns all bytes captured in the in-memory `stderr` pipe (empty if not capturing).
    pub fn stderr_bytes(&self) -> Vec<u8> {
        self.state
            .lock()
            .ok()
            .and_then(|g| g.stderr_pipe.as_ref().map(MemoryPipe::contents))
            .unwrap_or_default()
    }

    /// Returns captured `stderr` decoded lossily as UTF-8.
    pub fn stderr_string(&self) -> String {
        String::from_utf8_lossy(&self.stderr_bytes()).into_owned()
    }

    /// Classifies the result of [`Store::invoke`], converting a `proc_exit` trap into `Ok(code)`.
    ///
    /// Normal return without calling `proc_exit` yields `Ok(0)`. Genuine WebAssembly traps,
    /// uncaught guest exceptions, unhandled suspensions, and host/resource errors are returned as `Err`.
    pub fn classify_run(&self, result: Result<RunOutcome, Error>) -> Result<i32, Error> {
        match result {
            Ok(RunOutcome::Returned(_)) => Ok(self.exit_code().unwrap_or(0)),
            Ok(RunOutcome::Exception(exn)) => Err(Error::trap(
                TrapCode::Other,
                format!("uncaught guest exception: {exn:?}"),
            )),
            Ok(RunOutcome::Suspended { tag, .. }) => Err(Error::new(
                ErrorKind::Host,
                format!("WASI guest suspended on unhandled tag {tag:?}"),
            )),
            Err(err) => {
                if let Some(exit) = WasiExit::from_error(&err)
                    && self.exit_code() == Some(exit.code)
                {
                    return Ok(exit.code);
                }
                Err(err)
            }
        }
    }
}

/// Registers all `wasi_snapshot_preview1` host functions on `linker` backed by `ctx`.
pub fn register_wasi_preview1(
    store: &mut Store,
    linker: &mut Linker,
    ctx: &WasiCtx,
) -> Result<(), Error> {
    preview1::register_all(store, linker, ctx)
}

/// Alias for [`register_wasi_preview1`] matching common WebAssembly linker conventions.
pub fn add_to_linker(store: &mut Store, linker: &mut Linker, ctx: &WasiCtx) -> Result<(), Error> {
    register_wasi_preview1(store, linker, ctx)
}

/// Instantiates a WASI Preview 1 [`Module`] and binds its exported `"memory"` onto `ctx`.
///
/// If the module does not export `"memory"`, instantiation succeeds without attaching memory
/// (callers may attach an imported memory via [`WasiCtx::set_memory`] before instantiation).
pub fn instantiate_wasi(
    store: &mut Store,
    linker: &Linker,
    module: &Module,
    ctx: &WasiCtx,
) -> Result<Instance, Error> {
    let instance = linker.instantiate(store, module)?;
    if let Ok(External::Memory(memory)) = instance.export(store, "memory") {
        ctx.set_memory(memory);
    }
    Ok(instance)
}

/// Invokes a WASI command module's exported `_start` function and returns its exit code.
///
/// Clears any previous [`WasiCtx::exit_code`], invokes `_start`, and converts a `proc_exit(code)`
/// termination into `Ok(code)` while preserving real traps and resource-limit errors as `Err`.
pub fn run_wasi_start(store: &mut Store, instance: Instance, ctx: &WasiCtx) -> Result<i32, Error> {
    let External::Func(start) = instance.export(store, "_start")? else {
        return Err(Error::new(
            ErrorKind::Link,
            "WASI module export '_start' is not a function",
        ));
    };
    ctx.clear_exit_code();
    let outcome = store.invoke(start, &[]);
    ctx.classify_run(outcome)
}
