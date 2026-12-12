//! Native WASI Preview 2 (`0.2.0`) host interface implementations backed by
//! [`wtime_wasi_host::WasiHostCtx`].
//!
//! Wires all 13 core WASI `0.2.0` interfaces onto a [`NativeComponentLinker`]:
//! - `wasi:io/error@0.2.0`
//! - `wasi:io/poll@0.2.0`
//! - `wasi:io/streams@0.2.0`
//! - `wasi:clocks/wall-clock@0.2.0`
//! - `wasi:clocks/monotonic-clock@0.2.0`
//! - `wasi:random/random@0.2.0`
//! - `wasi:cli/environment@0.2.0`
//! - `wasi:cli/exit@0.2.0`
//! - `wasi:cli/stdin@0.2.0`
//! - `wasi:cli/stdout@0.2.0`
//! - `wasi:cli/stderr@0.2.0`
//! - `wasi:filesystem/types@0.2.0`
//! - `wasi:filesystem/preopens@0.2.0`
//!
//! Every I/O operation, `poll(2)`/`FIONREAD` wait, clock query, entropy request, exit signal,
//! atomic `O_APPEND` write, and OS handle-relative `openat2`/`RESOLVE_BENEATH` filesystem access
//! delegates directly to [`wtime_wasi_host::WasiHostCtx`] stored inside the caller's
//! [`wtime_aot_host::Store`].

use std::collections::hash_map::Entry;
use std::collections::{HashMap, VecDeque};
use std::future::Future;
use std::io::IsTerminal;
use std::pin::Pin;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, Weak};
use std::task::{Context, Poll, Wake, Waker};
use std::time::{Duration, Instant};

use wtime_aot_host::{
    AsContextMut, Error, Extern, Func, Linker as CoreLinker, Memory, MemoryType, Result, Store,
    StoreContextMut, Val,
};
use wtime_component::{
    ComponentError, ComponentFuncType, ComponentType, ComponentVal, ResourceHandle, ResourceTable,
    ResourceTypeId, ValType, VariantCase, WasiP2Types, fresh_resource_type_id,
};
use wtime_wasi_host::{
    ClockId, DirPerms, DirReadCursor, DirReadEntry, Errno, FilePerms, OsReactor, ReactorInterest,
    ReactorToken, ReactorWaker, WASI_SNAPSHOT_PREVIEW1, WasiExit, WasiHostCtx,
    add_to_linker as add_wasi_p1_to_linker, fdflags, fstflags, lookupflags, poll, rights,
};

use crate::async_rt::{
    ComponentCallAsync, IoHandleKey, NativeAsyncHostCallContext, ReactorIoGuard, TimerRegistration,
};
use crate::instance::NativeComponentInstance;
use crate::linker::{NativeComponentLinker, NativeHostCallContext};
use crate::resource::{NativeResourceDestructor, component_err};
use crate::wasi_http::{HttpFutureState, register_wasi_http};
use crate::wasi_net::{
    ResolveStreamState, SharedTcpStream, TcpSocketState, UdpSocketState, WasiP2Config,
    register_wasi_sockets,
};

/// Interface name for `wasi:io/error@0.2.0`.
pub const WASI_IO_ERROR: &str = "wasi:io/error@0.2.0";
/// Interface name for `wasi:io/poll@0.2.0`.
pub const WASI_IO_POLL: &str = "wasi:io/poll@0.2.0";
/// Interface name for `wasi:io/streams@0.2.0`.
pub const WASI_IO_STREAMS: &str = "wasi:io/streams@0.2.0";
/// Interface name for `wasi:clocks/wall-clock@0.2.0`.
pub const WASI_CLOCKS_WALL: &str = "wasi:clocks/wall-clock@0.2.0";
/// Interface name for `wasi:clocks/monotonic-clock@0.2.0`.
pub const WASI_CLOCKS_MONOTONIC: &str = "wasi:clocks/monotonic-clock@0.2.0";
/// Interface name for `wasi:random/random@0.2.0`.
pub const WASI_RANDOM: &str = "wasi:random/random@0.2.0";
/// Interface name for `wasi:random/insecure@0.2.0`.
pub const WASI_RANDOM_INSECURE: &str = "wasi:random/insecure@0.2.0";
/// Interface name for `wasi:random/insecure-seed@0.2.0`.
pub const WASI_RANDOM_INSECURE_SEED: &str = "wasi:random/insecure-seed@0.2.0";
/// Interface name for `wasi:cli/environment@0.2.0`.
pub const WASI_CLI_ENVIRONMENT: &str = "wasi:cli/environment@0.2.0";
/// Interface name for `wasi:cli/exit@0.2.0`.
pub const WASI_CLI_EXIT: &str = "wasi:cli/exit@0.2.0";
/// Interface name for `wasi:cli/stdin@0.2.0`.
pub const WASI_CLI_STDIN: &str = "wasi:cli/stdin@0.2.0";
/// Interface name for `wasi:cli/stdout@0.2.0`.
pub const WASI_CLI_STDOUT: &str = "wasi:cli/stdout@0.2.0";
/// Interface name for `wasi:cli/stderr@0.2.0`.
pub const WASI_CLI_STDERR: &str = "wasi:cli/stderr@0.2.0";
/// Interface name for `wasi:cli/terminal-input@0.2.0`.
pub const WASI_CLI_TERMINAL_INPUT: &str = "wasi:cli/terminal-input@0.2.0";
/// Interface name for `wasi:cli/terminal-output@0.2.0`.
pub const WASI_CLI_TERMINAL_OUTPUT: &str = "wasi:cli/terminal-output@0.2.0";
/// Interface name for `wasi:cli/terminal-stdin@0.2.0`.
pub const WASI_CLI_TERMINAL_STDIN: &str = "wasi:cli/terminal-stdin@0.2.0";
/// Interface name for `wasi:cli/terminal-stdout@0.2.0`.
pub const WASI_CLI_TERMINAL_STDOUT: &str = "wasi:cli/terminal-stdout@0.2.0";
/// Interface name for `wasi:cli/terminal-stderr@0.2.0`.
pub const WASI_CLI_TERMINAL_STDERR: &str = "wasi:cli/terminal-stderr@0.2.0";
/// Interface name for `wasi:cli/run@0.2.0`.
pub const WASI_CLI_RUN: &str = "wasi:cli/run@0.2.0";
/// Interface name for `wasi:filesystem/types@0.2.0`.
pub const WASI_FILESYSTEM_TYPES: &str = "wasi:filesystem/types@0.2.0";
/// Interface name for `wasi:filesystem/preopens@0.2.0`.
pub const WASI_FILESYSTEM_PREOPENS: &str = "wasi:filesystem/preopens@0.2.0";

const IO_CHUNK_BYTES: usize = 64 * 1024;
const MAX_BLOCKING_WRITE_ZEROES: u64 = 16 * 1024 * 1024;
const DIR_READDIR_CHUNK_BYTES: usize = 4 * 1024;
const DIR_READDIR_MAX_ENTRIES: usize = 64;
const MAX_RANDOM_BYTES: usize = 16 * 1024 * 1024;
const MAX_POLL_SUBSCRIPTIONS: usize = 4096;
const INITIAL_SCRATCH_PAGES: u32 = 4; // 256 KiB initial bridge scratch
const MAX_SCRATCH_PAGES: u32 = 16; // 1 MiB max bridge scratch
const MAX_SCRATCH_BYTES: usize = (MAX_SCRATCH_PAGES as usize) * 65_536;

type GetWasiCtx<T> = Arc<dyn Fn(&mut T) -> &mut WasiHostCtx + Send + Sync>;

// -----------------------------------------------------------------------------
// Host Resource Payloads & Refcounted WASI File Descriptors
// -----------------------------------------------------------------------------

/// Reference-counted open WASI Preview 1 file descriptor shared across a `descriptor` and any
/// derived `input-stream`, `output-stream`, `directory-entry-stream`, or `pollable` handles.
///
/// The underlying P1 `fd_close` executes **only** when the final live WASI Preview 2 resource
/// referencing a non-preopen descriptor drops.
pub(crate) struct SharedFd {
    fd: u32,
    is_preopen: bool,
    fd_close_fn: Func,
    scratch_mem: Memory,
    refs: AtomicUsize,
}

impl SharedFd {
    fn new(fd: u32, is_preopen: bool, fd_close_fn: Func, scratch_mem: Memory) -> Arc<Self> {
        Arc::new(Self {
            fd,
            is_preopen,
            fd_close_fn,
            scratch_mem,
            refs: AtomicUsize::new(1),
        })
    }

    fn retain(&self) {
        self.refs.fetch_add(1, Ordering::AcqRel);
    }

    fn release<T>(&self, store: &mut StoreContextMut<'_, T>, get_ctx: &GetWasiCtx<T>) {
        let prev = self.refs.fetch_sub(1, Ordering::AcqRel);
        if prev == 1 && !self.is_preopen {
            (get_ctx)(store.data_mut()).set_memory(self.scratch_mem);
            let mut res = [Val::I32(0)];
            let _ = self
                .fd_close_fn
                .call(&mut *store, &[Val::I32(self.fd as i32)], &mut res);
        }
    }
}

struct WasiErrorResource {
    message: String,
    errno: Option<Errno>,
}

/// Bounded in-memory buffer backing HTTP `incoming-body` streams.
pub(crate) struct MemoryInputStreamBuffer {
    pub data: Vec<u8>,
    pub cursor: usize,
    pub closed: bool,
}

impl MemoryInputStreamBuffer {
    pub(crate) fn new(data: Vec<u8>) -> Self {
        Self {
            data,
            cursor: 0,
            closed: false,
        }
    }
}

/// Bounded in-memory buffer backing HTTP `outgoing-body` streams.
pub(crate) struct MemoryOutputStreamBuffer {
    pub data: Vec<u8>,
    pub max_bytes: usize,
    pub closed: bool,
    pub finished: bool,
    pub aborted: bool,
    pub trailers: Option<Vec<(String, Vec<u8>)>>,
}

impl MemoryOutputStreamBuffer {
    pub(crate) fn new(max_bytes: usize) -> Self {
        Self {
            data: Vec::new(),
            max_bytes,
            closed: false,
            finished: false,
            aborted: false,
            trailers: None,
        }
    }
}

#[derive(Clone)]
pub(crate) enum WasiPollable {
    Immediate,
    MonotonicDeadline {
        when_ns: u64,
    },
    FdRead {
        fd: u32,
        shared: Option<Arc<SharedFd>>,
    },
    FdWrite {
        fd: u32,
        shared: Option<Arc<SharedFd>>,
    },
    TcpSocket(Arc<Mutex<TcpSocketState>>),
    TcpRead(Arc<SharedTcpStream>),
    TcpWrite(Arc<SharedTcpStream>),
    UdpIncoming {
        socket: Arc<Mutex<UdpSocketState>>,
        generation: u64,
    },
    ResolveStream(Arc<ResolveStreamState>),
    HttpFuture(Arc<HttpFutureState>),
}

/// Sample each socket interest once per scan. A byte may arrive between
/// duplicate subscriptions, even though the reactor registers them together.
/// The specs keep the Arc allocations alive for the lifetime of the map.
fn ready_indices(
    specs: &[WasiPollable],
    mut probe: impl FnMut(&WasiPollable) -> Result<bool>,
) -> Result<Vec<u32>> {
    #[derive(PartialEq, Eq, Hash)]
    enum Interest {
        Socket(*const Mutex<TcpSocketState>),
        Read(*const SharedTcpStream),
        Write(*const SharedTcpStream),
        Incoming(*const Mutex<UdpSocketState>, u64),
    }

    let mut ready = Vec::new();
    let mut sampled = HashMap::new();
    for (idx, spec) in specs.iter().enumerate() {
        let interest = match spec {
            WasiPollable::TcpSocket(s) => Some(Interest::Socket(Arc::as_ptr(s))),
            WasiPollable::TcpRead(s) => Some(Interest::Read(Arc::as_ptr(s))),
            WasiPollable::TcpWrite(s) => Some(Interest::Write(Arc::as_ptr(s))),
            WasiPollable::UdpIncoming { socket, generation } => {
                Some(Interest::Incoming(Arc::as_ptr(socket), *generation))
            }
            _ => None,
        };
        let is_ready = if specs.len() > 1
            && let Some(key) = interest
        {
            match sampled.entry(key) {
                Entry::Occupied(e) => *e.get(),
                Entry::Vacant(e) => *e.insert(probe(spec)?),
            }
        } else {
            probe(spec)?
        };
        if is_ready {
            ready.push(idx as u32);
        }
    }
    Ok(ready)
}

pub(crate) enum WasiInputStream {
    Stdin {
        fd: u32,
        closed: bool,
    },
    File {
        shared: Arc<SharedFd>,
        offset: u64,
        closed: bool,
    },
    Memory(Arc<Mutex<MemoryInputStreamBuffer>>),
    Tcp(Arc<SharedTcpStream>),
}

pub(crate) enum WasiOutputStream {
    Stdio {
        fd: u32,
        closed: bool,
        write_permit: u64,
    },
    FilePositional {
        shared: Arc<SharedFd>,
        offset: u64,
        closed: bool,
        write_permit: u64,
    },
    FileAppend {
        shared: Arc<SharedFd>,
        closed: bool,
        write_permit: u64,
    },
    Memory {
        buf: Arc<Mutex<MemoryOutputStreamBuffer>>,
        write_permit: u64,
    },
    Tcp {
        stream: Arc<SharedTcpStream>,
        write_permit: u64,
    },
}

impl WasiOutputStream {
    fn fd(&self) -> Option<u32> {
        match self {
            Self::Stdio { fd, .. } => Some(*fd),
            Self::FilePositional { shared, .. } | Self::FileAppend { shared, .. } => {
                Some(shared.fd)
            }
            Self::Memory { .. } | Self::Tcp { .. } => None,
        }
    }

    fn closed(&self) -> bool {
        match self {
            Self::Stdio { closed, .. }
            | Self::FilePositional { closed, .. }
            | Self::FileAppend { closed, .. } => *closed,
            Self::Memory { buf, .. } => buf.lock().map(|g| g.closed).unwrap_or(true),
            Self::Tcp { stream, .. } => stream.is_write_closed(),
        }
    }

    fn set_closed(&mut self) {
        match self {
            Self::Stdio {
                closed,
                write_permit,
                ..
            }
            | Self::FilePositional {
                closed,
                write_permit,
                ..
            }
            | Self::FileAppend {
                closed,
                write_permit,
                ..
            } => {
                *closed = true;
                *write_permit = 0;
            }
            Self::Memory { buf, write_permit } => {
                if let Ok(mut g) = buf.lock() {
                    g.closed = true;
                }
                *write_permit = 0;
            }
            Self::Tcp { write_permit, .. } => {
                *write_permit = 0;
            }
        }
    }

    fn write_permit(&self) -> u64 {
        match self {
            Self::Stdio { write_permit, .. }
            | Self::FilePositional { write_permit, .. }
            | Self::FileAppend { write_permit, .. }
            | Self::Memory { write_permit, .. }
            | Self::Tcp { write_permit, .. } => *write_permit,
        }
    }

    fn set_write_permit(&mut self, permit: u64) {
        match self {
            Self::Stdio { write_permit, .. }
            | Self::FilePositional { write_permit, .. }
            | Self::FileAppend { write_permit, .. }
            | Self::Memory { write_permit, .. }
            | Self::Tcp { write_permit, .. } => *write_permit = permit,
        }
    }
}

struct WasiDescriptor {
    shared: Arc<SharedFd>,
}

struct WasiDirEntryStream {
    shared: Arc<SharedFd>,
    cursor: Arc<DirReadCursor>,
    buffer: VecDeque<DirReadEntry>,
    eof: bool,
}

enum DirReadStep {
    Entry(DirReadEntry),
    Eof,
    Refill(Arc<DirReadCursor>),
}

enum FdPollInfo {
    NotReady,
    Ready {
        nbytes: u64,
        hangup: bool,
        error: Errno,
    },
}

struct WasiP2Dtors<T> {
    poll: NativeResourceDestructor<T>,
    input_stream: NativeResourceDestructor<T>,
    output_stream: NativeResourceDestructor<T>,
    descriptor: NativeResourceDestructor<T>,
    dir_stream: NativeResourceDestructor<T>,
}

impl<T> Clone for WasiP2Dtors<T> {
    fn clone(&self) -> Self {
        Self {
            poll: self.poll.clone(),
            input_stream: self.input_stream.clone(),
            output_stream: self.output_stream.clone(),
            descriptor: self.descriptor.clone(),
            dir_stream: self.dir_stream.clone(),
        }
    }
}

/// RAII cleanup guard ensuring a newly opened WASI file descriptor is closed immediately if
/// inserting it into the component's [`ResourceTable`] fails or unwinds.
struct OwnedFdGuard<'a, T> {
    handles: BridgeHandles,
    get_ctx: &'a GetWasiCtx<T>,
    store: StoreContextMut<'a, T>,
    fd: Option<u32>,
}

impl<'a, T> OwnedFdGuard<'a, T> {
    fn new(
        handles: BridgeHandles,
        get_ctx: &'a GetWasiCtx<T>,
        store: StoreContextMut<'a, T>,
        fd: u32,
    ) -> Self {
        Self {
            handles,
            get_ctx,
            store,
            fd: Some(fd),
        }
    }

    fn disarm(&mut self) {
        self.fd = None;
    }
}

impl<T> Drop for OwnedFdGuard<'_, T> {
    fn drop(&mut self) {
        if let Some(fd) = self.fd.take() {
            let _ = self.handles.fd_close(&mut self.store, self.get_ctx, fd);
        }
    }
}

// -----------------------------------------------------------------------------
// Direct Native WASI Preview 1 Bridge on `wtime-aot-host` + `wtime-wasi-host`
// -----------------------------------------------------------------------------

#[derive(Clone, Copy)]
struct BridgeHandles {
    mem: Memory,
    args_sizes_get: Func,
    args_get: Func,
    environ_sizes_get: Func,
    environ_get: Func,
    clock_res_get: Func,
    clock_time_get: Func,
    random_get: Func,
    proc_exit: Func,
    fd_advise: Func,
    fd_close: Func,
    fd_datasync: Func,
    fd_fdstat_get: Func,
    fd_fdstat_set_flags: Func,
    fd_filestat_get: Func,
    fd_filestat_set_size: Func,
    fd_filestat_set_times: Func,
    fd_pread: Func,
    fd_prestat_get: Func,
    fd_prestat_dir_name: Func,
    fd_pwrite: Func,
    fd_read: Func,
    fd_sync: Func,
    fd_write: Func,
    path_create_directory: Func,
    path_filestat_get: Func,
    path_filestat_set_times: Func,
    path_link: Func,
    path_open: Func,
    path_readlink: Func,
    path_remove_directory: Func,
    path_rename: Func,
    path_symlink: Func,
    path_unlink_file: Func,
    poll_oneoff: Func,
}

/// Per-component-instance / per-Store `wasi:random/insecure*` state, lazily seeded from that
/// Store's own [`WasiHostCtx`] random source so independent Stores sharing one linker never share
/// seeds or PRNG streams.
struct InsecureRandomState {
    prng_state: AtomicU64,
    seeded: Mutex<Option<(u64, u64)>>,
}

impl InsecureRandomState {
    fn new() -> Self {
        Self {
            prng_state: AtomicU64::new(0),
            seeded: Mutex::new(None),
        }
    }
}

struct BridgeCacheEntry {
    resources: Weak<Mutex<ResourceTable>>,
    handles: BridgeHandles,
    insecure_random: Arc<InsecureRandomState>,
}

struct BridgeFactory<T> {
    p1_linker: CoreLinker<T>,
    get_ctx: GetWasiCtx<T>,
    cache: Mutex<Vec<BridgeCacheEntry>>,
}

impl<T: 'static> BridgeFactory<T> {
    fn new(p1_linker: CoreLinker<T>, get_ctx: GetWasiCtx<T>) -> Self {
        Self {
            p1_linker,
            get_ctx,
            cache: Mutex::new(Vec::new()),
        }
    }

    fn entry_for(
        &self,
        store: &mut StoreContextMut<'_, T>,
        resources: &Arc<Mutex<ResourceTable>>,
    ) -> Result<(BridgeHandles, Arc<InsecureRandomState>)> {
        let target_ptr = Arc::as_ptr(resources);
        if let Ok(mut guard) = self.cache.lock() {
            guard.retain(|e| e.resources.strong_count() > 0);
            if let Some(e) = guard.iter().find(|e| e.resources.as_ptr() == target_ptr) {
                return Ok((e.handles, Arc::clone(&e.insecure_random)));
            }
        }
        let handles = BridgeHandles::create(&self.p1_linker, store)?;
        let insecure_random = Arc::new(InsecureRandomState::new());
        if let Ok(mut guard) = self.cache.lock() {
            guard.retain(|e| e.resources.strong_count() > 0);
            if let Some(e) = guard.iter().find(|e| e.resources.as_ptr() == target_ptr) {
                return Ok((e.handles, Arc::clone(&e.insecure_random)));
            }
            guard.push(BridgeCacheEntry {
                resources: Arc::downgrade(resources),
                handles,
                insecure_random: Arc::clone(&insecure_random),
            });
        }
        Ok((handles, insecure_random))
    }

    fn handles_for(
        &self,
        store: &mut StoreContextMut<'_, T>,
        resources: &Arc<Mutex<ResourceTable>>,
    ) -> Result<BridgeHandles> {
        self.entry_for(store, resources).map(|(h, _)| h)
    }
}

#[derive(Clone, Copy, Debug)]
struct FdStatInfo {
    filetype: u8,
    flags: u16,
    rights_base: u64,
}

#[derive(Clone, Copy, Debug)]
struct FileStatInfo {
    dev: u64,
    ino: u64,
    filetype: u8,
    nlink: u64,
    size: u64,
    atim: u64,
    mtim: u64,
    ctim: u64,
}

impl BridgeHandles {
    fn create<T: 'static>(
        p1_linker: &CoreLinker<T>,
        store: &mut StoreContextMut<'_, T>,
    ) -> Result<Self> {
        let mem = Memory::new(
            &mut *store,
            MemoryType::new(INITIAL_SCRATCH_PAGES, Some(MAX_SCRATCH_PAGES)),
        )?;
        let get_fn = |store: &mut StoreContextMut<'_, T>, name: &str| -> Result<Func> {
            match p1_linker.get(&mut *store, WASI_SNAPSHOT_PREVIEW1, name)? {
                Extern::Func(f) => Ok(f),
                _ => Err(component_err(ComponentError::link(format!(
                    "WASI P1 export '{name}' is not a function"
                )))),
            }
        };

        Ok(Self {
            args_sizes_get: get_fn(store, "args_sizes_get")?,
            args_get: get_fn(store, "args_get")?,
            environ_sizes_get: get_fn(store, "environ_sizes_get")?,
            environ_get: get_fn(store, "environ_get")?,
            clock_res_get: get_fn(store, "clock_res_get")?,
            clock_time_get: get_fn(store, "clock_time_get")?,
            random_get: get_fn(store, "random_get")?,
            proc_exit: get_fn(store, "proc_exit")?,
            fd_advise: get_fn(store, "fd_advise")?,
            fd_close: get_fn(store, "fd_close")?,
            fd_datasync: get_fn(store, "fd_datasync")?,
            fd_fdstat_get: get_fn(store, "fd_fdstat_get")?,
            fd_fdstat_set_flags: get_fn(store, "fd_fdstat_set_flags")?,
            fd_filestat_get: get_fn(store, "fd_filestat_get")?,
            fd_filestat_set_size: get_fn(store, "fd_filestat_set_size")?,
            fd_filestat_set_times: get_fn(store, "fd_filestat_set_times")?,
            fd_pread: get_fn(store, "fd_pread")?,
            fd_prestat_get: get_fn(store, "fd_prestat_get")?,
            fd_prestat_dir_name: get_fn(store, "fd_prestat_dir_name")?,
            fd_pwrite: get_fn(store, "fd_pwrite")?,
            fd_read: get_fn(store, "fd_read")?,
            fd_sync: get_fn(store, "fd_sync")?,
            fd_write: get_fn(store, "fd_write")?,
            path_create_directory: get_fn(store, "path_create_directory")?,
            path_filestat_get: get_fn(store, "path_filestat_get")?,
            path_filestat_set_times: get_fn(store, "path_filestat_set_times")?,
            path_link: get_fn(store, "path_link")?,
            path_open: get_fn(store, "path_open")?,
            path_readlink: get_fn(store, "path_readlink")?,
            path_remove_directory: get_fn(store, "path_remove_directory")?,
            path_rename: get_fn(store, "path_rename")?,
            path_symlink: get_fn(store, "path_symlink")?,
            path_unlink_file: get_fn(store, "path_unlink_file")?,
            poll_oneoff: get_fn(store, "poll_oneoff")?,
            mem,
        })
    }

    fn bind_scratch<T>(&self, store: &mut StoreContextMut<'_, T>, get_ctx: &GetWasiCtx<T>) {
        (get_ctx)(store.data_mut()).set_memory(self.mem);
    }

    fn ensure_scratch<T>(
        &self,
        store: &mut StoreContextMut<'_, T>,
        needed: usize,
    ) -> std::result::Result<(), Errno> {
        if needed > MAX_SCRATCH_BYTES {
            return Err(Errno::Overflow);
        }
        let cur = self.mem.data_size(&*store);
        if needed > cur {
            let cur_pages = (cur / 65_536) as u64;
            let want_pages = needed.div_ceil(65_536) as u64;
            if want_pages > cur_pages {
                self.mem
                    .grow(&mut *store, want_pages - cur_pages)
                    .map_err(|_| Errno::NoMem)?;
            }
        }
        Ok(())
    }

    fn call_errno<T>(
        &self,
        store: &mut StoreContextMut<'_, T>,
        get_ctx: &GetWasiCtx<T>,
        func: Func,
        args: &[Val],
    ) -> std::result::Result<(), Errno> {
        self.bind_scratch(store, get_ctx);
        let mut results = [Val::I32(0)];
        func.call(&mut *store, args, &mut results)
            .map_err(|_| Errno::Io)?;
        match results[0] {
            Val::I32(0) => Ok(()),
            Val::I32(code) => Err(errno_from_raw(code as u16)),
            _ => Err(Errno::Io),
        }
    }

    fn read_bytes<T>(
        &self,
        store: &StoreContextMut<'_, T>,
        off: u32,
        len: usize,
    ) -> std::result::Result<Vec<u8>, Errno> {
        let mut buf = vec![0u8; len];
        self.mem
            .read(store, off as usize, &mut buf)
            .map_err(|_| Errno::Io)?;
        Ok(buf)
    }

    fn write_bytes<T>(
        &self,
        store: &mut StoreContextMut<'_, T>,
        off: u32,
        data: &[u8],
    ) -> std::result::Result<(), Errno> {
        let end = (off as usize)
            .checked_add(data.len())
            .ok_or(Errno::Overflow)?;
        self.ensure_scratch(store, end)?;
        self.mem
            .write(&mut *store, off as usize, data)
            .map_err(|_| Errno::Io)
    }

    fn read_u32<T>(&self, store: &StoreContextMut<'_, T>, off: u32) -> u32 {
        let mut b = [0u8; 4];
        let _ = self.mem.read(store, off as usize, &mut b);
        u32::from_le_bytes(b)
    }

    fn read_u64<T>(&self, store: &StoreContextMut<'_, T>, off: u32) -> u64 {
        let mut b = [0u8; 8];
        let _ = self.mem.read(store, off as usize, &mut b);
        u64::from_le_bytes(b)
    }

    fn get_string_table<T>(
        &self,
        store: &mut StoreContextMut<'_, T>,
        get_ctx: &GetWasiCtx<T>,
        sizes_fn: Func,
        get_fn: Func,
    ) -> Result<Vec<String>> {
        self.call_errno(store, get_ctx, sizes_fn, &[Val::I32(0), Val::I32(4)])
            .map_err(|e| {
                component_err(ComponentError::canon(format!(
                    "WASI string table sizes failed: {e}"
                )))
            })?;
        let count = self.read_u32(store, 0) as usize;
        let buf_size = self.read_u32(store, 4) as usize;
        if count == 0 {
            return Ok(Vec::new());
        }
        let ptrs_off = 16usize;
        let ptrs_bytes = count.checked_mul(4).ok_or_else(|| {
            component_err(ComponentError::limit("WASI string table pointer overflow"))
        })?;
        let buf_off = ptrs_off.checked_add(ptrs_bytes).ok_or_else(|| {
            component_err(ComponentError::limit("WASI string table offset overflow"))
        })?;
        let end = buf_off.checked_add(buf_size).ok_or_else(|| {
            component_err(ComponentError::limit("WASI string table size overflow"))
        })?;
        self.ensure_scratch(store, end).map_err(|_| {
            component_err(ComponentError::limit(
                "WASI args/env payload exceeds bridge scratch buffer",
            ))
        })?;
        self.call_errno(
            store,
            get_ctx,
            get_fn,
            &[Val::I32(ptrs_off as i32), Val::I32(buf_off as i32)],
        )
        .map_err(|e| {
            component_err(ComponentError::canon(format!(
                "WASI string table get failed: {e}"
            )))
        })?;
        let raw_buf = self
            .read_bytes(store, buf_off as u32, buf_size)
            .map_err(|e| {
                component_err(ComponentError::canon(format!("scratch read failed: {e}")))
            })?;
        let mut out = Vec::with_capacity(count);
        for slice in raw_buf.split(|&b| b == 0).take(count) {
            out.push(String::from_utf8_lossy(slice).into_owned());
        }
        Ok(out)
    }

    fn get_arguments<T>(
        &self,
        store: &mut StoreContextMut<'_, T>,
        get_ctx: &GetWasiCtx<T>,
    ) -> Result<Vec<String>> {
        self.get_string_table(store, get_ctx, self.args_sizes_get, self.args_get)
    }

    fn get_environment<T>(
        &self,
        store: &mut StoreContextMut<'_, T>,
        get_ctx: &GetWasiCtx<T>,
    ) -> Result<Vec<(String, String)>> {
        let raw =
            self.get_string_table(store, get_ctx, self.environ_sizes_get, self.environ_get)?;
        Ok(raw
            .into_iter()
            .map(|entry| match entry.split_once('=') {
                Some((k, v)) => (k.to_owned(), v.to_owned()),
                None => (entry, String::new()),
            })
            .collect())
    }

    fn clock_time<T>(
        &self,
        store: &mut StoreContextMut<'_, T>,
        get_ctx: &GetWasiCtx<T>,
        clock_id: ClockId,
    ) -> Result<u64> {
        self.call_errno(
            store,
            get_ctx,
            self.clock_time_get,
            &[Val::I32(clock_id as i32), Val::I64(0), Val::I32(0)],
        )
        .map_err(|e| component_err(ComponentError::canon(format!("clock_time_get failed: {e}"))))?;
        Ok(self.read_u64(store, 0))
    }

    fn clock_res<T>(
        &self,
        store: &mut StoreContextMut<'_, T>,
        get_ctx: &GetWasiCtx<T>,
        clock_id: ClockId,
    ) -> Result<u64> {
        self.call_errno(
            store,
            get_ctx,
            self.clock_res_get,
            &[Val::I32(clock_id as i32), Val::I32(0)],
        )
        .map_err(|e| component_err(ComponentError::canon(format!("clock_res_get failed: {e}"))))?;
        Ok(self.read_u64(store, 0))
    }

    fn random_bytes<T>(
        &self,
        store: &mut StoreContextMut<'_, T>,
        get_ctx: &GetWasiCtx<T>,
        len: usize,
    ) -> Result<Vec<u8>> {
        if len > MAX_RANDOM_BYTES {
            return Err(component_err(ComponentError::limit(format!(
                "random byte request {len} exceeds cap {MAX_RANDOM_BYTES}"
            ))));
        }
        let mut out = Vec::with_capacity(len);
        let mut rem = len;
        while rem > 0 {
            let chunk = rem.min(IO_CHUNK_BYTES);
            self.call_errno(
                store,
                get_ctx,
                self.random_get,
                &[Val::I32(0), Val::I32(chunk as i32)],
            )
            .map_err(|e| component_err(ComponentError::canon(format!("random_get failed: {e}"))))?;
            let bytes = self.read_bytes(store, 0, chunk).map_err(|e| {
                component_err(ComponentError::canon(format!("random read failed: {e}")))
            })?;
            out.extend_from_slice(&bytes);
            rem -= chunk;
        }
        Ok(out)
    }

    fn proc_exit<T>(
        &self,
        store: &mut StoreContextMut<'_, T>,
        get_ctx: &GetWasiCtx<T>,
        code: i32,
    ) -> Error {
        self.bind_scratch(store, get_ctx);
        match self.proc_exit.call(&mut *store, &[Val::I32(code)], &mut []) {
            Err(err) => err,
            Ok(()) => component_err(ComponentError::canon(format!(
                "proc_exit({code}) returned unexpectedly"
            ))),
        }
    }

    fn fd_read<T>(
        &self,
        store: &mut StoreContextMut<'_, T>,
        get_ctx: &GetWasiCtx<T>,
        fd: u32,
        max_len: usize,
    ) -> std::result::Result<Vec<u8>, Errno> {
        let chunk = max_len.min(IO_CHUNK_BYTES) as u32;
        let data_off = 16u32;
        self.ensure_scratch(store, (data_off as usize) + (chunk as usize))?;
        let mut iov = [0u8; 8];
        iov[0..4].copy_from_slice(&data_off.to_le_bytes());
        iov[4..8].copy_from_slice(&chunk.to_le_bytes());
        self.write_bytes(store, 0, &iov)?;
        self.call_errno(
            store,
            get_ctx,
            self.fd_read,
            &[Val::I32(fd as i32), Val::I32(0), Val::I32(1), Val::I32(8)],
        )?;
        let nread = self.read_u32(store, 8) as usize;
        self.read_bytes(store, data_off, nread)
    }

    fn fd_pread<T>(
        &self,
        store: &mut StoreContextMut<'_, T>,
        get_ctx: &GetWasiCtx<T>,
        fd: u32,
        max_len: usize,
        offset: u64,
    ) -> std::result::Result<Vec<u8>, Errno> {
        let chunk = max_len.min(IO_CHUNK_BYTES) as u32;
        let data_off = 16u32;
        self.ensure_scratch(store, (data_off as usize) + (chunk as usize))?;
        let mut iov = [0u8; 8];
        iov[0..4].copy_from_slice(&data_off.to_le_bytes());
        iov[4..8].copy_from_slice(&chunk.to_le_bytes());
        self.write_bytes(store, 0, &iov)?;
        self.call_errno(
            store,
            get_ctx,
            self.fd_pread,
            &[
                Val::I32(fd as i32),
                Val::I32(0),
                Val::I32(1),
                Val::I64(offset as i64),
                Val::I32(8),
            ],
        )?;
        let nread = self.read_u32(store, 8) as usize;
        self.read_bytes(store, data_off, nread)
    }

    fn fd_write_all<T>(
        &self,
        store: &mut StoreContextMut<'_, T>,
        get_ctx: &GetWasiCtx<T>,
        fd: u32,
        mut data: &[u8],
    ) -> std::result::Result<usize, Errno> {
        let mut total = 0usize;
        while !data.is_empty() {
            let chunk = data.len().min(IO_CHUNK_BYTES);
            let data_off = 16u32;
            let mut iov = [0u8; 8];
            iov[0..4].copy_from_slice(&data_off.to_le_bytes());
            iov[4..8].copy_from_slice(&(chunk as u32).to_le_bytes());
            self.write_bytes(store, 0, &iov)?;
            self.write_bytes(store, data_off, &data[..chunk])?;
            self.call_errno(
                store,
                get_ctx,
                self.fd_write,
                &[Val::I32(fd as i32), Val::I32(0), Val::I32(1), Val::I32(8)],
            )?;
            let nwritten = self.read_u32(store, 8) as usize;
            total += nwritten;
            if nwritten == 0 {
                return Err(Errno::Io);
            }
            data = &data[nwritten..];
        }
        Ok(total)
    }

    /// Writes `data` using real atomic OS `O_APPEND` via `fd_fdstat_set_flags` + `fd_write`,
    /// restoring any previously active descriptor flags afterwards.
    fn fd_append_all<T>(
        &self,
        store: &mut StoreContextMut<'_, T>,
        get_ctx: &GetWasiCtx<T>,
        fd: u32,
        data: &[u8],
    ) -> std::result::Result<usize, Errno> {
        let stat = self.fd_fdstat_get(store, get_ctx, fd)?;
        let had_append = (stat.flags & fdflags::APPEND) != 0;
        if !had_append {
            self.fd_fdstat_set_flags(store, get_ctx, fd, stat.flags | fdflags::APPEND)?;
        }
        let write_res = self.fd_write_all(store, get_ctx, fd, data);
        if !had_append {
            let _ = self.fd_fdstat_set_flags(store, get_ctx, fd, stat.flags);
        }
        write_res
    }

    fn fd_pwrite_all<T>(
        &self,
        store: &mut StoreContextMut<'_, T>,
        get_ctx: &GetWasiCtx<T>,
        fd: u32,
        mut data: &[u8],
        mut offset: u64,
    ) -> std::result::Result<usize, Errno> {
        let mut total = 0usize;
        while !data.is_empty() {
            let chunk = data.len().min(IO_CHUNK_BYTES);
            let data_off = 16u32;
            let mut iov = [0u8; 8];
            iov[0..4].copy_from_slice(&data_off.to_le_bytes());
            iov[4..8].copy_from_slice(&(chunk as u32).to_le_bytes());
            self.write_bytes(store, 0, &iov)?;
            self.write_bytes(store, data_off, &data[..chunk])?;
            self.call_errno(
                store,
                get_ctx,
                self.fd_pwrite,
                &[
                    Val::I32(fd as i32),
                    Val::I32(0),
                    Val::I32(1),
                    Val::I64(offset as i64),
                    Val::I32(8),
                ],
            )?;
            let nwritten = self.read_u32(store, 8) as usize;
            total += nwritten;
            offset = offset.saturating_add(nwritten as u64);
            if nwritten == 0 {
                return Err(Errno::Io);
            }
            data = &data[nwritten..];
        }
        Ok(total)
    }

    fn fd_advise<T>(
        &self,
        store: &mut StoreContextMut<'_, T>,
        get_ctx: &GetWasiCtx<T>,
        fd: u32,
        offset: u64,
        len: u64,
        advice: u32,
    ) -> std::result::Result<(), Errno> {
        self.call_errno(
            store,
            get_ctx,
            self.fd_advise,
            &[
                Val::I32(fd as i32),
                Val::I64(offset as i64),
                Val::I64(len as i64),
                Val::I32(advice as i32),
            ],
        )
    }

    fn fd_close<T>(
        &self,
        store: &mut StoreContextMut<'_, T>,
        get_ctx: &GetWasiCtx<T>,
        fd: u32,
    ) -> std::result::Result<(), Errno> {
        self.call_errno(store, get_ctx, self.fd_close, &[Val::I32(fd as i32)])
    }

    fn fd_sync<T>(
        &self,
        store: &mut StoreContextMut<'_, T>,
        get_ctx: &GetWasiCtx<T>,
        fd: u32,
    ) -> std::result::Result<(), Errno> {
        self.call_errno(store, get_ctx, self.fd_sync, &[Val::I32(fd as i32)])
    }

    fn fd_datasync<T>(
        &self,
        store: &mut StoreContextMut<'_, T>,
        get_ctx: &GetWasiCtx<T>,
        fd: u32,
    ) -> std::result::Result<(), Errno> {
        self.call_errno(store, get_ctx, self.fd_datasync, &[Val::I32(fd as i32)])
    }

    fn fd_fdstat_get<T>(
        &self,
        store: &mut StoreContextMut<'_, T>,
        get_ctx: &GetWasiCtx<T>,
        fd: u32,
    ) -> std::result::Result<FdStatInfo, Errno> {
        self.call_errno(
            store,
            get_ctx,
            self.fd_fdstat_get,
            &[Val::I32(fd as i32), Val::I32(0)],
        )?;
        let raw = self.read_bytes(store, 0, 24)?;
        Ok(FdStatInfo {
            filetype: raw[0],
            flags: u16::from_le_bytes([raw[2], raw[3]]),
            rights_base: u64::from_le_bytes(raw[8..16].try_into().unwrap()),
        })
    }

    fn fd_fdstat_set_flags<T>(
        &self,
        store: &mut StoreContextMut<'_, T>,
        get_ctx: &GetWasiCtx<T>,
        fd: u32,
        flags: u16,
    ) -> std::result::Result<(), Errno> {
        self.call_errno(
            store,
            get_ctx,
            self.fd_fdstat_set_flags,
            &[Val::I32(fd as i32), Val::I32(i32::from(flags))],
        )
    }

    fn fd_filestat_get<T>(
        &self,
        store: &mut StoreContextMut<'_, T>,
        get_ctx: &GetWasiCtx<T>,
        fd: u32,
    ) -> std::result::Result<FileStatInfo, Errno> {
        self.call_errno(
            store,
            get_ctx,
            self.fd_filestat_get,
            &[Val::I32(fd as i32), Val::I32(0)],
        )?;
        self.read_filestat(store, 0)
    }

    fn read_filestat<T>(
        &self,
        store: &StoreContextMut<'_, T>,
        off: u32,
    ) -> std::result::Result<FileStatInfo, Errno> {
        let raw = self.read_bytes(store, off, 64)?;
        Ok(FileStatInfo {
            dev: u64::from_le_bytes(raw[0..8].try_into().unwrap()),
            ino: u64::from_le_bytes(raw[8..16].try_into().unwrap()),
            filetype: raw[16],
            nlink: u64::from_le_bytes(raw[24..32].try_into().unwrap()),
            size: u64::from_le_bytes(raw[32..40].try_into().unwrap()),
            atim: u64::from_le_bytes(raw[40..48].try_into().unwrap()),
            mtim: u64::from_le_bytes(raw[48..56].try_into().unwrap()),
            ctim: u64::from_le_bytes(raw[56..64].try_into().unwrap()),
        })
    }

    fn fd_filestat_set_size<T>(
        &self,
        store: &mut StoreContextMut<'_, T>,
        get_ctx: &GetWasiCtx<T>,
        fd: u32,
        size: u64,
    ) -> std::result::Result<(), Errno> {
        self.call_errno(
            store,
            get_ctx,
            self.fd_filestat_set_size,
            &[Val::I32(fd as i32), Val::I64(size as i64)],
        )
    }

    fn fd_filestat_set_times<T>(
        &self,
        store: &mut StoreContextMut<'_, T>,
        get_ctx: &GetWasiCtx<T>,
        fd: u32,
        atim: u64,
        mtim: u64,
        flags: u16,
    ) -> std::result::Result<(), Errno> {
        self.call_errno(
            store,
            get_ctx,
            self.fd_filestat_set_times,
            &[
                Val::I32(fd as i32),
                Val::I64(atim as i64),
                Val::I64(mtim as i64),
                Val::I32(i32::from(flags)),
            ],
        )
    }

    fn preopens<T>(
        &self,
        store: &mut StoreContextMut<'_, T>,
        get_ctx: &GetWasiCtx<T>,
    ) -> Vec<(u32, String)> {
        let mut out = Vec::new();
        for fd in 3u32..4096 {
            if self
                .call_errno(
                    store,
                    get_ctx,
                    self.fd_prestat_get,
                    &[Val::I32(fd as i32), Val::I32(0)],
                )
                .is_err()
            {
                break;
            }
            let tag = self.read_bytes(store, 0, 1).map(|b| b[0]).unwrap_or(1);
            if tag != 0 {
                continue;
            }
            let name_len = self.read_u32(store, 4) as usize;
            if self
                .ensure_scratch(store, name_len.saturating_add(16))
                .is_err()
            {
                continue;
            }
            if self
                .call_errno(
                    store,
                    get_ctx,
                    self.fd_prestat_dir_name,
                    &[Val::I32(fd as i32), Val::I32(16), Val::I32(name_len as i32)],
                )
                .is_ok()
                && let Ok(bytes) = self.read_bytes(store, 16, name_len)
            {
                out.push((fd, String::from_utf8_lossy(&bytes).into_owned()));
            }
        }
        out
    }

    fn write_path<T>(
        &self,
        store: &mut StoreContextMut<'_, T>,
        off: u32,
        path: &str,
    ) -> std::result::Result<(u32, u32), Errno> {
        let bytes = path.as_bytes();
        let end = (off as usize)
            .checked_add(bytes.len())
            .ok_or(Errno::NameTooLong)?;
        self.ensure_scratch(store, end)
            .map_err(|_| Errno::NameTooLong)?;
        self.write_bytes(store, off, bytes)?;
        Ok((off, bytes.len() as u32))
    }

    #[allow(clippy::too_many_arguments)]
    fn path_open<T>(
        &self,
        store: &mut StoreContextMut<'_, T>,
        get_ctx: &GetWasiCtx<T>,
        dir_fd: u32,
        dirflags: u32,
        path: &str,
        open_flags: u32,
        rights_base: u64,
        rights_inh: u64,
        fd_flags: u32,
    ) -> std::result::Result<u32, Errno> {
        let (p_ptr, p_len) = self.write_path(store, 16, path)?;
        self.call_errno(
            store,
            get_ctx,
            self.path_open,
            &[
                Val::I32(dir_fd as i32),
                Val::I32(dirflags as i32),
                Val::I32(p_ptr as i32),
                Val::I32(p_len as i32),
                Val::I32(open_flags as i32),
                Val::I64(rights_base as i64),
                Val::I64(rights_inh as i64),
                Val::I32(fd_flags as i32),
                Val::I32(0),
            ],
        )?;
        Ok(self.read_u32(store, 0))
    }

    fn path_filestat_get<T>(
        &self,
        store: &mut StoreContextMut<'_, T>,
        get_ctx: &GetWasiCtx<T>,
        dir_fd: u32,
        flags: u32,
        path: &str,
    ) -> std::result::Result<FileStatInfo, Errno> {
        let (p_ptr, p_len) = self.write_path(store, 128, path)?;
        self.call_errno(
            store,
            get_ctx,
            self.path_filestat_get,
            &[
                Val::I32(dir_fd as i32),
                Val::I32(flags as i32),
                Val::I32(p_ptr as i32),
                Val::I32(p_len as i32),
                Val::I32(0),
            ],
        )?;
        self.read_filestat(store, 0)
    }

    fn path_create_directory<T>(
        &self,
        store: &mut StoreContextMut<'_, T>,
        get_ctx: &GetWasiCtx<T>,
        dir_fd: u32,
        path: &str,
    ) -> std::result::Result<(), Errno> {
        let (p_ptr, p_len) = self.write_path(store, 16, path)?;
        self.call_errno(
            store,
            get_ctx,
            self.path_create_directory,
            &[
                Val::I32(dir_fd as i32),
                Val::I32(p_ptr as i32),
                Val::I32(p_len as i32),
            ],
        )
    }

    fn path_unlink_file<T>(
        &self,
        store: &mut StoreContextMut<'_, T>,
        get_ctx: &GetWasiCtx<T>,
        dir_fd: u32,
        path: &str,
    ) -> std::result::Result<(), Errno> {
        let (p_ptr, p_len) = self.write_path(store, 16, path)?;
        self.call_errno(
            store,
            get_ctx,
            self.path_unlink_file,
            &[
                Val::I32(dir_fd as i32),
                Val::I32(p_ptr as i32),
                Val::I32(p_len as i32),
            ],
        )
    }

    fn path_remove_directory<T>(
        &self,
        store: &mut StoreContextMut<'_, T>,
        get_ctx: &GetWasiCtx<T>,
        dir_fd: u32,
        path: &str,
    ) -> std::result::Result<(), Errno> {
        let (p_ptr, p_len) = self.write_path(store, 16, path)?;
        self.call_errno(
            store,
            get_ctx,
            self.path_remove_directory,
            &[
                Val::I32(dir_fd as i32),
                Val::I32(p_ptr as i32),
                Val::I32(p_len as i32),
            ],
        )
    }

    fn path_rename<T>(
        &self,
        store: &mut StoreContextMut<'_, T>,
        get_ctx: &GetWasiCtx<T>,
        old_fd: u32,
        old_path: &str,
        new_fd: u32,
        new_path: &str,
    ) -> std::result::Result<(), Errno> {
        let (op, ol) = self.write_path(store, 16, old_path)?;
        let next_off = op
            .checked_add(ol)
            .and_then(|v| v.checked_add(16))
            .ok_or(Errno::NameTooLong)?;
        let (np, nl) = self.write_path(store, next_off, new_path)?;
        self.call_errno(
            store,
            get_ctx,
            self.path_rename,
            &[
                Val::I32(old_fd as i32),
                Val::I32(op as i32),
                Val::I32(ol as i32),
                Val::I32(new_fd as i32),
                Val::I32(np as i32),
                Val::I32(nl as i32),
            ],
        )
    }

    fn path_readlink<T>(
        &self,
        store: &mut StoreContextMut<'_, T>,
        get_ctx: &GetWasiCtx<T>,
        dir_fd: u32,
        path: &str,
    ) -> std::result::Result<String, Errno> {
        let (p_ptr, p_len) = self.write_path(store, 16, path)?;
        let buf_ptr = 65_536u32;
        let buf_len = 65_536u32;
        self.ensure_scratch(store, (buf_ptr as usize) + (buf_len as usize))?;
        self.call_errno(
            store,
            get_ctx,
            self.path_readlink,
            &[
                Val::I32(dir_fd as i32),
                Val::I32(p_ptr as i32),
                Val::I32(p_len as i32),
                Val::I32(buf_ptr as i32),
                Val::I32(buf_len as i32),
                Val::I32(0),
            ],
        )?;
        let used = self.read_u32(store, 0) as usize;
        let raw = self.read_bytes(store, buf_ptr, used)?;
        String::from_utf8(raw).map_err(|_| Errno::Ilseq)
    }

    #[allow(clippy::too_many_arguments)]
    fn path_filestat_set_times<T>(
        &self,
        store: &mut StoreContextMut<'_, T>,
        get_ctx: &GetWasiCtx<T>,
        dir_fd: u32,
        flags: u32,
        path: &str,
        atim: u64,
        mtim: u64,
        fst_flags: u16,
    ) -> std::result::Result<(), Errno> {
        let (p_ptr, p_len) = self.write_path(store, 16, path)?;
        self.call_errno(
            store,
            get_ctx,
            self.path_filestat_set_times,
            &[
                Val::I32(dir_fd as i32),
                Val::I32(flags as i32),
                Val::I32(p_ptr as i32),
                Val::I32(p_len as i32),
                Val::I64(atim as i64),
                Val::I64(mtim as i64),
                Val::I32(i32::from(fst_flags)),
            ],
        )
    }

    #[allow(clippy::too_many_arguments)]
    fn path_link<T>(
        &self,
        store: &mut StoreContextMut<'_, T>,
        get_ctx: &GetWasiCtx<T>,
        old_fd: u32,
        old_flags: u32,
        old_path: &str,
        new_fd: u32,
        new_path: &str,
    ) -> std::result::Result<(), Errno> {
        let (op, ol) = self.write_path(store, 16, old_path)?;
        let next_off = op
            .checked_add(ol)
            .and_then(|v| v.checked_add(16))
            .ok_or(Errno::NameTooLong)?;
        let (np, nl) = self.write_path(store, next_off, new_path)?;
        self.call_errno(
            store,
            get_ctx,
            self.path_link,
            &[
                Val::I32(old_fd as i32),
                Val::I32(old_flags as i32),
                Val::I32(op as i32),
                Val::I32(ol as i32),
                Val::I32(new_fd as i32),
                Val::I32(np as i32),
                Val::I32(nl as i32),
            ],
        )
    }

    fn path_symlink<T>(
        &self,
        store: &mut StoreContextMut<'_, T>,
        get_ctx: &GetWasiCtx<T>,
        old_path: &str,
        dir_fd: u32,
        new_path: &str,
    ) -> std::result::Result<(), Errno> {
        let (op, ol) = self.write_path(store, 16, old_path)?;
        let next_off = op
            .checked_add(ol)
            .and_then(|v| v.checked_add(16))
            .ok_or(Errno::NameTooLong)?;
        let (np, nl) = self.write_path(store, next_off, new_path)?;
        self.call_errno(
            store,
            get_ctx,
            self.path_symlink,
            &[
                Val::I32(op as i32),
                Val::I32(ol as i32),
                Val::I32(dir_fd as i32),
                Val::I32(np as i32),
                Val::I32(nl as i32),
            ],
        )
    }

    /// Non-blocking readiness and byte-budget query for a file descriptor using `poll_oneoff`
    /// paired with a zero-timeout clock subscription so real Unix `poll(2)`/`FIONREAD` never blocks.
    fn poll_fd_info<T>(
        &self,
        store: &mut StoreContextMut<'_, T>,
        get_ctx: &GetWasiCtx<T>,
        fd: u32,
        write: bool,
    ) -> FdPollInfo {
        let mut subs = [0u8; 96];
        // Sub 0 (userdata = 1): FD readiness
        subs[0..8].copy_from_slice(&1u64.to_le_bytes());
        subs[8] = if write {
            poll::EVENTTYPE_FD_WRITE
        } else {
            poll::EVENTTYPE_FD_READ
        };
        subs[16..20].copy_from_slice(&fd.to_le_bytes());
        // Sub 1 (userdata = 2): immediate 0-ns relative clock so poll(2) uses timeout 0
        subs[48..56].copy_from_slice(&2u64.to_le_bytes());
        subs[56] = poll::EVENTTYPE_CLOCK;
        subs[64..68].copy_from_slice(&(ClockId::Monotonic as u32).to_le_bytes());

        if self.write_bytes(store, 0, &subs).is_err() {
            return FdPollInfo::Ready {
                nbytes: 0,
                hangup: false,
                error: Errno::Io,
            };
        }
        if let Err(err) = self.call_errno(
            store,
            get_ctx,
            self.poll_oneoff,
            &[Val::I32(0), Val::I32(128), Val::I32(2), Val::I32(256)],
        ) {
            return FdPollInfo::Ready {
                nbytes: 0,
                hangup: false,
                error: err,
            };
        }
        let nevents = (self.read_u32(store, 256) as usize).min(2);
        let Ok(raw) = self.read_bytes(store, 128, nevents * 32) else {
            return FdPollInfo::Ready {
                nbytes: 0,
                hangup: false,
                error: Errno::Io,
            };
        };
        for i in 0..nevents {
            let base = i * 32;
            let ud = u64::from_le_bytes(raw[base..base + 8].try_into().unwrap());
            if ud == 1 {
                let error = errno_from_raw(u16::from_le_bytes(
                    raw[base + 8..base + 10].try_into().unwrap(),
                ));
                let nbytes = u64::from_le_bytes(raw[base + 16..base + 24].try_into().unwrap());
                let flags = u16::from_le_bytes(raw[base + 24..base + 26].try_into().unwrap());
                let hangup = (flags & poll::EVENTRWFLAGS_FD_READWRITE_HANGUP) != 0;
                return FdPollInfo::Ready {
                    nbytes,
                    hangup,
                    error,
                };
            }
        }
        FdPollInfo::NotReady
    }

    fn poll_fd_ready<T>(
        &self,
        store: &mut StoreContextMut<'_, T>,
        get_ctx: &GetWasiCtx<T>,
        fd: u32,
        write: bool,
    ) -> bool {
        !matches!(
            self.poll_fd_info(store, get_ctx, fd, write),
            FdPollInfo::NotReady
        )
    }

    fn pollable_is_ready<T>(
        &self,
        store: &mut StoreContextMut<'_, T>,
        get_ctx: &GetWasiCtx<T>,
        spec: &WasiPollable,
    ) -> Result<bool> {
        match spec {
            WasiPollable::Immediate => Ok(true),
            WasiPollable::MonotonicDeadline { when_ns } => {
                let now = self.clock_time(store, get_ctx, ClockId::Monotonic)?;
                Ok(now >= *when_ns)
            }
            WasiPollable::FdRead { fd, .. } => Ok(self.poll_fd_ready(store, get_ctx, *fd, false)),
            WasiPollable::FdWrite { fd, .. } => Ok(self.poll_fd_ready(store, get_ctx, *fd, true)),
            WasiPollable::TcpSocket(arc) => {
                Ok(arc.lock().unwrap_or_else(|e| e.into_inner()).is_ready())
            }
            WasiPollable::TcpRead(stream) => Ok(stream.is_read_ready()),
            WasiPollable::TcpWrite(stream) => Ok(stream.is_write_ready()),
            WasiPollable::UdpIncoming { socket, generation } => Ok(socket
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .is_incoming_ready(*generation)),
            WasiPollable::ResolveStream(state) => Ok(state.is_ready()),
            WasiPollable::HttpFuture(state) => Ok(state.is_ready()),
        }
    }

    fn poll_block_single<T>(
        &self,
        store: &mut StoreContextMut<'_, T>,
        get_ctx: &GetWasiCtx<T>,
        pollable: &WasiPollable,
    ) -> std::result::Result<(), Errno> {
        let mut sub = [0u8; 48];
        match pollable {
            WasiPollable::Immediate => return Ok(()),
            WasiPollable::MonotonicDeadline { when_ns } => {
                sub[8] = poll::EVENTTYPE_CLOCK;
                sub[16..20].copy_from_slice(&(ClockId::Monotonic as u32).to_le_bytes());
                sub[24..32].copy_from_slice(&when_ns.to_le_bytes());
                sub[40..42].copy_from_slice(&poll::SUBCLOCKFLAGS_ABSTIME.to_le_bytes());
            }
            WasiPollable::FdRead { fd, .. } => {
                sub[8] = poll::EVENTTYPE_FD_READ;
                sub[16..20].copy_from_slice(&fd.to_le_bytes());
            }
            WasiPollable::FdWrite { fd, .. } => {
                sub[8] = poll::EVENTTYPE_FD_WRITE;
                sub[16..20].copy_from_slice(&fd.to_le_bytes());
            }
            WasiPollable::HttpFuture(state) => {
                state.wait_blocking();
                return Ok(());
            }
            WasiPollable::ResolveStream(state) => {
                state.wait_blocking();
                return Ok(());
            }
            WasiPollable::TcpSocket(arc) => {
                let pending = arc
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .pending_connect();
                if let Some(p) = pending {
                    p.wait_blocking();
                    return Ok(());
                }
                let reactor = OsReactor::new().map_err(|e| io_err_to_errno(&e))?;
                let token = ReactorToken(1);
                let mut registered = false;
                let mut events = Vec::with_capacity(4);
                let mut res = Ok(());
                loop {
                    {
                        let mut guard = arc.lock().unwrap_or_else(|e| e.into_inner());
                        if guard.is_ready() {
                            break;
                        }
                        if let Some(p) = guard.pending_connect() {
                            drop(guard);
                            if registered {
                                let _ = reactor.deregister_token(token);
                            }
                            p.wait_blocking();
                            return Ok(());
                        }
                        if !registered {
                            match guard.register_in_reactor(&reactor, token) {
                                Ok(true) => registered = true,
                                Ok(false) => {
                                    if guard.is_ready() {
                                        break;
                                    }
                                    res = Err(Errno::Io);
                                    break;
                                }
                                Err(err) => {
                                    if guard.is_ready() {
                                        break;
                                    }
                                    res = Err(io_err_to_errno(&err));
                                    break;
                                }
                            }
                        }
                    }
                    if let Err(err) = reactor.poll(&mut events, Some(Duration::from_millis(50))) {
                        let ready = arc.lock().unwrap_or_else(|e| e.into_inner()).is_ready();
                        if !ready {
                            res = Err(io_err_to_errno(&err));
                        }
                        break;
                    }
                }
                if registered {
                    let _ = reactor.deregister_token(token);
                }
                return res;
            }
            WasiPollable::TcpRead(stream) => {
                if stream.is_read_ready() {
                    return Ok(());
                }
                let reactor = OsReactor::new().map_err(|e| io_err_to_errno(&e))?;
                return poll_block_tcp_read_with_reactor(stream, &reactor);
            }
            WasiPollable::TcpWrite(stream) => {
                if stream.is_write_ready() {
                    return Ok(());
                }
                let reactor = OsReactor::new().map_err(|e| io_err_to_errno(&e))?;
                let token = ReactorToken(1);
                let mut registered = false;
                let mut events = Vec::with_capacity(4);
                let mut res = Ok(());
                while !stream.is_write_ready() {
                    if !registered {
                        match stream.register_in_reactor(&reactor, token, ReactorInterest::WRITABLE)
                        {
                            Ok(()) => registered = true,
                            Err(err) => {
                                if !stream.is_write_ready() {
                                    res = Err(io_err_to_errno(&err));
                                }
                                break;
                            }
                        }
                        if stream.is_write_ready() {
                            break;
                        }
                    }
                    if let Err(err) = reactor.poll(&mut events, Some(Duration::from_millis(50))) {
                        if !stream.is_write_ready() {
                            res = Err(io_err_to_errno(&err));
                        }
                        break;
                    }
                }
                if registered {
                    let _ = reactor.deregister_token(token);
                }
                return res;
            }
            WasiPollable::UdpIncoming { socket, generation } => {
                let reactor = OsReactor::new().map_err(|e| io_err_to_errno(&e))?;
                let token = ReactorToken(1);
                let mut registered = false;
                let mut events = Vec::with_capacity(4);
                let mut res = Ok(());
                loop {
                    {
                        let guard = socket.lock().unwrap_or_else(|e| e.into_inner());
                        if guard.is_incoming_ready(*generation) {
                            break;
                        }
                        if !registered {
                            match guard.register_in_reactor(*generation, &reactor, token) {
                                Ok(true) => registered = true,
                                Ok(false) => {
                                    if guard.is_incoming_ready(*generation) {
                                        break;
                                    }
                                    res = Err(Errno::Io);
                                    break;
                                }
                                Err(err) => {
                                    if guard.is_incoming_ready(*generation) {
                                        break;
                                    }
                                    res = Err(io_err_to_errno(&err));
                                    break;
                                }
                            }
                        }
                    }
                    if let Err(err) = reactor.poll(&mut events, Some(Duration::from_millis(50))) {
                        let ready = socket
                            .lock()
                            .unwrap_or_else(|e| e.into_inner())
                            .is_incoming_ready(*generation);
                        if !ready {
                            res = Err(io_err_to_errno(&err));
                        }
                        break;
                    }
                }
                if registered {
                    let _ = reactor.deregister_token(token);
                }
                return res;
            }
        }
        self.write_bytes(store, 0, &sub)?;
        self.call_errno(
            store,
            get_ctx,
            self.poll_oneoff,
            &[Val::I32(0), Val::I32(64), Val::I32(1), Val::I32(128)],
        )
    }

    /// Multiplexes arbitrary combinations of immediate pollables, monotonic deadlines, OS file
    /// descriptors, nonblocking sockets, and outbound HTTP futures.
    fn poll_many<T>(
        &self,
        store: &mut StoreContextMut<'_, T>,
        get_ctx: &GetWasiCtx<T>,
        specs: &[WasiPollable],
    ) -> Result<Vec<u32>> {
        if specs.len() > MAX_POLL_SUBSCRIPTIONS {
            return Err(component_err(ComponentError::limit(format!(
                "poll list length {} exceeds limit {MAX_POLL_SUBSCRIPTIONS}",
                specs.len()
            ))));
        }

        let all_p1 = specs.iter().all(|s| {
            matches!(
                s,
                WasiPollable::Immediate
                    | WasiPollable::MonotonicDeadline { .. }
                    | WasiPollable::FdRead { .. }
                    | WasiPollable::FdWrite { .. }
            )
        });
        if !all_p1 {
            struct LocalReactorWaker(ReactorWaker);
            impl Wake for LocalReactorWaker {
                fn wake(self: Arc<Self>) {
                    let _ = self.0.wake();
                }
                fn wake_by_ref(self: &Arc<Self>) {
                    let _ = self.0.wake();
                }
            }

            let reactor = OsReactor::new().map_err(|e| {
                component_err(ComponentError::canon(format!(
                    "failed to create OS reactor for poll: {e}"
                )))
            })?;
            let waker = Waker::from(Arc::new(LocalReactorWaker(reactor.waker())));
            let mut events = Vec::with_capacity(specs.len().clamp(4, 64));
            let mut monotonic_probe: Option<(u64, Instant)> = None;
            loop {
                let ready =
                    ready_indices(specs, |spec| self.pollable_is_ready(store, get_ctx, spec))?;
                if !ready.is_empty() {
                    return Ok(ready);
                }
                if specs.len() == 1 {
                    if let Err(errno) = self.poll_block_single(store, get_ctx, &specs[0])
                        && !self.pollable_is_ready(store, get_ctx, &specs[0])?
                    {
                        return Err(component_err(ComponentError::canon(format!(
                            "poll failed: {errno}"
                        ))));
                    }
                    continue;
                }

                enum DedupSocket<'a> {
                    TcpStream(&'a Arc<SharedTcpStream>),
                    TcpListener(&'a Arc<Mutex<TcpSocketState>>),
                    UdpSocket {
                        socket: &'a Arc<Mutex<UdpSocketState>>,
                        generation: u64,
                    },
                }

                struct DedupReg<'a> {
                    socket: DedupSocket<'a>,
                    interest: ReactorInterest,
                    indices: Vec<usize>,
                }

                let mut dedup: HashMap<IoHandleKey, DedupReg<'_>> = HashMap::new();
                let mut dedup_order: Vec<IoHandleKey> = Vec::new();
                let mut has_untracked_fd = false;

                for (idx, spec) in specs.iter().enumerate() {
                    match spec {
                        WasiPollable::Immediate => {
                            waker.wake_by_ref();
                        }
                        WasiPollable::MonotonicDeadline { .. } => {}
                        WasiPollable::FdRead { .. } | WasiPollable::FdWrite { .. } => {
                            has_untracked_fd = true;
                        }
                        WasiPollable::HttpFuture(state) => state.register_waker(&waker),
                        WasiPollable::ResolveStream(state) => state.register_waker(&waker),
                        WasiPollable::TcpSocket(arc) => {
                            let guard = arc.lock().unwrap_or_else(|e| e.into_inner());
                            if let Some(p) = guard.pending_connect() {
                                drop(guard);
                                p.register_waker(&waker);
                            } else if let Some(key) = guard.listener_handle_key() {
                                drop(guard);
                                match dedup.get_mut(&key) {
                                    Some(reg) => {
                                        reg.interest |= ReactorInterest::READABLE;
                                        reg.indices.push(idx);
                                    }
                                    None => {
                                        dedup_order.push(key);
                                        dedup.insert(
                                            key,
                                            DedupReg {
                                                socket: DedupSocket::TcpListener(arc),
                                                interest: ReactorInterest::READABLE,
                                                indices: vec![idx],
                                            },
                                        );
                                    }
                                }
                            } else {
                                drop(guard);
                                waker.wake_by_ref();
                            }
                        }
                        WasiPollable::TcpRead(stream) => {
                            let key = stream.handle_key().map_err(|e| {
                                component_err(ComponentError::canon(format!(
                                    "failed to inspect TCP stream handle for poll: {e}"
                                )))
                            })?;
                            match dedup.get_mut(&key) {
                                Some(reg) => {
                                    reg.interest |= ReactorInterest::READABLE;
                                    reg.indices.push(idx);
                                }
                                None => {
                                    dedup_order.push(key);
                                    dedup.insert(
                                        key,
                                        DedupReg {
                                            socket: DedupSocket::TcpStream(stream),
                                            interest: ReactorInterest::READABLE,
                                            indices: vec![idx],
                                        },
                                    );
                                }
                            }
                        }
                        WasiPollable::TcpWrite(stream) => {
                            let key = stream.handle_key().map_err(|e| {
                                component_err(ComponentError::canon(format!(
                                    "failed to inspect TCP stream handle for poll: {e}"
                                )))
                            })?;
                            match dedup.get_mut(&key) {
                                Some(reg) => {
                                    reg.interest |= ReactorInterest::WRITABLE;
                                    reg.indices.push(idx);
                                }
                                None => {
                                    dedup_order.push(key);
                                    dedup.insert(
                                        key,
                                        DedupReg {
                                            socket: DedupSocket::TcpStream(stream),
                                            interest: ReactorInterest::WRITABLE,
                                            indices: vec![idx],
                                        },
                                    );
                                }
                            }
                        }
                        WasiPollable::UdpIncoming { socket, generation } => {
                            let guard = socket.lock().unwrap_or_else(|e| e.into_inner());
                            if let Some(key) = guard.incoming_handle_key(*generation) {
                                drop(guard);
                                match dedup.get_mut(&key) {
                                    Some(reg) => {
                                        reg.interest |= ReactorInterest::READABLE;
                                        reg.indices.push(idx);
                                    }
                                    None => {
                                        dedup_order.push(key);
                                        dedup.insert(
                                            key,
                                            DedupReg {
                                                socket: DedupSocket::UdpSocket {
                                                    socket,
                                                    generation: *generation,
                                                },
                                                interest: ReactorInterest::READABLE,
                                                indices: vec![idx],
                                            },
                                        );
                                    }
                                }
                            } else {
                                drop(guard);
                                waker.wake_by_ref();
                            }
                        }
                    }
                }

                let mut registered_tokens: Vec<(ReactorToken, Vec<usize>)> =
                    Vec::with_capacity(dedup_order.len());
                let mut reg_error: Option<std::io::Error> = None;
                for (seq, key) in dedup_order.into_iter().enumerate() {
                    let Some(reg) = dedup.remove(&key) else {
                        continue;
                    };
                    let token = ReactorToken((seq as u64) + 1);
                    let outcome = match reg.socket {
                        DedupSocket::TcpStream(stream) => stream
                            .register_in_reactor(&reactor, token, reg.interest)
                            .map(|()| true),
                        DedupSocket::TcpListener(arc) => {
                            let guard = arc.lock().unwrap_or_else(|e| e.into_inner());
                            guard.register_in_reactor(&reactor, token)
                        }
                        DedupSocket::UdpSocket { socket, generation } => {
                            let guard = socket.lock().unwrap_or_else(|e| e.into_inner());
                            guard.register_in_reactor(generation, &reactor, token)
                        }
                    };
                    match outcome {
                        Ok(true) => registered_tokens.push((token, reg.indices)),
                        Ok(false) => {
                            waker.wake_by_ref();
                        }
                        Err(err) => {
                            reg_error = Some(err);
                            break;
                        }
                    }
                }

                if let Some(err) = reg_error {
                    for (tok, _) in registered_tokens.drain(..) {
                        let _ = reactor.deregister_token(tok);
                    }
                    let rechecked =
                        ready_indices(specs, |spec| self.pollable_is_ready(store, get_ctx, spec))?;
                    if !rechecked.is_empty() {
                        return Ok(rechecked);
                    }
                    return Err(component_err(ComponentError::canon(format!(
                        "OS reactor registration failed during poll: {err}"
                    ))));
                }

                let earliest_monotonic = specs
                    .iter()
                    .filter_map(|s| match s {
                        WasiPollable::MonotonicDeadline { when_ns } => Some(*when_ns),
                        _ => None,
                    })
                    .min();
                let mut wait = if has_untracked_fd {
                    Some(Duration::from_millis(2))
                } else {
                    Some(Duration::from_millis(50))
                };
                if let Some(target_ns) = earliest_monotonic {
                    let now_ns = self.clock_time(store, get_ctx, ClockId::Monotonic)?;
                    let now_inst = Instant::now();
                    let rem = Duration::from_nanos(target_ns.saturating_sub(now_ns));
                    match monotonic_probe {
                        None => {
                            monotonic_probe = Some((now_ns, now_inst));
                            wait = Some(rem.min(Duration::from_millis(2)));
                        }
                        Some((prev_ns, started)) => {
                            if now_ns > prev_ns {
                                monotonic_probe = Some((now_ns, now_inst));
                                wait = Some(match wait {
                                    Some(w) if has_untracked_fd => w.min(rem),
                                    _ => rem,
                                });
                            } else if now_inst.saturating_duration_since(started)
                                >= Duration::from_millis(2)
                            {
                                for (tok, _) in registered_tokens.drain(..) {
                                    let _ = reactor.deregister_token(tok);
                                }
                                let _ = self.poll_block_single(
                                    store,
                                    get_ctx,
                                    &WasiPollable::MonotonicDeadline { when_ns: target_ns },
                                );
                                continue;
                            } else {
                                let probe_rem = (started + Duration::from_millis(2))
                                    .saturating_duration_since(now_inst);
                                wait = Some(rem.min(probe_rem));
                            }
                        }
                    }
                }

                let poll_res = reactor.poll(&mut events, wait);
                for (tok, _) in &registered_tokens {
                    let _ = reactor.deregister_token(*tok);
                }
                if let Err(err) = poll_res {
                    let rechecked =
                        ready_indices(specs, |spec| self.pollable_is_ready(store, get_ctx, spec))?;
                    if !rechecked.is_empty() {
                        return Ok(rechecked);
                    }
                    return Err(component_err(ComponentError::canon(format!(
                        "OS reactor poll failed: {err}"
                    ))));
                }
                // Map any error/hangup events on deduplicated tokens back to all original indices
                // if readiness probes did not already report them.
                if events.iter().any(|e| e.error) {
                    let mut ready_from_err = Vec::new();
                    for ev in &events {
                        if ev.error
                            && let Some((_, indices)) =
                                registered_tokens.iter().find(|(t, _)| *t == ev.token)
                        {
                            for &orig_idx in indices {
                                ready_from_err.push(orig_idx as u32);
                            }
                        }
                    }
                    if !ready_from_err.is_empty() {
                        ready_from_err.extend(ready_indices(specs, |spec| {
                            self.pollable_is_ready(store, get_ctx, spec)
                        })?);
                        ready_from_err.sort_unstable();
                        ready_from_err.dedup();
                        return Ok(ready_from_err);
                    }
                }
            }
        }

        let n = specs.len();
        let in_bytes = n * 48;
        let out_off = ((in_bytes + 15) & !15) as u32;
        let out_bytes = n * 32;
        let nevents_off = (((out_off as usize) + out_bytes + 15) & !15) as u32;
        self.ensure_scratch(store, (nevents_off as usize) + 8)
            .map_err(|_| {
                component_err(ComponentError::limit(
                    "poll subscriptions exceed bridge scratch memory",
                ))
            })?;

        let mut subs_buf = vec![0u8; in_bytes];
        for (idx, spec) in specs.iter().enumerate() {
            let s = &mut subs_buf[idx * 48..(idx + 1) * 48];
            s[0..8].copy_from_slice(&(idx as u64).to_le_bytes());
            match *spec {
                WasiPollable::Immediate => {
                    s[8] = poll::EVENTTYPE_CLOCK;
                    s[16..20].copy_from_slice(&(ClockId::Monotonic as u32).to_le_bytes());
                }
                WasiPollable::MonotonicDeadline { when_ns } => {
                    s[8] = poll::EVENTTYPE_CLOCK;
                    s[16..20].copy_from_slice(&(ClockId::Monotonic as u32).to_le_bytes());
                    s[24..32].copy_from_slice(&when_ns.to_le_bytes());
                    s[40..42].copy_from_slice(&poll::SUBCLOCKFLAGS_ABSTIME.to_le_bytes());
                }
                WasiPollable::FdRead { fd, .. } => {
                    s[8] = poll::EVENTTYPE_FD_READ;
                    s[16..20].copy_from_slice(&fd.to_le_bytes());
                }
                WasiPollable::FdWrite { fd, .. } => {
                    s[8] = poll::EVENTTYPE_FD_WRITE;
                    s[16..20].copy_from_slice(&fd.to_le_bytes());
                }
                _ => unreachable!(),
            }
        }
        self.write_bytes(store, 0, &subs_buf)
            .map_err(|e| component_err(ComponentError::canon(format!("poll write failed: {e}"))))?;
        self.call_errno(
            store,
            get_ctx,
            self.poll_oneoff,
            &[
                Val::I32(0),
                Val::I32(out_off as i32),
                Val::I32(n as i32),
                Val::I32(nevents_off as i32),
            ],
        )
        .map_err(|e| component_err(ComponentError::canon(format!("poll_oneoff failed: {e}"))))?;

        let nevents = (self.read_u32(store, nevents_off) as usize).min(n);
        let raw = self
            .read_bytes(store, out_off, nevents * 32)
            .map_err(|e| component_err(ComponentError::canon(format!("poll read failed: {e}"))))?;
        let mut ready = Vec::with_capacity(nevents);
        for i in 0..nevents {
            let ud = u64::from_le_bytes(raw[i * 32..i * 32 + 8].try_into().unwrap());
            if (ud as usize) < n {
                ready.push(ud as u32);
            }
        }
        ready.sort_unstable();
        ready.dedup();
        Ok(ready)
    }
}

// -----------------------------------------------------------------------------
// WASI 0.2.0 Shared Component Types
// -----------------------------------------------------------------------------

fn datetime_type() -> ValType {
    ValType::Record(vec![
        ("seconds".to_owned(), ValType::U64),
        ("nanoseconds".to_owned(), ValType::U32),
    ])
}

fn ns_to_datetime_val(ns: u64) -> ComponentVal {
    ComponentVal::Record(vec![
        ("seconds".to_owned(), ComponentVal::U64(ns / 1_000_000_000)),
        (
            "nanoseconds".to_owned(),
            ComponentVal::U32((ns % 1_000_000_000) as u32),
        ),
    ])
}

fn stream_error_type(error_ty: ResourceTypeId) -> ValType {
    ValType::Variant(vec![
        VariantCase {
            name: "last-operation-failed".to_owned(),
            ty: Some(ValType::Own(error_ty)),
        },
        VariantCase {
            name: "closed".to_owned(),
            ty: None,
        },
    ])
}

fn descriptor_type_enum() -> ValType {
    ValType::Enum(vec![
        "unknown".into(),
        "block-device".into(),
        "character-device".into(),
        "directory".into(),
        "fifo".into(),
        "symbolic-link".into(),
        "regular-file".into(),
        "socket".into(),
    ])
}

fn descriptor_flags_type() -> ValType {
    ValType::Flags(vec![
        "read".into(),
        "write".into(),
        "file-integrity-sync".into(),
        "data-integrity-sync".into(),
        "requested-write-sync".into(),
        "mutate-directory".into(),
    ])
}

fn path_flags_type() -> ValType {
    ValType::Flags(vec!["symlink-follow".into()])
}

fn open_flags_type() -> ValType {
    ValType::Flags(vec![
        "create".into(),
        "directory".into(),
        "exclusive".into(),
        "truncate".into(),
    ])
}

fn error_code_enum() -> ValType {
    ValType::Enum(vec![
        "access".into(),
        "would-block".into(),
        "already".into(),
        "bad-descriptor".into(),
        "busy".into(),
        "deadlock".into(),
        "quota".into(),
        "exist".into(),
        "file-too-large".into(),
        "illegal-byte-sequence".into(),
        "in-progress".into(),
        "interrupted".into(),
        "invalid".into(),
        "io".into(),
        "is-directory".into(),
        "loop".into(),
        "too-many-links".into(),
        "message-size".into(),
        "name-too-long".into(),
        "no-device".into(),
        "no-entry".into(),
        "no-lock".into(),
        "insufficient-memory".into(),
        "insufficient-space".into(),
        "not-directory".into(),
        "not-empty".into(),
        "not-recoverable".into(),
        "unsupported".into(),
        "no-tty".into(),
        "no-such-device".into(),
        "overflow".into(),
        "not-permitted".into(),
        "pipe".into(),
        "read-only".into(),
        "invalid-seek".into(),
        "text-file-busy".into(),
        "cross-device".into(),
    ])
}

fn descriptor_stat_type() -> ValType {
    ValType::Record(vec![
        ("type".into(), descriptor_type_enum()),
        ("link-count".into(), ValType::U64),
        ("size".into(), ValType::U64),
        (
            "data-access-timestamp".into(),
            ValType::option(datetime_type()),
        ),
        (
            "data-modification-timestamp".into(),
            ValType::option(datetime_type()),
        ),
        (
            "status-change-timestamp".into(),
            ValType::option(datetime_type()),
        ),
    ])
}

fn directory_entry_type() -> ValType {
    ValType::Record(vec![
        ("type".into(), descriptor_type_enum()),
        ("name".into(), ValType::String),
    ])
}

fn metadata_hash_value_type() -> ValType {
    ValType::Record(vec![
        ("lower".into(), ValType::U64),
        ("upper".into(), ValType::U64),
    ])
}

fn advice_enum() -> ValType {
    ValType::Enum(vec![
        "normal".into(),
        "sequential".into(),
        "random".into(),
        "will-need".into(),
        "dont-need".into(),
        "no-reuse".into(),
    ])
}

fn new_timestamp_type() -> ValType {
    ValType::Variant(vec![
        VariantCase {
            name: "no-change".into(),
            ty: None,
        },
        VariantCase {
            name: "now".into(),
            ty: None,
        },
        VariantCase {
            name: "timestamp".into(),
            ty: Some(datetime_type()),
        },
    ])
}

// -----------------------------------------------------------------------------
// Registration & Command Execution Entry Points
// -----------------------------------------------------------------------------

/// Registers all WASI Preview 2 (`0.2.0`) interfaces on `linker` backed by the
/// [`WasiHostCtx`] stored in the [`wtime_aot_host::Store`] user data `T`, with networking and
/// outbound HTTP disabled by default ([`crate::WasiNetPolicy::DenyAll`]).
///
/// Returns the [`WasiP2Types`] nominal resource type IDs shared across the registered interfaces.
pub fn add_wasi_p2_to_linker<T: 'static>(
    linker: &mut NativeComponentLinker<T>,
    get_ctx: impl Fn(&mut T) -> &mut WasiHostCtx + Send + Sync + 'static,
) -> Result<WasiP2Types> {
    add_wasi_p2_with_config_to_linker(linker, WasiP2Config::default(), get_ctx)
}

/// Registers all WASI Preview 2 (`0.2.0`) interfaces on `linker` (core I/O, clocks, random +
/// insecure random, CLI + terminals, confined filesystem, capability-gated `wasi:sockets@0.2.0`,
/// and `wasi:http@0.2.0`) using an explicit [`WasiP2Config`].
pub fn add_wasi_p2_with_config_to_linker<T: 'static>(
    linker: &mut NativeComponentLinker<T>,
    config: WasiP2Config,
    get_ctx: impl Fn(&mut T) -> &mut WasiHostCtx + Send + Sync + 'static,
) -> Result<WasiP2Types> {
    let (factory, types, dtors) = init_wasi_p2_common(linker, get_ctx)?;
    register_io_error(linker, types)?;
    register_io_poll(linker, &factory, types, &dtors)?;
    register_io_streams(linker, &factory, types, &dtors, config.io_timeout)?;
    register_clocks(linker, &factory, types, &dtors)?;
    register_random(linker, &factory)?;
    register_random_insecure(linker, &factory)?;
    register_cli(linker, &factory, types, &dtors)?;
    register_cli_terminals(linker, &config)?;
    register_filesystem(linker, &factory, types, &dtors)?;
    let _ = register_wasi_sockets(
        linker,
        types,
        &dtors.poll,
        &dtors.input_stream,
        &dtors.output_stream,
        &config,
    )?;
    let _ = register_wasi_http(
        linker,
        types,
        &dtors.poll,
        &dtors.input_stream,
        &dtors.output_stream,
        &config,
    )?;

    Ok(types)
}

/// Registers all WASI Preview 2 (`0.2.0`) interfaces on `linker` with cooperative async fiber
/// support enabled for `wasi:io/poll@0.2.0` (`poll`, `pollable.block`) and blocking TCP stream
/// reads, using default [`WasiP2Config`] (networking disabled by default).
pub fn add_wasi_p2_async_to_linker<T: Send + 'static>(
    linker: &mut NativeComponentLinker<T>,
    get_ctx: impl Fn(&mut T) -> &mut WasiHostCtx + Send + Sync + 'static,
) -> Result<WasiP2Types> {
    add_wasi_p2_with_config_async_to_linker(
        linker,
        WasiP2Config::default().with_async_io(true),
        get_ctx,
    )
}

/// Registers all WASI Preview 2 (`0.2.0`) interfaces on `linker` with cooperative async fiber
/// support enabled for `wasi:io/poll@0.2.0` (`poll`, `pollable.block`) and blocking stream reads
/// using an explicit [`WasiP2Config`].
///
/// Components instantiated against this linker should be invoked via `call_async` /
/// [`run_wasi_p2_command_async`] / [`crate::run_wasi_http_incoming_handler_async`] driven by
/// [`crate::AsyncComponentRuntime`] so waiting on timers, sockets, or outbound HTTP suspends the
/// guest fiber (`Poll::Pending`) without blocking the OS thread.
pub fn add_wasi_p2_with_config_async_to_linker<T: Send + 'static>(
    linker: &mut NativeComponentLinker<T>,
    config: WasiP2Config,
    get_ctx: impl Fn(&mut T) -> &mut WasiHostCtx + Send + Sync + 'static,
) -> Result<WasiP2Types> {
    let (factory, types, dtors) = init_wasi_p2_common(linker, get_ctx)?;
    register_io_error(linker, types)?;
    register_io_poll_async(linker, &factory, types, &dtors)?;
    register_io_streams_async(linker, &factory, types, &dtors, config.io_timeout)?;
    register_clocks(linker, &factory, types, &dtors)?;
    register_random(linker, &factory)?;
    register_random_insecure(linker, &factory)?;
    register_cli(linker, &factory, types, &dtors)?;
    register_cli_terminals(linker, &config)?;
    register_filesystem(linker, &factory, types, &dtors)?;
    let _ = register_wasi_sockets(
        linker,
        types,
        &dtors.poll,
        &dtors.input_stream,
        &dtors.output_stream,
        &config,
    )?;
    let _ = register_wasi_http(
        linker,
        types,
        &dtors.poll,
        &dtors.input_stream,
        &dtors.output_stream,
        &config,
    )?;

    Ok(types)
}

fn init_wasi_p2_common<T: 'static>(
    linker: &NativeComponentLinker<T>,
    get_ctx: impl Fn(&mut T) -> &mut WasiHostCtx + Send + Sync + 'static,
) -> Result<(Arc<BridgeFactory<T>>, WasiP2Types, WasiP2Dtors<T>)> {
    let get_ctx: GetWasiCtx<T> = Arc::new(get_ctx);
    let mut p1_linker: CoreLinker<T> = CoreLinker::new(linker.engine());
    let get_ctx_p1 = Arc::clone(&get_ctx);
    add_wasi_p1_to_linker(&mut p1_linker, move |data: &mut T| (get_ctx_p1)(data))?;
    let factory = Arc::new(BridgeFactory::new(p1_linker, get_ctx));

    let types = WasiP2Types {
        error: fresh_resource_type_id(),
        pollable: fresh_resource_type_id(),
        input_stream: fresh_resource_type_id(),
        output_stream: fresh_resource_type_id(),
        descriptor: fresh_resource_type_id(),
        directory_entry_stream: fresh_resource_type_id(),
    };

    let dtors = make_wasi_p2_dtors(&factory.get_ctx);
    Ok((factory, types, dtors))
}

fn make_wasi_p2_dtors<T: 'static>(get_ctx: &GetWasiCtx<T>) -> WasiP2Dtors<T> {
    let poll = {
        let get_ctx = Arc::clone(get_ctx);
        NativeResourceDestructor::host_with_store(move |store, _rep, payload| {
            if let Some(p) = payload
                && let Ok(pollable) = p.downcast::<WasiPollable>()
            {
                match *pollable {
                    WasiPollable::FdRead {
                        shared: Some(shared),
                        ..
                    }
                    | WasiPollable::FdWrite {
                        shared: Some(shared),
                        ..
                    } => {
                        shared.release(store, &get_ctx);
                    }
                    _ => {}
                }
            }
            Ok(())
        })
    };

    let input_stream = {
        let get_ctx = Arc::clone(get_ctx);
        NativeResourceDestructor::host_with_store(move |store, _rep, payload| {
            if let Some(p) = payload
                && let Ok(stream) = p.downcast::<WasiInputStream>()
                && let WasiInputStream::File { shared, .. } = *stream
            {
                shared.release(store, &get_ctx);
            }
            Ok(())
        })
    };

    let output_stream = {
        let get_ctx = Arc::clone(get_ctx);
        NativeResourceDestructor::host_with_store(move |store, _rep, payload| {
            if let Some(p) = payload
                && let Ok(stream) = p.downcast::<WasiOutputStream>()
            {
                match *stream {
                    WasiOutputStream::FilePositional { shared, .. }
                    | WasiOutputStream::FileAppend { shared, .. } => {
                        shared.release(store, &get_ctx);
                    }
                    WasiOutputStream::Stdio { .. }
                    | WasiOutputStream::Memory { .. }
                    | WasiOutputStream::Tcp { .. } => {}
                }
            }
            Ok(())
        })
    };

    let descriptor = {
        let get_ctx = Arc::clone(get_ctx);
        NativeResourceDestructor::host_with_store(move |store, _rep, payload| {
            if let Some(p) = payload
                && let Ok(desc) = p.downcast::<WasiDescriptor>()
            {
                desc.shared.release(store, &get_ctx);
            }
            Ok(())
        })
    };

    let dir_stream = {
        let get_ctx = Arc::clone(get_ctx);
        NativeResourceDestructor::host_with_store(move |store, _rep, payload| {
            if let Some(p) = payload
                && let Ok(stream) = p.downcast::<WasiDirEntryStream>()
            {
                let shared = Arc::clone(&stream.shared);
                // Drop `DirReadCursor` before releasing the parent FD reference.
                drop(stream);
                shared.release(store, &get_ctx);
            }
            Ok(())
        })
    };

    WasiP2Dtors {
        poll,
        input_stream,
        output_stream,
        descriptor,
        dir_stream,
    }
}

/// Invokes a WASI Preview 2 command component's `wasi:cli/run@0.2.0` `run` export and returns its
/// exit code.
///
/// Clears any previous [`WasiHostCtx::exit_code`], invokes `run`, maps `Ok(result::ok)` to exit
/// code `0` and `Ok(result::err)` to exit code `1`, and converts a `wasi:cli/exit@0.2.0::exit`
/// [`WasiExit`] error cleanly into `Ok(code)` while preserving real Wasm traps as `Err`.
pub fn run_wasi_p2_command<T>(
    mut store: impl AsContextMut<Data = T>,
    instance: &NativeComponentInstance<T>,
    get_ctx: impl Fn(&mut T) -> &mut WasiHostCtx,
) -> Result<i32> {
    get_ctx(store.as_context_mut().data_mut()).clear_exit_code();
    match instance.call_interface(&mut store, WASI_CLI_RUN, "run", &[]) {
        Ok(Some(ComponentVal::Result(Ok(_))) | None) => {
            Ok(get_ctx(store.as_context_mut().data_mut())
                .exit_code()
                .unwrap_or(0))
        }
        Ok(Some(ComponentVal::Result(Err(_)))) => Ok(get_ctx(store.as_context_mut().data_mut())
            .exit_code()
            .unwrap_or(1)),
        Ok(other) => Err(component_err(ComponentError::canon(format!(
            "unexpected return value from {WASI_CLI_RUN}::run: {other:?}"
        )))),
        Err(err) => {
            if let Some(exit) = WasiExit::from_error(&err) {
                return Ok(exit.code);
            }
            Err(err)
        }
    }
}

/// Asynchronous version of [`run_wasi_p2_command`] executing `wasi:cli/run@0.2.0::run` on a
/// managed guest fiber so concurrent WASI Preview 2 components can interleave cooperatively on a
/// single OS thread via [`crate::AsyncComponentRuntime`].
pub fn run_wasi_p2_command_async<'a, T: Send + 'static>(
    store: &'a mut Store<T>,
    instance: &'a NativeComponentInstance<T>,
    get_ctx: impl Fn(&mut T) -> &mut WasiHostCtx + 'a,
) -> ComponentCallAsync<'a, i32> {
    ComponentCallAsync::new(async move {
        get_ctx(store.as_context_mut().data_mut()).clear_exit_code();
        match instance
            .call_interface_async(store, WASI_CLI_RUN, "run", &[])
            .await
        {
            Ok(Some(ComponentVal::Result(Ok(_))) | None) => {
                Ok(get_ctx(store.as_context_mut().data_mut())
                    .exit_code()
                    .unwrap_or(0))
            }
            Ok(Some(ComponentVal::Result(Err(_)))) => {
                Ok(get_ctx(store.as_context_mut().data_mut())
                    .exit_code()
                    .unwrap_or(1))
            }
            Ok(other) => Err(component_err(ComponentError::canon(format!(
                "unexpected return value from {WASI_CLI_RUN}::run: {other:?}"
            )))),
            Err(err) => {
                if let Some(exit) = WasiExit::from_error(&err) {
                    return Ok(exit.code);
                }
                Err(err)
            }
        }
    })
}

fn register_io_error<T: 'static>(
    linker: &mut NativeComponentLinker<T>,
    types: WasiP2Types,
) -> Result<()> {
    let inst = linker.instance(WASI_IO_ERROR);
    inst.resource("error", types.error, NativeResourceDestructor::None)?;
    let err_ty = types.error;
    inst.func(
        "[method]error.to-debug-string",
        ComponentFuncType::new(
            vec![("self".into(), ValType::Borrow(err_ty))],
            Some(ValType::String),
        ),
        move |ctx, args| {
            let h = expect_handle(args.first())?;
            let msg = ctx.with_resources(|res| {
                let err = res.get_payload::<WasiErrorResource>(err_ty, h.table_id)?;
                Ok(err.message.clone())
            })?;
            Ok(Some(ComponentVal::String(msg)))
        },
    )?;
    Ok(())
}

fn register_io_poll<T: 'static>(
    linker: &mut NativeComponentLinker<T>,
    factory: &Arc<BridgeFactory<T>>,
    types: WasiP2Types,
    dtors: &WasiP2Dtors<T>,
) -> Result<()> {
    let inst = linker.instance(WASI_IO_POLL);
    inst.resource("pollable", types.pollable, dtors.poll.clone())?;
    let poll_ty = types.pollable;

    {
        let fac = Arc::clone(factory);
        inst.func(
            "[method]pollable.ready",
            ComponentFuncType::new(
                vec![("self".into(), ValType::Borrow(poll_ty))],
                Some(ValType::Bool),
            ),
            move |ctx, args| {
                let h = expect_handle(args.first())?;
                let spec = ctx.with_resources(|res| {
                    let p = res.get_payload::<WasiPollable>(poll_ty, h.table_id)?;
                    Ok(p.clone())
                })?;
                let (mut store, resources) = ctx.split();
                let handles = fac.handles_for(&mut store, resources)?;
                let ready = handles.pollable_is_ready(&mut store, &fac.get_ctx, &spec)?;
                Ok(Some(ComponentVal::Bool(ready)))
            },
        )?;
    }

    {
        let fac = Arc::clone(factory);
        inst.func(
            "[method]pollable.block",
            ComponentFuncType::new(vec![("self".into(), ValType::Borrow(poll_ty))], None),
            move |ctx, args| {
                let h = expect_handle(args.first())?;
                let spec = ctx.with_resources(|res| {
                    let p = res.get_payload::<WasiPollable>(poll_ty, h.table_id)?;
                    Ok(p.clone())
                })?;
                let (mut store, resources) = ctx.split();
                let handles = fac.handles_for(&mut store, resources)?;
                if let Err(errno) = handles.poll_block_single(&mut store, &fac.get_ctx, &spec)
                    && !handles.pollable_is_ready(&mut store, &fac.get_ctx, &spec)?
                {
                    return Err(component_err(ComponentError::canon(format!(
                        "pollable.block failed: {errno}"
                    ))));
                }
                Ok(None)
            },
        )?;
    }

    {
        let fac = Arc::clone(factory);
        inst.func(
            "poll",
            ComponentFuncType::new(
                vec![("in".into(), ValType::list(ValType::Borrow(poll_ty)))],
                Some(ValType::list(ValType::U32)),
            ),
            move |ctx, args| {
                let Some(ComponentVal::List(items)) = args.first() else {
                    return Err(component_err(ComponentError::canon(
                        "poll expected list<borrow<pollable>>",
                    )));
                };
                if items.is_empty() {
                    return Err(component_err(ComponentError::canon(
                        "poll list must not be empty",
                    )));
                }
                let mut specs = Vec::with_capacity(items.len());
                for item in items {
                    let h = expect_handle(Some(item))?;
                    let spec = ctx.with_resources(|res| {
                        let p = res.get_payload::<WasiPollable>(poll_ty, h.table_id)?;
                        Ok(p.clone())
                    })?;
                    specs.push(spec);
                }
                let (mut store, resources) = ctx.split();
                let handles = fac.handles_for(&mut store, resources)?;
                let ready = handles.poll_many(&mut store, &fac.get_ctx, &specs)?;
                Ok(Some(ComponentVal::List(
                    ready.into_iter().map(ComponentVal::U32).collect(),
                )))
            },
        )?;
    }

    Ok(())
}

struct AsyncPollWaitFuture<'a, T: Send + 'static> {
    ctx: Option<NativeAsyncHostCallContext<'a, T>>,
    fac: Arc<BridgeFactory<T>>,
    specs: Vec<WasiPollable>,
    monotonic_probe: Option<(u64, Instant)>,
    io_guards: Vec<ReactorIoGuard>,
    timer: TimerRegistration,
}

impl<T: Send + 'static> Unpin for AsyncPollWaitFuture<'_, T> {}

impl<'a, T: Send + 'static> Future for AsyncPollWaitFuture<'a, T> {
    type Output = Result<(NativeAsyncHostCallContext<'a, T>, Vec<u32>)>;

    fn poll(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
        self.io_guards.clear();
        let Some(mut ctx) = self.ctx.take() else {
            self.timer.cancel();
            return Poll::Ready(Err(component_err(ComponentError::canon(
                "async WASI poll future polled after completion",
            ))));
        };
        let handles = {
            let (mut store, resources) = ctx.split();
            match self.fac.handles_for(&mut store, resources) {
                Ok(h) => h,
                Err(e) => {
                    self.timer.cancel();
                    return Poll::Ready(Err(e));
                }
            }
        };

        let ready = {
            let (mut store, _) = ctx.split();
            match ready_indices(&self.specs, |spec| {
                handles.pollable_is_ready(&mut store, &self.fac.get_ctx, spec)
            }) {
                Ok(indices) => indices,
                Err(e) => {
                    self.timer.cancel();
                    return Poll::Ready(Err(e));
                }
            }
        };
        if !ready.is_empty() {
            self.timer.cancel();
            return Poll::Ready(Ok((ctx, ready)));
        }

        let earliest_monotonic = self
            .specs
            .iter()
            .filter_map(|spec| match spec {
                WasiPollable::MonotonicDeadline { when_ns } => Some(*when_ns),
                _ => None,
            })
            .min();
        let now_inst = Instant::now();
        let mut clock_advancing = false;
        let now_ns = if let Some(target_ns) = earliest_monotonic {
            let current_ns = {
                let (mut store, _) = ctx.split();
                handles
                    .clock_time(&mut store, &self.fac.get_ctx, ClockId::Monotonic)
                    .unwrap_or(0)
            };
            if current_ns >= target_ns {
                let (mut store, _) = ctx.split();
                if let Ok(rechecked) = ready_indices(&self.specs, |spec| {
                    Ok(handles
                        .pollable_is_ready(&mut store, &self.fac.get_ctx, spec)
                        .unwrap_or(false))
                }) && !rechecked.is_empty()
                {
                    self.timer.cancel();
                    return Poll::Ready(Ok((ctx, rechecked)));
                }
            }
            match self.monotonic_probe {
                None => {
                    self.monotonic_probe = Some((current_ns, now_inst));
                }
                Some((prev_ns, started_at)) => {
                    if current_ns > prev_ns {
                        // Monotonic clock is advancing on its own (real system clock or
                        // auto-stepping virtual clock); schedule exact remaining duration.
                        clock_advancing = true;
                        self.monotonic_probe = Some((current_ns, now_inst));
                    } else if now_inst.saturating_duration_since(started_at)
                        >= Duration::from_millis(2)
                    {
                        // Real wall-clock time elapsed (>= 2ms) with zero monotonic progress:
                        // this Store uses a stalled deterministic virtual clock (`auto_step = 0`).
                        // Advance the virtual clock cleanly via WASI P1 `poll_oneoff` semantics.
                        let (mut store, _) = ctx.split();
                        let _ = handles.poll_block_single(
                            &mut store,
                            &self.fac.get_ctx,
                            &WasiPollable::MonotonicDeadline { when_ns: target_ns },
                        );
                        let rechecked = match ready_indices(&self.specs, |spec| {
                            handles.pollable_is_ready(&mut store, &self.fac.get_ctx, spec)
                        }) {
                            Ok(indices) => indices,
                            Err(e) => {
                                self.timer.cancel();
                                return Poll::Ready(Err(e));
                            }
                        };
                        if !rechecked.is_empty() {
                            self.timer.cancel();
                            return Poll::Ready(Ok((ctx, rechecked)));
                        }
                    }
                }
            }
            current_ns
        } else {
            0
        };

        let this = self.get_mut();
        let monotonic_probe = this.monotonic_probe;
        let mut earliest_wake: Option<Instant> = None;
        let mut record_wake = |dl: Instant| {
            earliest_wake = Some(match earliest_wake {
                Some(prev) => prev.min(dl),
                None => dl,
            });
        };

        for spec in &this.specs {
            match spec {
                WasiPollable::Immediate => cx.waker().wake_by_ref(),
                WasiPollable::MonotonicDeadline { when_ns } => {
                    let rem_ns = when_ns.saturating_sub(now_ns);
                    let wait_deadline = if clock_advancing {
                        now_inst + Duration::from_nanos(rem_ns)
                    } else if let Some((_, started_at)) = monotonic_probe {
                        let probe_cap = started_at + Duration::from_millis(2);
                        let target = now_inst + Duration::from_nanos(rem_ns);
                        if target < probe_cap && rem_ns > 0 {
                            // If a short real timer expires before 2ms, wake at `target`; if it
                            // is still stalled on the next poll, wait until `probe_cap`.
                            if now_inst > started_at {
                                probe_cap
                            } else {
                                target
                            }
                        } else {
                            probe_cap
                        }
                    } else {
                        now_inst + Duration::from_nanos(rem_ns).min(Duration::from_millis(2))
                    };
                    record_wake(wait_deadline);
                }
                WasiPollable::HttpFuture(state) => state.register_waker(cx.waker()),
                WasiPollable::ResolveStream(state) => state.register_waker(cx.waker()),
                WasiPollable::TcpSocket(arc) => {
                    let mut guard = arc.lock().unwrap_or_else(|e| e.into_inner());
                    if let Some(p) = guard.pending_connect() {
                        drop(guard);
                        p.register_waker(cx.waker());
                    } else if let Some(Ok(io_guard)) = guard.register_with_current_reactor(cx) {
                        this.io_guards.push(io_guard);
                        if guard.is_ready() {
                            cx.waker().wake_by_ref();
                        }
                    } else {
                        drop(guard);
                        record_wake(now_inst + Duration::from_millis(2));
                    }
                }
                WasiPollable::TcpRead(stream) => {
                    if let Some(Ok(io_guard)) =
                        stream.register_with_current_reactor(ReactorInterest::READABLE, cx)
                    {
                        this.io_guards.push(io_guard);
                        if stream.is_read_ready() {
                            cx.waker().wake_by_ref();
                        }
                    } else {
                        record_wake(now_inst + Duration::from_millis(2));
                    }
                }
                WasiPollable::TcpWrite(stream) => {
                    if let Some(Ok(io_guard)) =
                        stream.register_with_current_reactor(ReactorInterest::WRITABLE, cx)
                    {
                        this.io_guards.push(io_guard);
                        if stream.is_write_ready() {
                            cx.waker().wake_by_ref();
                        }
                    } else {
                        record_wake(now_inst + Duration::from_millis(2));
                    }
                }
                WasiPollable::UdpIncoming { socket, generation } => {
                    let guard = socket.lock().unwrap_or_else(|e| e.into_inner());
                    if let Some(Ok(io_guard)) =
                        guard.register_incoming_with_current_reactor(*generation, cx)
                    {
                        this.io_guards.push(io_guard);
                        if guard.is_incoming_ready(*generation) {
                            cx.waker().wake_by_ref();
                        }
                    } else {
                        drop(guard);
                        record_wake(now_inst + Duration::from_millis(2));
                    }
                }
                WasiPollable::FdRead { .. } | WasiPollable::FdWrite { .. } => {
                    record_wake(now_inst + Duration::from_millis(2));
                }
            }
        }

        if let Some(wake_at) = earliest_wake {
            this.timer.arm(cx, wake_at);
        } else {
            this.timer.cancel();
        }

        this.ctx = Some(ctx);
        Poll::Pending
    }
}

fn register_io_poll_async<T: Send + 'static>(
    linker: &mut NativeComponentLinker<T>,
    factory: &Arc<BridgeFactory<T>>,
    types: WasiP2Types,
    dtors: &WasiP2Dtors<T>,
) -> Result<()> {
    let inst = linker.instance(WASI_IO_POLL);
    inst.resource("pollable", types.pollable, dtors.poll.clone())?;
    let poll_ty = types.pollable;

    // ready() never blocks so stays a fast sync check.
    {
        let fac = Arc::clone(factory);
        inst.func(
            "[method]pollable.ready",
            ComponentFuncType::new(
                vec![("self".into(), ValType::Borrow(poll_ty))],
                Some(ValType::Bool),
            ),
            move |ctx, args| {
                let h = expect_handle(args.first())?;
                let spec = ctx.with_resources(|res| {
                    let p = res.get_payload::<WasiPollable>(poll_ty, h.table_id)?;
                    Ok(p.clone())
                })?;
                let (mut store, resources) = ctx.split();
                let handles = fac.handles_for(&mut store, resources)?;
                let ready = handles.pollable_is_ready(&mut store, &fac.get_ctx, &spec)?;
                Ok(Some(ComponentVal::Bool(ready)))
            },
        )?;
    }

    // block() suspends the guest fiber cooperatively when not ready.
    {
        let fac = Arc::clone(factory);
        inst.func_async(
            "[method]pollable.block",
            ComponentFuncType::new(vec![("self".into(), ValType::Borrow(poll_ty))], None),
            move |ctx, args| {
                let fac = Arc::clone(&fac);
                Box::pin(async move {
                    let h = expect_handle(args.first())?;
                    let spec = ctx.with_resources(|res| {
                        let p = res.get_payload::<WasiPollable>(poll_ty, h.table_id)?;
                        Ok(p.clone())
                    })?;
                    let (ctx, _) = AsyncPollWaitFuture {
                        ctx: Some(ctx),
                        fac,
                        specs: vec![spec],
                        monotonic_probe: None,
                        io_guards: Vec::new(),
                        timer: TimerRegistration::new(),
                    }
                    .await?;
                    Ok((ctx, None))
                })
            },
        )?;
    }

    // poll(in) suspends the guest fiber cooperatively until >= 1 pollable becomes ready.
    {
        let fac = Arc::clone(factory);
        inst.func_async(
            "poll",
            ComponentFuncType::new(
                vec![("in".into(), ValType::list(ValType::Borrow(poll_ty)))],
                Some(ValType::list(ValType::U32)),
            ),
            move |ctx, args| {
                let fac = Arc::clone(&fac);
                Box::pin(async move {
                    let Some(ComponentVal::List(items)) = args.first() else {
                        return Err(component_err(ComponentError::canon(
                            "poll expected list<borrow<pollable>>",
                        )));
                    };
                    if items.is_empty() {
                        return Err(component_err(ComponentError::canon(
                            "poll list must not be empty",
                        )));
                    }
                    if items.len() > MAX_POLL_SUBSCRIPTIONS {
                        return Err(component_err(ComponentError::limit(format!(
                            "poll list length {} exceeds limit {MAX_POLL_SUBSCRIPTIONS}",
                            items.len()
                        ))));
                    }
                    let mut specs = Vec::with_capacity(items.len());
                    for item in items {
                        let h = expect_handle(Some(item))?;
                        let spec = ctx.with_resources(|res| {
                            let p = res.get_payload::<WasiPollable>(poll_ty, h.table_id)?;
                            Ok(p.clone())
                        })?;
                        specs.push(spec);
                    }
                    let (ctx, ready) = AsyncPollWaitFuture {
                        ctx: Some(ctx),
                        fac,
                        specs,
                        monotonic_probe: None,
                        io_guards: Vec::new(),
                        timer: TimerRegistration::new(),
                    }
                    .await?;
                    Ok((
                        ctx,
                        Some(ComponentVal::List(
                            ready.into_iter().map(ComponentVal::U32).collect(),
                        )),
                    ))
                })
            },
        )?;
    }

    Ok(())
}

enum AsyncTcpReadOutcome {
    Data(Vec<u8>),
    Closed,
    TimedOut,
    IoError,
}

/// Cooperative async TCP `blocking-read` future that enforces a single absolute deadline across
/// the initial readiness wait and any subsequent read retries on the shared
/// `AsyncComponentRuntime` reactor (never blocking the OS thread on a private reactor).
struct AsyncTcpBlockingReadFuture {
    stream: Arc<SharedTcpStream>,
    want: usize,
    deadline: Instant,
    io_guard: Option<ReactorIoGuard>,
    timer: TimerRegistration,
}

impl Future for AsyncTcpBlockingReadFuture {
    type Output = AsyncTcpReadOutcome;

    fn poll(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
        self.io_guard = None;
        if self.stream.is_read_closed() {
            self.timer.cancel();
            return Poll::Ready(AsyncTcpReadOutcome::Closed);
        }
        if self.want == 0 {
            self.timer.cancel();
            return Poll::Ready(AsyncTcpReadOutcome::Data(Vec::new()));
        }
        match self.stream.read_nonblocking(self.want) {
            Ok(None) => {
                self.timer.cancel();
                Poll::Ready(AsyncTcpReadOutcome::Closed)
            }
            Ok(Some(bytes)) if !bytes.is_empty() => {
                self.timer.cancel();
                Poll::Ready(AsyncTcpReadOutcome::Data(bytes))
            }
            Err(_) => {
                self.timer.cancel();
                Poll::Ready(AsyncTcpReadOutcome::IoError)
            }
            Ok(Some(_)) => {
                let now = Instant::now();
                if now >= self.deadline {
                    self.timer.cancel();
                    return Poll::Ready(AsyncTcpReadOutcome::TimedOut);
                }
                if let Some(Ok(guard)) = self
                    .stream
                    .register_with_current_reactor(ReactorInterest::READABLE, cx)
                {
                    self.io_guard = Some(guard);
                    // Race check after registering in the kernel reactor.
                    match self.stream.read_nonblocking(self.want) {
                        Ok(None) => {
                            self.io_guard = None;
                            self.timer.cancel();
                            return Poll::Ready(AsyncTcpReadOutcome::Closed);
                        }
                        Ok(Some(bytes)) if !bytes.is_empty() => {
                            self.io_guard = None;
                            self.timer.cancel();
                            return Poll::Ready(AsyncTcpReadOutcome::Data(bytes));
                        }
                        Err(_) => {
                            self.io_guard = None;
                            self.timer.cancel();
                            return Poll::Ready(AsyncTcpReadOutcome::IoError);
                        }
                        Ok(Some(_)) => {}
                    }
                    let deadline = self.deadline;
                    self.timer.arm(cx, deadline);
                } else {
                    let wake_at = self.deadline.min(now + Duration::from_millis(2));
                    self.timer.arm(cx, wake_at);
                }
                Poll::Pending
            }
        }
    }
}

/// Cooperative async TCP `blocking-flush` future draining queued output bytes on the shared
/// `AsyncComponentRuntime` reactor with a single absolute `io_timeout`.
struct AsyncTcpBlockingFlushFuture {
    stream: Arc<SharedTcpStream>,
    deadline: Instant,
    io_guard: Option<ReactorIoGuard>,
    timer: TimerRegistration,
}

impl Future for AsyncTcpBlockingFlushFuture {
    type Output = std::io::Result<()>;

    fn poll(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
        self.io_guard = None;
        match self.stream.flush_step_nonblocking() {
            Ok(0) => {
                self.timer.cancel();
                Poll::Ready(Ok(()))
            }
            Err(e) => {
                self.timer.cancel();
                Poll::Ready(Err(e))
            }
            Ok(_) => {
                let now = Instant::now();
                if now >= self.deadline {
                    self.timer.cancel();
                    return Poll::Ready(Err(std::io::Error::new(
                        std::io::ErrorKind::TimedOut,
                        "tcp flush timed out",
                    )));
                }
                if let Some(Ok(guard)) = self
                    .stream
                    .register_with_current_reactor(ReactorInterest::WRITABLE, cx)
                {
                    self.io_guard = Some(guard);
                    // Race check after registering writable interest.
                    match self.stream.flush_step_nonblocking() {
                        Ok(0) => {
                            self.io_guard = None;
                            self.timer.cancel();
                            return Poll::Ready(Ok(()));
                        }
                        Err(e) => {
                            self.io_guard = None;
                            self.timer.cancel();
                            return Poll::Ready(Err(e));
                        }
                        Ok(_) => {}
                    }
                    let deadline = self.deadline;
                    self.timer.arm(cx, deadline);
                } else {
                    let wake_at = self.deadline.min(now + Duration::from_millis(2));
                    self.timer.arm(cx, wake_at);
                }
                Poll::Pending
            }
        }
    }
}

/// Cooperative async TCP `blocking-write-and-flush` future that tracks write progress across
/// polls and awaits writable readiness on the shared `AsyncComponentRuntime` reactor with a single
/// absolute `io_timeout`.
struct AsyncTcpBlockingWriteAndFlushFuture {
    stream: Arc<SharedTcpStream>,
    data: Vec<u8>,
    offset: usize,
    deadline: Instant,
    io_guard: Option<ReactorIoGuard>,
    timer: TimerRegistration,
}

impl Future for AsyncTcpBlockingWriteAndFlushFuture {
    type Output = std::io::Result<()>;

    fn poll(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
        self.io_guard = None;
        loop {
            // 1. Flush any previously buffered non-blocking writes first so byte ordering is
            //    preserved strictly.
            match self.stream.flush_step_nonblocking() {
                Ok(0) => {}
                Err(e) => {
                    self.timer.cancel();
                    return Poll::Ready(Err(e));
                }
                Ok(_) => {
                    let now = Instant::now();
                    if now >= self.deadline {
                        self.timer.cancel();
                        return Poll::Ready(Err(std::io::Error::new(
                            std::io::ErrorKind::TimedOut,
                            "tcp flush timed out",
                        )));
                    }
                    if let Some(Ok(guard)) = self
                        .stream
                        .register_with_current_reactor(ReactorInterest::WRITABLE, cx)
                    {
                        self.io_guard = Some(guard);
                        match self.stream.flush_step_nonblocking() {
                            Ok(0) => {
                                self.io_guard = None;
                                continue;
                            }
                            Err(e) => {
                                self.io_guard = None;
                                self.timer.cancel();
                                return Poll::Ready(Err(e));
                            }
                            Ok(_) => {}
                        }
                        let deadline = self.deadline;
                        self.timer.arm(cx, deadline);
                    } else {
                        let wake_at = self.deadline.min(now + Duration::from_millis(2));
                        self.timer.arm(cx, wake_at);
                    }
                    return Poll::Pending;
                }
            }

            // 2. Write remaining bytes of `self.data`, tracking `self.offset` across polls.
            if self.offset >= self.data.len() {
                self.timer.cancel();
                return Poll::Ready(Ok(()));
            }
            match self
                .stream
                .write_some_nonblocking(&self.data[self.offset..])
            {
                Ok(n) if n > 0 => {
                    self.offset += n;
                    continue;
                }
                Err(e) => {
                    self.timer.cancel();
                    return Poll::Ready(Err(e));
                }
                Ok(_) => {
                    let now = Instant::now();
                    if now >= self.deadline {
                        self.timer.cancel();
                        return Poll::Ready(Err(std::io::Error::new(
                            std::io::ErrorKind::TimedOut,
                            "tcp write timed out",
                        )));
                    }
                    if let Some(Ok(guard)) = self
                        .stream
                        .register_with_current_reactor(ReactorInterest::WRITABLE, cx)
                    {
                        self.io_guard = Some(guard);
                        // Race check after registering writable interest.
                        match self
                            .stream
                            .write_some_nonblocking(&self.data[self.offset..])
                        {
                            Ok(n) if n > 0 => {
                                self.offset += n;
                                self.io_guard = None;
                                continue;
                            }
                            Err(e) => {
                                self.io_guard = None;
                                self.timer.cancel();
                                return Poll::Ready(Err(e));
                            }
                            Ok(_) => {}
                        }
                        let deadline = self.deadline;
                        self.timer.arm(cx, deadline);
                    } else {
                        let wake_at = self.deadline.min(now + Duration::from_millis(2));
                        self.timer.arm(cx, wake_at);
                    }
                    return Poll::Pending;
                }
            }
        }
    }
}

fn register_io_streams_async<T: Send + 'static>(
    linker: &mut NativeComponentLinker<T>,
    factory: &Arc<BridgeFactory<T>>,
    types: WasiP2Types,
    dtors: &WasiP2Dtors<T>,
    io_timeout: Duration,
) -> Result<()> {
    // Register cooperative async blocking TCP stream reads, writes, and flushes alongside the
    // shared non-blocking stream methods.
    register_io_streams_inner(linker, factory, types, dtors, io_timeout, true)
}

fn register_io_streams<T: 'static>(
    linker: &mut NativeComponentLinker<T>,
    factory: &Arc<BridgeFactory<T>>,
    types: WasiP2Types,
    dtors: &WasiP2Dtors<T>,
    io_timeout: Duration,
) -> Result<()> {
    register_io_streams_sync_inner(linker, factory, types, dtors, io_timeout)
}

fn register_io_streams_inner<T: Send + 'static>(
    linker: &mut NativeComponentLinker<T>,
    factory: &Arc<BridgeFactory<T>>,
    types: WasiP2Types,
    dtors: &WasiP2Dtors<T>,
    io_timeout: Duration,
    async_blocking_ops: bool,
) -> Result<()> {
    if !async_blocking_ops {
        return register_io_streams_sync_inner(linker, factory, types, dtors, io_timeout);
    }
    let inst = linker.instance(WASI_IO_STREAMS);
    inst.resource("error", types.error, NativeResourceDestructor::None)?;
    inst.resource("pollable", types.pollable, dtors.poll.clone())?;
    inst.resource(
        "input-stream",
        types.input_stream,
        dtors.input_stream.clone(),
    )?;
    inst.resource(
        "output-stream",
        types.output_stream,
        dtors.output_stream.clone(),
    )?;
    inst.ty(
        "stream-error",
        ComponentType::Val(stream_error_type(types.error)),
    );

    let err_ty = types.error;
    let in_ty = types.input_stream;
    let out_ty = types.output_stream;
    let s_err = stream_error_type(err_ty);

    // Cooperative async `blocking-read`: returns immediately on zero-length reads and enforces a
    // single absolute `io_timeout` across initial readiness wait and any retries on the shared
    // reactor.
    {
        let fac = Arc::clone(factory);
        inst.func_async(
            "[method]input-stream.blocking-read",
            ComponentFuncType::new(
                vec![
                    ("self".into(), ValType::Borrow(in_ty)),
                    ("len".into(), ValType::U64),
                ],
                Some(ValType::result(
                    Some(ValType::list(ValType::U8)),
                    Some(s_err.clone()),
                )),
            ),
            move |mut ctx, args| {
                let fac = Arc::clone(&fac);
                Box::pin(async move {
                    let h = expect_handle(args.first())?;
                    let len = expect_u64(args.get(1))?;
                    let tcp_opt = ctx.with_resources(|res| {
                        let s = res.get_payload::<WasiInputStream>(in_ty, h.table_id)?;
                        Ok(match s {
                            WasiInputStream::Tcp(stream) => Some(Arc::clone(stream)),
                            _ => None,
                        })
                    })?;
                    if let Some(stream) = tcp_opt {
                        let want = len.min(IO_CHUNK_BYTES as u64) as usize;
                        if want == 0 {
                            let val = if stream.is_read_closed() {
                                ComponentVal::err(Some(stream_closed_val()))
                            } else {
                                ComponentVal::ok(Some(ComponentVal::bytes(&[])))
                            };
                            return Ok((ctx, Some(val)));
                        }
                        let deadline = Instant::now() + io_timeout;
                        let outcome = AsyncTcpBlockingReadFuture {
                            stream,
                            want,
                            deadline,
                            io_guard: None,
                            timer: TimerRegistration::new(),
                        }
                        .await;
                        let val = match outcome {
                            AsyncTcpReadOutcome::Data(bytes) => {
                                ComponentVal::ok(Some(ComponentVal::bytes(&bytes)))
                            }
                            AsyncTcpReadOutcome::Closed => {
                                ComponentVal::err(Some(stream_closed_val()))
                            }
                            AsyncTcpReadOutcome::TimedOut => {
                                let (store, resources) = ctx.split();
                                let sync_ctx = NativeHostCallContext::new(store, resources);
                                let se = make_stream_failed(&sync_ctx, err_ty, Errno::TimedOut)?;
                                ComponentVal::err(Some(se))
                            }
                            AsyncTcpReadOutcome::IoError => {
                                let (store, resources) = ctx.split();
                                let sync_ctx = NativeHostCallContext::new(store, resources);
                                let se = make_stream_failed(&sync_ctx, err_ty, Errno::Io)?;
                                ComponentVal::err(Some(se))
                            }
                        };
                        return Ok((ctx, Some(val)));
                    }
                    let val = {
                        let (store, resources) = ctx.split();
                        let mut sync_ctx = NativeHostCallContext::new(store, resources);
                        input_stream_read(
                            &mut sync_ctx,
                            &fac,
                            in_ty,
                            err_ty,
                            h,
                            len,
                            true,
                            io_timeout,
                        )?
                    };
                    Ok((ctx, Some(val)))
                })
            },
        )?;
    }

    // Cooperative async `blocking-write-and-flush`: tracks write progress across polls and awaits
    // writable readiness on the shared `AsyncComponentRuntime` reactor with `io_timeout`.
    {
        let fac = Arc::clone(factory);
        inst.func_async(
            "[method]output-stream.blocking-write-and-flush",
            ComponentFuncType::new(
                vec![
                    ("self".into(), ValType::Borrow(out_ty)),
                    ("contents".into(), ValType::list(ValType::U8)),
                ],
                Some(ValType::result(None, Some(s_err.clone()))),
            ),
            move |mut ctx, args| {
                let fac = Arc::clone(&fac);
                Box::pin(async move {
                    let h = expect_handle(args.first())?;
                    let bytes = args
                        .get(1)
                        .ok_or_else(|| {
                            component_err(ComponentError::canon("missing contents argument"))
                        })?
                        .as_bytes()
                        .map_err(component_err)?;
                    let tcp_opt = ctx.with_resources(|res| {
                        let s = res.get_payload_mut::<WasiOutputStream>(out_ty, h.table_id)?;
                        s.set_write_permit(0);
                        Ok(match s {
                            WasiOutputStream::Tcp { stream, .. } => Some(Arc::clone(stream)),
                            _ => None,
                        })
                    })?;
                    if let Some(stream) = tcp_opt {
                        if stream.is_write_closed() {
                            return Ok((ctx, Some(ComponentVal::err(Some(stream_closed_val())))));
                        }
                        let deadline = Instant::now() + io_timeout;
                        let write_res = AsyncTcpBlockingWriteAndFlushFuture {
                            stream,
                            data: bytes,
                            offset: 0,
                            deadline,
                            io_guard: None,
                            timer: TimerRegistration::new(),
                        }
                        .await;
                        let val = match write_res {
                            Ok(()) => ComponentVal::ok(None),
                            Err(e)
                                if matches!(
                                    e.kind(),
                                    std::io::ErrorKind::BrokenPipe
                                        | std::io::ErrorKind::ConnectionReset
                                        | std::io::ErrorKind::WriteZero
                                ) =>
                            {
                                ComponentVal::err(Some(stream_closed_val()))
                            }
                            Err(e) if e.kind() == std::io::ErrorKind::TimedOut => {
                                let (store, resources) = ctx.split();
                                let sync_ctx = NativeHostCallContext::new(store, resources);
                                let se = make_stream_failed(&sync_ctx, err_ty, Errno::TimedOut)?;
                                ComponentVal::err(Some(se))
                            }
                            Err(_) => {
                                let (store, resources) = ctx.split();
                                let sync_ctx = NativeHostCallContext::new(store, resources);
                                let se = make_stream_failed(&sync_ctx, err_ty, Errno::Io)?;
                                ComponentVal::err(Some(se))
                            }
                        };
                        return Ok((ctx, Some(val)));
                    }
                    let val = {
                        let (store, resources) = ctx.split();
                        let mut sync_ctx = NativeHostCallContext::new(store, resources);
                        output_stream_write(
                            &mut sync_ctx,
                            &fac,
                            out_ty,
                            err_ty,
                            h,
                            &bytes,
                            true,
                            io_timeout,
                        )?
                    };
                    Ok((ctx, Some(val)))
                })
            },
        )?;
    }

    // Cooperative async `blocking-flush`: drains buffered TCP writes on the shared reactor with
    // `io_timeout`.
    {
        inst.func_async(
            "[method]output-stream.blocking-flush",
            ComponentFuncType::new(
                vec![("self".into(), ValType::Borrow(out_ty))],
                Some(ValType::result(None, Some(s_err.clone()))),
            ),
            move |mut ctx, args| {
                Box::pin(async move {
                    let h = expect_handle(args.first())?;
                    let (closed, tcp_stream) = ctx.with_resources(|res| {
                        let s = res.get_payload::<WasiOutputStream>(out_ty, h.table_id)?;
                        let tcp = match s {
                            WasiOutputStream::Tcp { stream, .. } => Some(Arc::clone(stream)),
                            _ => None,
                        };
                        Ok((s.closed(), tcp))
                    })?;
                    if closed {
                        return Ok((ctx, Some(ComponentVal::err(Some(stream_closed_val())))));
                    }
                    if let Some(stream) = tcp_stream {
                        let deadline = Instant::now() + io_timeout;
                        let flush_res = AsyncTcpBlockingFlushFuture {
                            stream,
                            deadline,
                            io_guard: None,
                            timer: TimerRegistration::new(),
                        }
                        .await;
                        let val = match flush_res {
                            Ok(()) => ComponentVal::ok(None),
                            Err(e)
                                if matches!(
                                    e.kind(),
                                    std::io::ErrorKind::BrokenPipe
                                        | std::io::ErrorKind::ConnectionReset
                                        | std::io::ErrorKind::WriteZero
                                ) =>
                            {
                                ComponentVal::err(Some(stream_closed_val()))
                            }
                            Err(e) if e.kind() == std::io::ErrorKind::TimedOut => {
                                let (store, resources) = ctx.split();
                                let sync_ctx = NativeHostCallContext::new(store, resources);
                                let se = make_stream_failed(&sync_ctx, err_ty, Errno::TimedOut)?;
                                ComponentVal::err(Some(se))
                            }
                            Err(_) => {
                                let (store, resources) = ctx.split();
                                let sync_ctx = NativeHostCallContext::new(store, resources);
                                let se = make_stream_failed(&sync_ctx, err_ty, Errno::Io)?;
                                ComponentVal::err(Some(se))
                            }
                        };
                        return Ok((ctx, Some(val)));
                    }
                    Ok((ctx, Some(ComponentVal::ok(None))))
                })
            },
        )?;
    }

    // Cooperative async `blocking-write-zeroes-and-flush`: uses the shared reactor for both
    // 0-byte TCP flushes and multi-chunk zero writes so the executor thread never blocks under
    // TCP backpressure.
    {
        let fac = Arc::clone(factory);
        inst.func_async(
            "[method]output-stream.blocking-write-zeroes-and-flush",
            ComponentFuncType::new(
                vec![
                    ("self".into(), ValType::Borrow(out_ty)),
                    ("len".into(), ValType::U64),
                ],
                Some(ValType::result(None, Some(s_err))),
            ),
            move |mut ctx, args| {
                let fac = Arc::clone(&fac);
                Box::pin(async move {
                    let h = expect_handle(args.first())?;
                    let len = expect_u64(args.get(1))?;
                    if len > MAX_BLOCKING_WRITE_ZEROES {
                        return Err(component_err(ComponentError::limit(format!(
                            "output-stream.blocking-write-zeroes-and-flush length {len} exceeds cap {MAX_BLOCKING_WRITE_ZEROES}"
                        ))));
                    }
                    let tcp_opt = ctx.with_resources(|res| {
                        let s = res.get_payload_mut::<WasiOutputStream>(out_ty, h.table_id)?;
                        s.set_write_permit(0);
                        Ok(match s {
                            WasiOutputStream::Tcp { stream, .. } => Some(Arc::clone(stream)),
                            _ => None,
                        })
                    })?;
                    if let Some(stream) = tcp_opt {
                        if stream.is_write_closed() {
                            return Ok((ctx, Some(ComponentVal::err(Some(stream_closed_val())))));
                        }
                        let deadline = Instant::now() + io_timeout;
                        let write_res = if len == 0 {
                            AsyncTcpBlockingFlushFuture {
                                stream,
                                deadline,
                                io_guard: None,
                                timer: TimerRegistration::new(),
                            }
                            .await
                        } else {
                            let chunk_size = len.min(IO_CHUNK_BYTES as u64) as usize;
                            let mut fut = AsyncTcpBlockingWriteAndFlushFuture {
                                stream,
                                data: vec![0u8; chunk_size],
                                offset: 0,
                                deadline,
                                io_guard: None,
                                timer: TimerRegistration::new(),
                            };
                            let mut rem = len;
                            let mut res = Ok(());
                            while rem > 0 {
                                let step = rem.min(chunk_size as u64) as usize;
                                fut.data.truncate(step);
                                fut.offset = 0;
                                match (&mut fut).await {
                                    Ok(()) => rem -= step as u64,
                                    Err(e) => {
                                        res = Err(e);
                                        break;
                                    }
                                }
                            }
                            res
                        };
                        let val = match write_res {
                            Ok(()) => ComponentVal::ok(None),
                            Err(e)
                                if matches!(
                                    e.kind(),
                                    std::io::ErrorKind::BrokenPipe
                                        | std::io::ErrorKind::ConnectionReset
                                        | std::io::ErrorKind::WriteZero
                                ) =>
                            {
                                ComponentVal::err(Some(stream_closed_val()))
                            }
                            Err(e) if e.kind() == std::io::ErrorKind::TimedOut => {
                                let (store, resources) = ctx.split();
                                let sync_ctx = NativeHostCallContext::new(store, resources);
                                let se = make_stream_failed(&sync_ctx, err_ty, Errno::TimedOut)?;
                                ComponentVal::err(Some(se))
                            }
                            Err(_) => {
                                let (store, resources) = ctx.split();
                                let sync_ctx = NativeHostCallContext::new(store, resources);
                                let se = make_stream_failed(&sync_ctx, err_ty, Errno::Io)?;
                                ComponentVal::err(Some(se))
                            }
                        };
                        return Ok((ctx, Some(val)));
                    }
                    let val = {
                        let (store, resources) = ctx.split();
                        let mut sync_ctx = NativeHostCallContext::new(store, resources);
                        output_stream_write_zeroes(
                            &mut sync_ctx,
                            &fac,
                            out_ty,
                            err_ty,
                            h,
                            len,
                            true,
                            io_timeout,
                        )?
                    };
                    Ok((ctx, Some(val)))
                })
            },
        )?;
    }

    register_io_streams_remaining(linker, factory, types, io_timeout, false)
}

fn register_io_streams_sync_inner<T: 'static>(
    linker: &mut NativeComponentLinker<T>,
    factory: &Arc<BridgeFactory<T>>,
    types: WasiP2Types,
    dtors: &WasiP2Dtors<T>,
    io_timeout: Duration,
) -> Result<()> {
    let inst = linker.instance(WASI_IO_STREAMS);
    inst.resource("error", types.error, NativeResourceDestructor::None)?;
    inst.resource("pollable", types.pollable, dtors.poll.clone())?;
    inst.resource(
        "input-stream",
        types.input_stream,
        dtors.input_stream.clone(),
    )?;
    inst.resource(
        "output-stream",
        types.output_stream,
        dtors.output_stream.clone(),
    )?;
    inst.ty(
        "stream-error",
        ComponentType::Val(stream_error_type(types.error)),
    );
    register_io_streams_remaining(linker, factory, types, io_timeout, true)
}

fn register_io_streams_remaining<T: 'static>(
    linker: &mut NativeComponentLinker<T>,
    factory: &Arc<BridgeFactory<T>>,
    types: WasiP2Types,
    io_timeout: Duration,
    include_blocking_ops: bool,
) -> Result<()> {
    let inst = linker.instance(WASI_IO_STREAMS);
    let err_ty = types.error;
    let poll_ty = types.pollable;
    let in_ty = types.input_stream;
    let out_ty = types.output_stream;
    let s_err = stream_error_type(err_ty);

    for (method, blocking) in [
        ("[method]input-stream.read", false),
        ("[method]input-stream.blocking-read", true),
    ] {
        if blocking && !include_blocking_ops {
            continue;
        }
        let fac = Arc::clone(factory);
        inst.func(
            method,
            ComponentFuncType::new(
                vec![
                    ("self".into(), ValType::Borrow(in_ty)),
                    ("len".into(), ValType::U64),
                ],
                Some(ValType::result(
                    Some(ValType::list(ValType::U8)),
                    Some(s_err.clone()),
                )),
            ),
            move |ctx, args| {
                let h = expect_handle(args.first())?;
                let len = expect_u64(args.get(1))?;
                let val =
                    input_stream_read(ctx, &fac, in_ty, err_ty, h, len, blocking, io_timeout)?;
                Ok(Some(val))
            },
        )?;
    }

    for (method, blocking) in [
        ("[method]input-stream.skip", false),
        ("[method]input-stream.blocking-skip", true),
    ] {
        let fac = Arc::clone(factory);
        inst.func(
            method,
            ComponentFuncType::new(
                vec![
                    ("self".into(), ValType::Borrow(in_ty)),
                    ("len".into(), ValType::U64),
                ],
                Some(ValType::result(Some(ValType::U64), Some(s_err.clone()))),
            ),
            move |ctx, args| {
                let h = expect_handle(args.first())?;
                let len = expect_u64(args.get(1))?;
                let val = match input_stream_read_bytes(
                    ctx, &fac, in_ty, err_ty, h, len, blocking, io_timeout,
                )? {
                    Ok(bytes) => ComponentVal::ok(Some(ComponentVal::U64(bytes.len() as u64))),
                    Err(se) => ComponentVal::err(Some(se)),
                };
                Ok(Some(val))
            },
        )?;
    }

    inst.func(
        "[method]input-stream.subscribe",
        ComponentFuncType::new(
            vec![("self".into(), ValType::Borrow(in_ty))],
            Some(ValType::Own(poll_ty)),
        ),
        move |ctx, args| {
            let h = expect_handle(args.first())?;
            let pollable = ctx.with_resources(|res| {
                let (poll_kind, shared_retain) = {
                    let stream = res.get_payload::<WasiInputStream>(in_ty, h.table_id)?;
                    match stream {
                        WasiInputStream::Stdin { fd, .. } => (
                            WasiPollable::FdRead {
                                fd: *fd,
                                shared: None,
                            },
                            None,
                        ),
                        WasiInputStream::File { shared, .. } => (
                            WasiPollable::FdRead {
                                fd: shared.fd,
                                shared: Some(Arc::clone(shared)),
                            },
                            Some(Arc::clone(shared)),
                        ),
                        WasiInputStream::Memory(_) => (WasiPollable::Immediate, None),
                        WasiInputStream::Tcp(stream) => {
                            (WasiPollable::TcpRead(Arc::clone(stream)), None)
                        }
                    }
                };
                let handle = res.new_host_own(poll_ty, poll_kind)?;
                if let Some(s) = shared_retain {
                    s.retain();
                }
                Ok(handle)
            })?;
            Ok(Some(ComponentVal::Own(pollable)))
        },
    )?;

    {
        let fac = Arc::clone(factory);
        inst.func(
            "[method]output-stream.check-write",
            ComponentFuncType::new(
                vec![("self".into(), ValType::Borrow(out_ty))],
                Some(ValType::result(Some(ValType::U64), Some(s_err.clone()))),
            ),
            move |ctx, args| {
                let h = expect_handle(args.first())?;
                match output_stream_check_write_capacity(ctx, &fac, out_ty, err_ty, h, true)? {
                    Ok(permit) => Ok(Some(ComponentVal::ok(Some(ComponentVal::U64(permit))))),
                    Err(se) => Ok(Some(ComponentVal::err(Some(se)))),
                }
            },
        )?;
    }

    for (method, blocking) in [
        ("[method]output-stream.write", false),
        ("[method]output-stream.blocking-write-and-flush", true),
    ] {
        if blocking && !include_blocking_ops {
            continue;
        }
        let fac = Arc::clone(factory);
        inst.func(
            method,
            ComponentFuncType::new(
                vec![
                    ("self".into(), ValType::Borrow(out_ty)),
                    ("contents".into(), ValType::list(ValType::U8)),
                ],
                Some(ValType::result(None, Some(s_err.clone()))),
            ),
            move |ctx, args| {
                let h = expect_handle(args.first())?;
                let bytes = args
                    .get(1)
                    .ok_or_else(|| {
                        component_err(ComponentError::canon("missing contents argument"))
                    })?
                    .as_bytes()
                    .map_err(component_err)?;
                let res = output_stream_write(
                    ctx, &fac, out_ty, err_ty, h, &bytes, blocking, io_timeout,
                )?;
                Ok(Some(res))
            },
        )?;
    }

    for (method, blocking) in [
        ("[method]output-stream.flush", false),
        ("[method]output-stream.blocking-flush", true),
    ] {
        if blocking && !include_blocking_ops {
            continue;
        }
        inst.func(
            method,
            ComponentFuncType::new(
                vec![("self".into(), ValType::Borrow(out_ty))],
                Some(ValType::result(None, Some(s_err.clone()))),
            ),
            move |ctx, args| {
                let h = expect_handle(args.first())?;
                let (closed, tcp_stream) = ctx.with_resources(|res| {
                    let s = res.get_payload::<WasiOutputStream>(out_ty, h.table_id)?;
                    let tcp = match s {
                        WasiOutputStream::Tcp { stream, .. } => Some(Arc::clone(stream)),
                        _ => None,
                    };
                    Ok((s.closed(), tcp))
                })?;
                if closed {
                    return Ok(Some(ComponentVal::err(Some(stream_closed_val()))));
                }
                if let Some(stream) = tcp_stream {
                    let res = if blocking {
                        stream.flush_blocking(io_timeout)
                    } else {
                        stream.flush_nonblocking()
                    };
                    return match res {
                        Ok(()) => Ok(Some(ComponentVal::ok(None))),
                        Err(e)
                            if matches!(
                                e.kind(),
                                std::io::ErrorKind::BrokenPipe
                                    | std::io::ErrorKind::ConnectionReset
                            ) =>
                        {
                            Ok(Some(ComponentVal::err(Some(stream_closed_val()))))
                        }
                        Err(e) if e.kind() == std::io::ErrorKind::TimedOut => {
                            let se = make_stream_failed(ctx, err_ty, Errno::TimedOut)?;
                            Ok(Some(ComponentVal::err(Some(se))))
                        }
                        Err(_) => {
                            let se = make_stream_failed(ctx, err_ty, Errno::Io)?;
                            Ok(Some(ComponentVal::err(Some(se))))
                        }
                    };
                }
                Ok(Some(ComponentVal::ok(None)))
            },
        )?;
    }

    for (method, blocking) in [
        ("[method]output-stream.write-zeroes", false),
        (
            "[method]output-stream.blocking-write-zeroes-and-flush",
            true,
        ),
    ] {
        if blocking && !include_blocking_ops {
            continue;
        }
        let fac = Arc::clone(factory);
        inst.func(
            method,
            ComponentFuncType::new(
                vec![
                    ("self".into(), ValType::Borrow(out_ty)),
                    ("len".into(), ValType::U64),
                ],
                Some(ValType::result(None, Some(s_err.clone()))),
            ),
            move |ctx, args| {
                let h = expect_handle(args.first())?;
                let len = expect_u64(args.get(1))?;
                let res = output_stream_write_zeroes(
                    ctx, &fac, out_ty, err_ty, h, len, blocking, io_timeout,
                )?;
                Ok(Some(res))
            },
        )?;
    }

    for (method, blocking) in [
        ("[method]output-stream.splice", false),
        ("[method]output-stream.blocking-splice", true),
    ] {
        let fac = Arc::clone(factory);
        inst.func(
            method,
            ComponentFuncType::new(
                vec![
                    ("self".into(), ValType::Borrow(out_ty)),
                    ("src".into(), ValType::Borrow(in_ty)),
                    ("len".into(), ValType::U64),
                ],
                Some(ValType::result(Some(ValType::U64), Some(s_err.clone()))),
            ),
            move |ctx, args| {
                let dst_h = expect_handle(args.first())?;
                let src_h = expect_handle(args.get(1))?;
                let len = expect_u64(args.get(2))?;

                let (dst_is_memory, dst_closed) = ctx.with_resources(|res| {
                    let s = res.get_payload_mut::<WasiOutputStream>(out_ty, dst_h.table_id)?;
                    s.set_write_permit(0);
                    Ok((matches!(s, WasiOutputStream::Memory { .. }), s.closed()))
                })?;
                if dst_closed {
                    return Ok(Some(ComponentVal::err(Some(stream_closed_val()))));
                }

                let mut splice_len = len;
                if splice_len > 0 && (!blocking || dst_is_memory) {
                    match output_stream_check_write_capacity(
                        ctx, &fac, out_ty, err_ty, dst_h, false,
                    )? {
                        Ok(0) => {
                            if blocking && dst_is_memory {
                                let se = make_stream_failed(ctx, err_ty, Errno::NoSpc)?;
                                return Ok(Some(ComponentVal::err(Some(se))));
                            }
                            return Ok(Some(ComponentVal::ok(Some(ComponentVal::U64(0)))));
                        }
                        Ok(avail) => splice_len = splice_len.min(avail),
                        Err(se) => return Ok(Some(ComponentVal::err(Some(se)))),
                    }
                }

                match input_stream_read_bytes(
                    ctx, &fac, in_ty, err_ty, src_h, splice_len, blocking, io_timeout,
                )? {
                    Ok(bytes) => {
                        let count = bytes.len() as u64;
                        if count == 0 {
                            return Ok(Some(ComponentVal::ok(Some(ComponentVal::U64(0)))));
                        }
                        match output_stream_write_raw(
                            ctx, &fac, out_ty, err_ty, dst_h, &bytes, blocking, io_timeout,
                        )? {
                            Ok(()) => Ok(Some(ComponentVal::ok(Some(ComponentVal::U64(count))))),
                            Err(se) => Ok(Some(ComponentVal::err(Some(se)))),
                        }
                    }
                    Err(se) => Ok(Some(ComponentVal::err(Some(se)))),
                }
            },
        )?;
    }

    inst.func(
        "[method]output-stream.subscribe",
        ComponentFuncType::new(
            vec![("self".into(), ValType::Borrow(out_ty))],
            Some(ValType::Own(poll_ty)),
        ),
        move |ctx, args| {
            let h = expect_handle(args.first())?;
            let pollable = ctx.with_resources(|res| {
                let (poll_kind, shared_retain) = {
                    let s = res.get_payload::<WasiOutputStream>(out_ty, h.table_id)?;
                    match s {
                        WasiOutputStream::Stdio { fd, .. } => (
                            WasiPollable::FdWrite {
                                fd: *fd,
                                shared: None,
                            },
                            None,
                        ),
                        WasiOutputStream::FilePositional { shared, .. }
                        | WasiOutputStream::FileAppend { shared, .. } => (
                            WasiPollable::FdWrite {
                                fd: shared.fd,
                                shared: Some(Arc::clone(shared)),
                            },
                            Some(Arc::clone(shared)),
                        ),
                        WasiOutputStream::Memory { .. } => (WasiPollable::Immediate, None),
                        WasiOutputStream::Tcp { stream, .. } => {
                            (WasiPollable::TcpWrite(Arc::clone(stream)), None)
                        }
                    }
                };
                let handle = res.new_host_own(poll_ty, poll_kind)?;
                if let Some(s) = shared_retain {
                    s.retain();
                }
                Ok(handle)
            })?;
            Ok(Some(ComponentVal::Own(pollable)))
        },
    )?;

    Ok(())
}

#[allow(clippy::too_many_arguments)]
fn input_stream_read<T: 'static>(
    ctx: &mut NativeHostCallContext<'_, T>,
    factory: &BridgeFactory<T>,
    in_ty: ResourceTypeId,
    err_ty: ResourceTypeId,
    handle: ResourceHandle,
    len: u64,
    blocking: bool,
    io_timeout: Duration,
) -> Result<ComponentVal> {
    match input_stream_read_bytes(
        ctx, factory, in_ty, err_ty, handle, len, blocking, io_timeout,
    )? {
        Ok(bytes) => Ok(ComponentVal::ok(Some(ComponentVal::bytes(&bytes)))),
        Err(se) => Ok(ComponentVal::err(Some(se))),
    }
}

enum InputStreamSource {
    Fd {
        is_file: bool,
        fd: u32,
        offset: u64,
        closed: bool,
    },
    Memory(Arc<Mutex<MemoryInputStreamBuffer>>),
    Tcp(Arc<SharedTcpStream>),
}

#[allow(clippy::too_many_arguments)]
fn input_stream_read_bytes<T: 'static>(
    ctx: &mut NativeHostCallContext<'_, T>,
    factory: &BridgeFactory<T>,
    in_ty: ResourceTypeId,
    err_ty: ResourceTypeId,
    handle: ResourceHandle,
    len: u64,
    blocking: bool,
    io_timeout: Duration,
) -> Result<std::result::Result<Vec<u8>, ComponentVal>> {
    let source = ctx.with_resources(|res| {
        let stream = res.get_payload::<WasiInputStream>(in_ty, handle.table_id)?;
        Ok(match stream {
            WasiInputStream::Stdin { fd, closed } => InputStreamSource::Fd {
                is_file: false,
                fd: *fd,
                offset: 0,
                closed: *closed,
            },
            WasiInputStream::File {
                shared,
                offset,
                closed,
            } => InputStreamSource::Fd {
                is_file: true,
                fd: shared.fd,
                offset: *offset,
                closed: *closed,
            },
            WasiInputStream::Memory(buf) => InputStreamSource::Memory(Arc::clone(buf)),
            WasiInputStream::Tcp(stream) => InputStreamSource::Tcp(Arc::clone(stream)),
        })
    })?;

    let mut want = len.min(IO_CHUNK_BYTES as u64) as usize;

    match source {
        InputStreamSource::Memory(buf) => {
            let mut g = buf.lock().unwrap_or_else(|e| e.into_inner());
            if g.closed {
                return Ok(Err(stream_closed_val()));
            }
            if want == 0 {
                return Ok(Ok(Vec::new()));
            }
            let avail = g.data.len().saturating_sub(g.cursor);
            if avail == 0 {
                g.closed = true;
                return Ok(Err(stream_closed_val()));
            }
            let take = avail.min(want);
            let start = g.cursor;
            let out = g.data[start..start + take].to_vec();
            g.cursor += take;
            Ok(Ok(out))
        }
        InputStreamSource::Tcp(stream) => {
            if want == 0 {
                return Ok(Ok(Vec::new()));
            }
            let start = Instant::now();
            loop {
                match stream.read_nonblocking(want) {
                    Ok(None) => return Ok(Err(stream_closed_val())),
                    Ok(Some(bytes)) => {
                        if !bytes.is_empty() || !blocking {
                            return Ok(Ok(bytes));
                        }
                        let elapsed = start.elapsed();
                        if elapsed >= io_timeout {
                            return Ok(Err(make_stream_failed(ctx, err_ty, Errno::TimedOut)?));
                        }
                        let wait = io_timeout.saturating_sub(elapsed);
                        let _ = stream.wait_io_blocking(ReactorInterest::READABLE, Some(wait));
                    }
                    Err(_) => return Ok(Err(make_stream_failed(ctx, err_ty, Errno::Io)?)),
                }
            }
        }
        InputStreamSource::Fd {
            is_file,
            fd,
            offset,
            closed,
        } => {
            if closed {
                return Ok(Err(stream_closed_val()));
            }
            if want == 0 {
                return Ok(Ok(Vec::new()));
            }

            if !is_file && !blocking {
                let poll_info = {
                    let (mut store, resources) = ctx.split();
                    let handles = factory.handles_for(&mut store, resources)?;
                    handles.poll_fd_info(&mut store, &factory.get_ctx, fd, false)
                };
                match poll_info {
                    FdPollInfo::NotReady => {
                        return Ok(Ok(Vec::new()));
                    }
                    FdPollInfo::Ready {
                        nbytes: 0,
                        hangup: true,
                        error: Errno::Success,
                    } => {
                        let _ = ctx.with_resources(|res| {
                            let s =
                                res.get_payload_mut::<WasiInputStream>(in_ty, handle.table_id)?;
                            match s {
                                WasiInputStream::Stdin { closed, .. }
                                | WasiInputStream::File { closed, .. } => *closed = true,
                                _ => {}
                            }
                            Ok(())
                        });
                        return Ok(Err(stream_closed_val()));
                    }
                    FdPollInfo::Ready { error, .. } if error != Errno::Success => {
                        return Ok(Err(make_stream_failed(ctx, err_ty, error)?));
                    }
                    FdPollInfo::Ready { nbytes, .. } if nbytes > 0 => {
                        want = want.min(nbytes.min(IO_CHUNK_BYTES as u64) as usize);
                    }
                    FdPollInfo::Ready { .. } => {}
                }
            }

            let read_result = {
                let (mut store, resources) = ctx.split();
                let handles = factory.handles_for(&mut store, resources)?;
                if is_file {
                    handles.fd_pread(&mut store, &factory.get_ctx, fd, want, offset)
                } else {
                    handles.fd_read(&mut store, &factory.get_ctx, fd, want)
                }
            };
            match read_result {
                Ok(bytes) => {
                    if bytes.is_empty() && want > 0 {
                        let _ = ctx.with_resources(|res| {
                            let s =
                                res.get_payload_mut::<WasiInputStream>(in_ty, handle.table_id)?;
                            match s {
                                WasiInputStream::Stdin { closed, .. }
                                | WasiInputStream::File { closed, .. } => *closed = true,
                                _ => {}
                            }
                            Ok(())
                        });
                        return Ok(Err(stream_closed_val()));
                    }
                    if is_file {
                        let n = bytes.len() as u64;
                        let _ = ctx.with_resources(|res| {
                            if let Ok(WasiInputStream::File { offset, .. }) =
                                res.get_payload_mut::<WasiInputStream>(in_ty, handle.table_id)
                            {
                                *offset = offset.saturating_add(n);
                            }
                            Ok(())
                        });
                    }
                    Ok(Ok(bytes))
                }
                Err(Errno::Again) if !blocking => Ok(Ok(Vec::new())),
                Err(errno) => Ok(Err(make_stream_failed(ctx, err_ty, errno)?)),
            }
        }
    }
}

fn output_stream_check_write_capacity<T: 'static>(
    ctx: &mut NativeHostCallContext<'_, T>,
    factory: &BridgeFactory<T>,
    out_ty: ResourceTypeId,
    err_ty: ResourceTypeId,
    handle: ResourceHandle,
    update_permit: bool,
) -> Result<std::result::Result<u64, ComponentVal>> {
    let (fd_opt, closed, mem_avail, tcp_stream) = ctx.with_resources(|res| {
        let s = res.get_payload::<WasiOutputStream>(out_ty, handle.table_id)?;
        let (mem_avail, tcp_stream) = match s {
            WasiOutputStream::Memory { buf, .. } => {
                let g = buf.lock().unwrap_or_else(|e| e.into_inner());
                (Some(g.max_bytes.saturating_sub(g.data.len()) as u64), None)
            }
            WasiOutputStream::Tcp { stream, .. } => (None, Some(Arc::clone(stream))),
            _ => (None, None),
        };
        Ok((s.fd(), s.closed(), mem_avail, tcp_stream))
    })?;
    if closed {
        return Ok(Err(stream_closed_val()));
    }
    if let Some(stream) = tcp_stream {
        return match stream.check_write() {
            Ok(avail) => {
                let permit = avail.min(IO_CHUNK_BYTES as u64);
                if update_permit {
                    ctx.with_resources(|res| {
                        let s = res.get_payload_mut::<WasiOutputStream>(out_ty, handle.table_id)?;
                        s.set_write_permit(permit);
                        Ok(())
                    })?;
                }
                Ok(Ok(permit))
            }
            Err(e)
                if matches!(
                    e.kind(),
                    std::io::ErrorKind::BrokenPipe | std::io::ErrorKind::ConnectionReset
                ) =>
            {
                let _ = ctx.with_resources(|res| {
                    let s = res.get_payload_mut::<WasiOutputStream>(out_ty, handle.table_id)?;
                    s.set_closed();
                    Ok(())
                });
                Ok(Err(stream_closed_val()))
            }
            Err(_) => {
                if update_permit {
                    let _ = ctx.with_resources(|res| {
                        let s = res.get_payload_mut::<WasiOutputStream>(out_ty, handle.table_id)?;
                        s.set_write_permit(0);
                        Ok(())
                    });
                }
                let se = make_stream_failed(ctx, err_ty, Errno::Io)?;
                Ok(Err(se))
            }
        };
    }
    if let Some(avail) = mem_avail {
        let permit = avail.min(IO_CHUNK_BYTES as u64);
        if update_permit {
            ctx.with_resources(|res| {
                let s = res.get_payload_mut::<WasiOutputStream>(out_ty, handle.table_id)?;
                s.set_write_permit(permit);
                Ok(())
            })?;
        }
        return Ok(Ok(permit));
    }
    let fd = fd_opt.expect("stdio/file output stream must have fd");
    let info = {
        let (mut store, resources) = ctx.split();
        let handles = factory.handles_for(&mut store, resources)?;
        handles.poll_fd_info(&mut store, &factory.get_ctx, fd, true)
    };
    match info {
        FdPollInfo::NotReady => {
            if update_permit {
                let _ = ctx.with_resources(|res| {
                    let s = res.get_payload_mut::<WasiOutputStream>(out_ty, handle.table_id)?;
                    s.set_write_permit(0);
                    Ok(())
                });
            }
            Ok(Ok(0))
        }
        FdPollInfo::Ready {
            hangup: true,
            error: Errno::Success,
            ..
        }
        | FdPollInfo::Ready {
            error: Errno::Pipe, ..
        } => {
            let _ = ctx.with_resources(|res| {
                let s = res.get_payload_mut::<WasiOutputStream>(out_ty, handle.table_id)?;
                s.set_closed();
                Ok(())
            });
            Ok(Err(stream_closed_val()))
        }
        FdPollInfo::Ready { error, .. } if error != Errno::Success => {
            if update_permit {
                let _ = ctx.with_resources(|res| {
                    let s = res.get_payload_mut::<WasiOutputStream>(out_ty, handle.table_id)?;
                    s.set_write_permit(0);
                    Ok(())
                });
            }
            let se = make_stream_failed(ctx, err_ty, error)?;
            Ok(Err(se))
        }
        FdPollInfo::Ready { nbytes, .. } => {
            let permit = nbytes.min(IO_CHUNK_BYTES as u64);
            if update_permit {
                ctx.with_resources(|res| {
                    let s = res.get_payload_mut::<WasiOutputStream>(out_ty, handle.table_id)?;
                    s.set_write_permit(permit);
                    Ok(())
                })?;
            }
            Ok(Ok(permit))
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn output_stream_write<T: 'static>(
    ctx: &mut NativeHostCallContext<'_, T>,
    factory: &BridgeFactory<T>,
    out_ty: ResourceTypeId,
    err_ty: ResourceTypeId,
    handle: ResourceHandle,
    bytes: &[u8],
    blocking: bool,
    io_timeout: Duration,
) -> Result<ComponentVal> {
    let req_len = bytes.len() as u64;
    if !blocking {
        ctx.with_resources(|res| {
            let s = res.get_payload_mut::<WasiOutputStream>(out_ty, handle.table_id)?;
            let permit = s.write_permit();
            if req_len > permit {
                return Err(ComponentError::canon(format!(
                    "output-stream.write length {req_len} exceeds check-write permit {permit}"
                )));
            }
            s.set_write_permit(permit - req_len);
            Ok(())
        })?;
    } else {
        let _ = ctx.with_resources(|res| {
            let s = res.get_payload_mut::<WasiOutputStream>(out_ty, handle.table_id)?;
            s.set_write_permit(0);
            Ok(())
        });
    }
    match output_stream_write_raw(
        ctx, factory, out_ty, err_ty, handle, bytes, blocking, io_timeout,
    )? {
        Ok(()) => Ok(ComponentVal::ok(None)),
        Err(se) => Ok(ComponentVal::err(Some(se))),
    }
}

#[allow(clippy::too_many_arguments)]
fn output_stream_write_zeroes<T: 'static>(
    ctx: &mut NativeHostCallContext<'_, T>,
    factory: &BridgeFactory<T>,
    out_ty: ResourceTypeId,
    err_ty: ResourceTypeId,
    handle: ResourceHandle,
    len: u64,
    blocking: bool,
    io_timeout: Duration,
) -> Result<ComponentVal> {
    if !blocking {
        ctx.with_resources(|res| {
            let s = res.get_payload_mut::<WasiOutputStream>(out_ty, handle.table_id)?;
            let permit = s.write_permit();
            if len > permit {
                return Err(ComponentError::canon(format!(
                    "output-stream.write-zeroes length {len} exceeds check-write permit {permit}"
                )));
            }
            s.set_write_permit(permit - len);
            Ok(())
        })?;
    } else {
        if len > MAX_BLOCKING_WRITE_ZEROES {
            return Err(component_err(ComponentError::limit(format!(
                "output-stream.blocking-write-zeroes-and-flush length {len} exceeds cap {MAX_BLOCKING_WRITE_ZEROES}"
            ))));
        }
        let _ = ctx.with_resources(|res| {
            let s = res.get_payload_mut::<WasiOutputStream>(out_ty, handle.table_id)?;
            s.set_write_permit(0);
            Ok(())
        });
    }

    if len == 0 {
        return match output_stream_write_raw(
            ctx,
            factory,
            out_ty,
            err_ty,
            handle,
            &[],
            blocking,
            io_timeout,
        )? {
            Ok(()) => Ok(ComponentVal::ok(None)),
            Err(se) => Ok(ComponentVal::err(Some(se))),
        };
    }

    let chunk_size = len.min(IO_CHUNK_BYTES as u64) as usize;
    let zero_buf = vec![0u8; chunk_size];
    let mut rem = len;
    while rem > 0 {
        let step = rem.min(chunk_size as u64) as usize;
        match output_stream_write_raw(
            ctx,
            factory,
            out_ty,
            err_ty,
            handle,
            &zero_buf[..step],
            blocking,
            io_timeout,
        )? {
            Ok(()) => rem -= step as u64,
            Err(se) => return Ok(ComponentVal::err(Some(se))),
        }
    }
    Ok(ComponentVal::ok(None))
}

enum OutputStreamTarget {
    Fd {
        kind: u8,
        fd: u32,
        offset: u64,
        closed: bool,
    },
    Memory(Arc<Mutex<MemoryOutputStreamBuffer>>),
    Tcp(Arc<SharedTcpStream>),
}

#[allow(clippy::too_many_arguments)]
fn output_stream_write_raw<T: 'static>(
    ctx: &mut NativeHostCallContext<'_, T>,
    factory: &BridgeFactory<T>,
    out_ty: ResourceTypeId,
    err_ty: ResourceTypeId,
    handle: ResourceHandle,
    bytes: &[u8],
    blocking: bool,
    io_timeout: Duration,
) -> Result<std::result::Result<(), ComponentVal>> {
    let target = ctx.with_resources(|res| {
        let s = res.get_payload::<WasiOutputStream>(out_ty, handle.table_id)?;
        Ok(match s {
            WasiOutputStream::Stdio { fd, closed, .. } => OutputStreamTarget::Fd {
                kind: 0,
                fd: *fd,
                offset: 0,
                closed: *closed,
            },
            WasiOutputStream::FilePositional {
                shared,
                offset,
                closed,
                ..
            } => OutputStreamTarget::Fd {
                kind: 1,
                fd: shared.fd,
                offset: *offset,
                closed: *closed,
            },
            WasiOutputStream::FileAppend { shared, closed, .. } => OutputStreamTarget::Fd {
                kind: 2,
                fd: shared.fd,
                offset: 0,
                closed: *closed,
            },
            WasiOutputStream::Memory { buf, .. } => OutputStreamTarget::Memory(Arc::clone(buf)),
            WasiOutputStream::Tcp { stream, .. } => OutputStreamTarget::Tcp(Arc::clone(stream)),
        })
    })?;

    match target {
        OutputStreamTarget::Memory(buf) => {
            let mut g = buf.lock().unwrap_or_else(|e| e.into_inner());
            if g.closed {
                return Ok(Err(stream_closed_val()));
            }
            if g.data.len().saturating_add(bytes.len()) > g.max_bytes {
                drop(g);
                return Ok(Err(make_stream_failed(ctx, err_ty, Errno::NoSpc)?));
            }
            g.data.extend_from_slice(bytes);
            Ok(Ok(()))
        }
        OutputStreamTarget::Tcp(stream) => {
            if stream.is_write_closed() {
                return Ok(Err(stream_closed_val()));
            }
            if bytes.is_empty() {
                if blocking {
                    match stream.flush_blocking(io_timeout) {
                        Ok(()) => return Ok(Ok(())),
                        Err(e)
                            if matches!(
                                e.kind(),
                                std::io::ErrorKind::BrokenPipe
                                    | std::io::ErrorKind::ConnectionReset
                            ) =>
                        {
                            return Ok(Err(stream_closed_val()));
                        }
                        Err(e) if e.kind() == std::io::ErrorKind::TimedOut => {
                            return Ok(Err(make_stream_failed(ctx, err_ty, Errno::TimedOut)?));
                        }
                        Err(_) => return Ok(Err(make_stream_failed(ctx, err_ty, Errno::Io)?)),
                    }
                }
                return Ok(Ok(()));
            }
            let res = if blocking {
                stream.write_all_blocking(bytes, io_timeout)
            } else {
                stream.write_nonblocking(bytes)
            };
            match res {
                Ok(()) => Ok(Ok(())),
                Err(e)
                    if matches!(
                        e.kind(),
                        std::io::ErrorKind::BrokenPipe | std::io::ErrorKind::ConnectionReset
                    ) =>
                {
                    Ok(Err(stream_closed_val()))
                }
                Err(e) if e.kind() == std::io::ErrorKind::TimedOut => {
                    Ok(Err(make_stream_failed(ctx, err_ty, Errno::TimedOut)?))
                }
                Err(_) => Ok(Err(make_stream_failed(ctx, err_ty, Errno::Io)?)),
            }
        }
        OutputStreamTarget::Fd {
            kind,
            fd,
            offset,
            closed,
        } => {
            if closed {
                return Ok(Err(stream_closed_val()));
            }
            if bytes.is_empty() {
                return Ok(Ok(()));
            }
            let write_res = {
                let (mut store, resources) = ctx.split();
                let handles = factory.handles_for(&mut store, resources)?;
                match kind {
                    1 => handles.fd_pwrite_all(&mut store, &factory.get_ctx, fd, bytes, offset),
                    2 => handles.fd_append_all(&mut store, &factory.get_ctx, fd, bytes),
                    _ => handles.fd_write_all(&mut store, &factory.get_ctx, fd, bytes),
                }
            };
            match write_res {
                Ok(written) => {
                    if kind == 1 {
                        let _ = ctx.with_resources(|res| {
                            if let Ok(WasiOutputStream::FilePositional { offset, .. }) =
                                res.get_payload_mut::<WasiOutputStream>(out_ty, handle.table_id)
                            {
                                *offset = offset.saturating_add(written as u64);
                            }
                            Ok(())
                        });
                    }
                    Ok(Ok(()))
                }
                Err(Errno::Pipe) => {
                    let _ = ctx.with_resources(|res| {
                        let s = res.get_payload_mut::<WasiOutputStream>(out_ty, handle.table_id)?;
                        s.set_closed();
                        Ok(())
                    });
                    Ok(Err(stream_closed_val()))
                }
                Err(errno) => {
                    let _ = ctx.with_resources(|res| {
                        let s = res.get_payload_mut::<WasiOutputStream>(out_ty, handle.table_id)?;
                        s.set_write_permit(0);
                        Ok(())
                    });
                    Ok(Err(make_stream_failed(ctx, err_ty, errno)?))
                }
            }
        }
    }
}

fn stream_closed_val() -> ComponentVal {
    ComponentVal::variant(1, "closed", None)
}

fn make_stream_failed<T>(
    ctx: &NativeHostCallContext<'_, T>,
    err_ty: ResourceTypeId,
    errno: Errno,
) -> Result<ComponentVal> {
    let err_handle = ctx.with_resources(|res| {
        res.new_host_own(
            err_ty,
            WasiErrorResource {
                message: format!("WASI I/O error: {errno}"),
                errno: Some(errno),
            },
        )
    })?;
    Ok(ComponentVal::variant(
        0,
        "last-operation-failed",
        Some(ComponentVal::Own(err_handle)),
    ))
}

fn register_clocks<T: 'static>(
    linker: &mut NativeComponentLinker<T>,
    factory: &Arc<BridgeFactory<T>>,
    types: WasiP2Types,
    dtors: &WasiP2Dtors<T>,
) -> Result<()> {
    // wasi:clocks/wall-clock@0.2.0
    {
        let wall = linker.instance(WASI_CLOCKS_WALL);
        wall.ty("datetime", ComponentType::Val(datetime_type()));
        {
            let fac = Arc::clone(factory);
            wall.func(
                "now",
                ComponentFuncType::new(vec![], Some(datetime_type())),
                move |ctx, _args| {
                    let (mut store, resources) = ctx.split();
                    let handles = fac.handles_for(&mut store, resources)?;
                    let ns = handles.clock_time(&mut store, &fac.get_ctx, ClockId::Realtime)?;
                    Ok(Some(ns_to_datetime_val(ns)))
                },
            )?;
        }
        {
            let fac = Arc::clone(factory);
            wall.func(
                "resolution",
                ComponentFuncType::new(vec![], Some(datetime_type())),
                move |ctx, _args| {
                    let (mut store, resources) = ctx.split();
                    let handles = fac.handles_for(&mut store, resources)?;
                    let ns = handles.clock_res(&mut store, &fac.get_ctx, ClockId::Realtime)?;
                    Ok(Some(ns_to_datetime_val(ns)))
                },
            )?;
        }
    }

    // wasi:clocks/monotonic-clock@0.2.0
    {
        let mono = linker.instance(WASI_CLOCKS_MONOTONIC);
        mono.resource("pollable", types.pollable, dtors.poll.clone())?;
        mono.ty("instant", ComponentType::Val(ValType::U64));
        mono.ty("duration", ComponentType::Val(ValType::U64));
        let poll_ty = types.pollable;

        {
            let fac = Arc::clone(factory);
            mono.func(
                "now",
                ComponentFuncType::new(vec![], Some(ValType::U64)),
                move |ctx, _args| {
                    let (mut store, resources) = ctx.split();
                    let handles = fac.handles_for(&mut store, resources)?;
                    let ns = handles.clock_time(&mut store, &fac.get_ctx, ClockId::Monotonic)?;
                    Ok(Some(ComponentVal::U64(ns)))
                },
            )?;
        }
        {
            let fac = Arc::clone(factory);
            mono.func(
                "resolution",
                ComponentFuncType::new(vec![], Some(ValType::U64)),
                move |ctx, _args| {
                    let (mut store, resources) = ctx.split();
                    let handles = fac.handles_for(&mut store, resources)?;
                    let ns = handles.clock_res(&mut store, &fac.get_ctx, ClockId::Monotonic)?;
                    Ok(Some(ComponentVal::U64(ns)))
                },
            )?;
        }
        mono.func(
            "subscribe-instant",
            ComponentFuncType::new(
                vec![("when".into(), ValType::U64)],
                Some(ValType::Own(poll_ty)),
            ),
            move |ctx, args| {
                let when_ns = expect_u64(args.first())?;
                let h = ctx.with_resources(|res| {
                    res.new_host_own(poll_ty, WasiPollable::MonotonicDeadline { when_ns })
                })?;
                Ok(Some(ComponentVal::Own(h)))
            },
        )?;
        {
            let fac = Arc::clone(factory);
            mono.func(
                "subscribe-duration",
                ComponentFuncType::new(
                    vec![("when".into(), ValType::U64)],
                    Some(ValType::Own(poll_ty)),
                ),
                move |ctx, args| {
                    let dur = expect_u64(args.first())?;
                    let now = {
                        let (mut store, resources) = ctx.split();
                        let handles = fac.handles_for(&mut store, resources)?;
                        handles.clock_time(&mut store, &fac.get_ctx, ClockId::Monotonic)?
                    };
                    let when_ns = now.saturating_add(dur);
                    let h = ctx.with_resources(|res| {
                        let p = if dur == 0 {
                            WasiPollable::Immediate
                        } else {
                            WasiPollable::MonotonicDeadline { when_ns }
                        };
                        res.new_host_own(poll_ty, p)
                    })?;
                    Ok(Some(ComponentVal::Own(h)))
                },
            )?;
        }
    }

    Ok(())
}

fn register_random<T: 'static>(
    linker: &mut NativeComponentLinker<T>,
    factory: &Arc<BridgeFactory<T>>,
) -> Result<()> {
    let rand = linker.instance(WASI_RANDOM);
    {
        let fac = Arc::clone(factory);
        rand.func(
            "get-random-bytes",
            ComponentFuncType::new(
                vec![("len".into(), ValType::U64)],
                Some(ValType::list(ValType::U8)),
            ),
            move |ctx, args| {
                let len = usize::try_from(expect_u64(args.first())?).map_err(|_| {
                    component_err(ComponentError::limit("random byte length overflow"))
                })?;
                let (mut store, resources) = ctx.split();
                let handles = fac.handles_for(&mut store, resources)?;
                let bytes = handles.random_bytes(&mut store, &fac.get_ctx, len)?;
                Ok(Some(ComponentVal::bytes(&bytes)))
            },
        )?;
    }
    {
        let fac = Arc::clone(factory);
        rand.func(
            "get-random-u64",
            ComponentFuncType::new(vec![], Some(ValType::U64)),
            move |ctx, _args| {
                let (mut store, resources) = ctx.split();
                let handles = fac.handles_for(&mut store, resources)?;
                let bytes = handles.random_bytes(&mut store, &fac.get_ctx, 8)?;
                let v = u64::from_le_bytes(bytes.try_into().unwrap());
                Ok(Some(ComponentVal::U64(v)))
            },
        )?;
    }
    Ok(())
}

fn splitmix64_next(state: &AtomicU64) -> u64 {
    let mut z = state.fetch_add(0x9e37_79b9_7f4a_7c15, Ordering::Relaxed);
    z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
    z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
    z ^ (z >> 31)
}

fn register_random_insecure<T: 'static>(
    linker: &mut NativeComponentLinker<T>,
    factory: &Arc<BridgeFactory<T>>,
) -> Result<()> {
    // Seed state lazily per component instance / Store (via `BridgeFactory::entry_for`) from that
    // Store's own `WasiHostCtx` random source so independent Stores sharing one linker never share
    // seeds or PRNG sequences.

    // wasi:random/insecure@0.2.0
    {
        let inst = linker.instance(WASI_RANDOM_INSECURE);
        {
            let fac = Arc::clone(factory);
            inst.func(
                "get-insecure-random-bytes",
                ComponentFuncType::new(
                    vec![("len".into(), ValType::U64)],
                    Some(ValType::list(ValType::U8)),
                ),
                move |ctx, args| {
                    let len = usize::try_from(expect_u64(args.first())?).map_err(|_| {
                        component_err(ComponentError::limit("random byte length overflow"))
                    })?;
                    if len > MAX_RANDOM_BYTES {
                        return Err(component_err(ComponentError::limit(format!(
                            "random byte length {len} exceeds cap {MAX_RANDOM_BYTES}"
                        ))));
                    }
                    let (mut store, resources) = ctx.split();
                    let (handles, rand_state) = fac.entry_for(&mut store, resources)?;
                    let st = &rand_state.prng_state;
                    if st.load(Ordering::Relaxed) == 0 {
                        let seed_bytes = handles.random_bytes(&mut store, &fac.get_ctx, 8)?;
                        let seed = u64::from_le_bytes(seed_bytes.try_into().unwrap()) | 1;
                        let _ = st.compare_exchange(0, seed, Ordering::AcqRel, Ordering::Acquire);
                    }
                    let mut out = Vec::with_capacity(len);
                    while out.len() < len {
                        let word = splitmix64_next(st).to_le_bytes();
                        let take = (len - out.len()).min(8);
                        out.extend_from_slice(&word[..take]);
                    }
                    Ok(Some(ComponentVal::bytes(&out)))
                },
            )?;
        }
        {
            let fac = Arc::clone(factory);
            inst.func(
                "get-insecure-random-u64",
                ComponentFuncType::new(vec![], Some(ValType::U64)),
                move |ctx, _args| {
                    let (mut store, resources) = ctx.split();
                    let (handles, rand_state) = fac.entry_for(&mut store, resources)?;
                    let st = &rand_state.prng_state;
                    if st.load(Ordering::Relaxed) == 0 {
                        let seed_bytes = handles.random_bytes(&mut store, &fac.get_ctx, 8)?;
                        let seed = u64::from_le_bytes(seed_bytes.try_into().unwrap()) | 1;
                        let _ = st.compare_exchange(0, seed, Ordering::AcqRel, Ordering::Acquire);
                    }
                    Ok(Some(ComponentVal::U64(splitmix64_next(st))))
                },
            )?;
        }
    }

    // wasi:random/insecure-seed@0.2.0
    {
        let inst = linker.instance(WASI_RANDOM_INSECURE_SEED);
        let fac = Arc::clone(factory);
        inst.func(
            "insecure-seed",
            ComponentFuncType::new(
                vec![],
                Some(ValType::Tuple(vec![ValType::U64, ValType::U64])),
            ),
            move |ctx, _args| {
                let (mut store, resources) = ctx.split();
                let (handles, rand_state) = fac.entry_for(&mut store, resources)?;
                let mut guard = rand_state.seeded.lock().unwrap_or_else(|e| e.into_inner());
                let (a, b) = if let Some(pair) = *guard {
                    pair
                } else {
                    let bytes = handles.random_bytes(&mut store, &fac.get_ctx, 16)?;
                    let lo = u64::from_le_bytes(bytes[0..8].try_into().unwrap());
                    let hi = u64::from_le_bytes(bytes[8..16].try_into().unwrap());
                    *guard = Some((lo, hi));
                    (lo, hi)
                };
                Ok(Some(ComponentVal::Tuple(vec![
                    ComponentVal::U64(a),
                    ComponentVal::U64(b),
                ])))
            },
        )?;
    }

    Ok(())
}

struct TerminalResource;

fn register_cli_terminals<T: 'static>(
    linker: &mut NativeComponentLinker<T>,
    config: &WasiP2Config,
) -> Result<()> {
    let term_in_ty = fresh_resource_type_id();
    let term_out_ty = fresh_resource_type_id();

    // wasi:cli/terminal-input@0.2.0
    {
        let inst = linker.instance(WASI_CLI_TERMINAL_INPUT);
        inst.resource("terminal-input", term_in_ty, NativeResourceDestructor::None)?;
    }
    // wasi:cli/terminal-output@0.2.0
    {
        let inst = linker.instance(WASI_CLI_TERMINAL_OUTPUT);
        inst.resource(
            "terminal-output",
            term_out_ty,
            NativeResourceDestructor::None,
        )?;
    }

    let detect = config.detect_host_terminals;
    let stdin_override = config.terminal_stdin;
    let stdout_override = config.terminal_stdout;
    let stderr_override = config.terminal_stderr;

    // wasi:cli/terminal-stdin@0.2.0
    {
        let inst = linker.instance(WASI_CLI_TERMINAL_STDIN);
        inst.resource("terminal-input", term_in_ty, NativeResourceDestructor::None)?;
        inst.func(
            "get-terminal-stdin",
            ComponentFuncType::new(vec![], Some(ValType::option(ValType::Own(term_in_ty)))),
            move |ctx, _args| {
                let is_tty =
                    stdin_override.unwrap_or_else(|| detect && std::io::stdin().is_terminal());
                if is_tty {
                    let h =
                        ctx.with_resources(|res| res.new_host_own(term_in_ty, TerminalResource))?;
                    Ok(Some(ComponentVal::some(ComponentVal::Own(h))))
                } else {
                    Ok(Some(ComponentVal::none()))
                }
            },
        )?;
    }

    // wasi:cli/terminal-stdout@0.2.0
    {
        let inst = linker.instance(WASI_CLI_TERMINAL_STDOUT);
        inst.resource(
            "terminal-output",
            term_out_ty,
            NativeResourceDestructor::None,
        )?;
        inst.func(
            "get-terminal-stdout",
            ComponentFuncType::new(vec![], Some(ValType::option(ValType::Own(term_out_ty)))),
            move |ctx, _args| {
                let is_tty =
                    stdout_override.unwrap_or_else(|| detect && std::io::stdout().is_terminal());
                if is_tty {
                    let h =
                        ctx.with_resources(|res| res.new_host_own(term_out_ty, TerminalResource))?;
                    Ok(Some(ComponentVal::some(ComponentVal::Own(h))))
                } else {
                    Ok(Some(ComponentVal::none()))
                }
            },
        )?;
    }

    // wasi:cli/terminal-stderr@0.2.0
    {
        let inst = linker.instance(WASI_CLI_TERMINAL_STDERR);
        inst.resource(
            "terminal-output",
            term_out_ty,
            NativeResourceDestructor::None,
        )?;
        inst.func(
            "get-terminal-stderr",
            ComponentFuncType::new(vec![], Some(ValType::option(ValType::Own(term_out_ty)))),
            move |ctx, _args| {
                let is_tty =
                    stderr_override.unwrap_or_else(|| detect && std::io::stderr().is_terminal());
                if is_tty {
                    let h =
                        ctx.with_resources(|res| res.new_host_own(term_out_ty, TerminalResource))?;
                    Ok(Some(ComponentVal::some(ComponentVal::Own(h))))
                } else {
                    Ok(Some(ComponentVal::none()))
                }
            },
        )?;
    }

    Ok(())
}

fn register_cli<T: 'static>(
    linker: &mut NativeComponentLinker<T>,
    factory: &Arc<BridgeFactory<T>>,
    types: WasiP2Types,
    dtors: &WasiP2Dtors<T>,
) -> Result<()> {
    // wasi:cli/environment@0.2.0
    {
        let env = linker.instance(WASI_CLI_ENVIRONMENT);
        {
            let fac = Arc::clone(factory);
            env.func(
                "get-environment",
                ComponentFuncType::new(
                    vec![],
                    Some(ValType::list(ValType::Tuple(vec![
                        ValType::String,
                        ValType::String,
                    ]))),
                ),
                move |ctx, _args| {
                    let (mut store, resources) = ctx.split();
                    let handles = fac.handles_for(&mut store, resources)?;
                    let pairs = handles.get_environment(&mut store, &fac.get_ctx)?;
                    let vals = pairs
                        .into_iter()
                        .map(|(k, v)| {
                            ComponentVal::Tuple(vec![
                                ComponentVal::String(k),
                                ComponentVal::String(v),
                            ])
                        })
                        .collect();
                    Ok(Some(ComponentVal::List(vals)))
                },
            )?;
        }
        {
            let fac = Arc::clone(factory);
            env.func(
                "get-arguments",
                ComponentFuncType::new(vec![], Some(ValType::list(ValType::String))),
                move |ctx, _args| {
                    let (mut store, resources) = ctx.split();
                    let handles = fac.handles_for(&mut store, resources)?;
                    let items = handles.get_arguments(&mut store, &fac.get_ctx)?;
                    Ok(Some(ComponentVal::List(
                        items.into_iter().map(ComponentVal::String).collect(),
                    )))
                },
            )?;
        }
        env.func(
            "initial-cwd",
            ComponentFuncType::new(vec![], Some(ValType::option(ValType::String))),
            |_ctx, _args| Ok(Some(ComponentVal::none())),
        )?;
    }

    // wasi:cli/exit@0.2.0 (including additive 0.2.12 `exit-with-code`)
    {
        let exit = linker.instance(WASI_CLI_EXIT);
        {
            let fac = Arc::clone(factory);
            exit.func(
                "exit",
                ComponentFuncType::new(vec![("status".into(), ValType::result(None, None))], None),
                move |ctx, args| {
                    let code = match args.first() {
                        Some(ComponentVal::Result(Ok(_))) => 0,
                        Some(ComponentVal::Result(Err(_))) => 1,
                        _ => {
                            return Err(component_err(ComponentError::canon(
                                "exit expected result<_, _>",
                            )));
                        }
                    };
                    let (mut store, resources) = ctx.split();
                    let handles = fac.handles_for(&mut store, resources)?;
                    Err(handles.proc_exit(&mut store, &fac.get_ctx, code))
                },
            )?;
        }
        {
            let fac = Arc::clone(factory);
            exit.func(
                "exit-with-code",
                ComponentFuncType::new(vec![("status-code".into(), ValType::U8)], None),
                move |ctx, args| {
                    let code = match args.first() {
                        Some(ComponentVal::U8(c)) => i32::from(*c),
                        _ => {
                            return Err(component_err(ComponentError::canon(
                                "exit-with-code expected u8",
                            )));
                        }
                    };
                    let (mut store, resources) = ctx.split();
                    let handles = fac.handles_for(&mut store, resources)?;
                    Err(handles.proc_exit(&mut store, &fac.get_ctx, code))
                },
            )?;
        }
    }

    // wasi:cli/stdin@0.2.0
    {
        let stdin = linker.instance(WASI_CLI_STDIN);
        stdin.resource(
            "input-stream",
            types.input_stream,
            dtors.input_stream.clone(),
        )?;
        let in_ty = types.input_stream;
        stdin.func(
            "get-stdin",
            ComponentFuncType::new(vec![], Some(ValType::Own(in_ty))),
            move |ctx, _args| {
                let h = ctx.with_resources(|res| {
                    res.new_host_own(
                        in_ty,
                        WasiInputStream::Stdin {
                            fd: 0,
                            closed: false,
                        },
                    )
                })?;
                Ok(Some(ComponentVal::Own(h)))
            },
        )?;
    }

    // wasi:cli/stdout@0.2.0
    {
        let stdout = linker.instance(WASI_CLI_STDOUT);
        stdout.resource(
            "output-stream",
            types.output_stream,
            dtors.output_stream.clone(),
        )?;
        let out_ty = types.output_stream;
        stdout.func(
            "get-stdout",
            ComponentFuncType::new(vec![], Some(ValType::Own(out_ty))),
            move |ctx, _args| {
                let h = ctx.with_resources(|res| {
                    res.new_host_own(
                        out_ty,
                        WasiOutputStream::Stdio {
                            fd: 1,
                            closed: false,
                            write_permit: 0,
                        },
                    )
                })?;
                Ok(Some(ComponentVal::Own(h)))
            },
        )?;
    }

    // wasi:cli/stderr@0.2.0
    {
        let stderr = linker.instance(WASI_CLI_STDERR);
        stderr.resource(
            "output-stream",
            types.output_stream,
            dtors.output_stream.clone(),
        )?;
        let out_ty = types.output_stream;
        stderr.func(
            "get-stderr",
            ComponentFuncType::new(vec![], Some(ValType::Own(out_ty))),
            move |ctx, _args| {
                let h = ctx.with_resources(|res| {
                    res.new_host_own(
                        out_ty,
                        WasiOutputStream::Stdio {
                            fd: 2,
                            closed: false,
                            write_permit: 0,
                        },
                    )
                })?;
                Ok(Some(ComponentVal::Own(h)))
            },
        )?;
    }

    Ok(())
}

fn register_filesystem<T: 'static>(
    linker: &mut NativeComponentLinker<T>,
    factory: &Arc<BridgeFactory<T>>,
    types: WasiP2Types,
    dtors: &WasiP2Dtors<T>,
) -> Result<()> {
    let desc_ty = types.descriptor;
    let dir_stream_ty = types.directory_entry_stream;
    let in_ty = types.input_stream;
    let out_ty = types.output_stream;
    let err_ty = types.error;
    let err_code_ty = error_code_enum();

    // wasi:filesystem/types@0.2.0
    {
        let fs_types = linker.instance(WASI_FILESYSTEM_TYPES);
        fs_types.resource("descriptor", desc_ty, dtors.descriptor.clone())?;
        fs_types.resource(
            "directory-entry-stream",
            dir_stream_ty,
            dtors.dir_stream.clone(),
        )?;
        fs_types.resource("input-stream", in_ty, dtors.input_stream.clone())?;
        fs_types.resource("output-stream", out_ty, dtors.output_stream.clone())?;
        fs_types.resource("error", err_ty, NativeResourceDestructor::None)?;
        fs_types.ty("datetime", ComponentType::Val(datetime_type()));
        fs_types.ty("filesize", ComponentType::Val(ValType::U64));
        fs_types.ty("link-count", ComponentType::Val(ValType::U64));
        fs_types.ty(
            "descriptor-type",
            ComponentType::Val(descriptor_type_enum()),
        );
        fs_types.ty(
            "descriptor-flags",
            ComponentType::Val(descriptor_flags_type()),
        );
        fs_types.ty("path-flags", ComponentType::Val(path_flags_type()));
        fs_types.ty("open-flags", ComponentType::Val(open_flags_type()));
        fs_types.ty("error-code", ComponentType::Val(err_code_ty.clone()));
        fs_types.ty(
            "descriptor-stat",
            ComponentType::Val(descriptor_stat_type()),
        );
        fs_types.ty(
            "directory-entry",
            ComponentType::Val(directory_entry_type()),
        );
        fs_types.ty(
            "metadata-hash-value",
            ComponentType::Val(metadata_hash_value_type()),
        );
        fs_types.ty("advice", ComponentType::Val(advice_enum()));
        fs_types.ty("new-timestamp", ComponentType::Val(new_timestamp_type()));

        // read-via-stream (retains SharedFd so dropping parent descriptor keeps fd live)
        fs_types.func(
            "[method]descriptor.read-via-stream",
            ComponentFuncType::new(
                vec![
                    ("self".into(), ValType::Borrow(desc_ty)),
                    ("offset".into(), ValType::U64),
                ],
                Some(ValType::result(
                    Some(ValType::Own(in_ty)),
                    Some(err_code_ty.clone()),
                )),
            ),
            move |ctx, args| {
                let h = expect_handle(args.first())?;
                let offset = expect_u64(args.get(1))?;
                let stream_h = ctx.with_resources(|res| {
                    let shared = Arc::clone(
                        &res.get_payload::<WasiDescriptor>(desc_ty, h.table_id)?
                            .shared,
                    );
                    let handle = res.new_host_own(
                        in_ty,
                        WasiInputStream::File {
                            shared: Arc::clone(&shared),
                            offset,
                            closed: false,
                        },
                    )?;
                    shared.retain();
                    Ok(handle)
                })?;
                Ok(Some(ComponentVal::ok(Some(ComponentVal::Own(stream_h)))))
            },
        )?;

        // write-via-stream (retains SharedFd so dropping parent descriptor keeps fd live)
        fs_types.func(
            "[method]descriptor.write-via-stream",
            ComponentFuncType::new(
                vec![
                    ("self".into(), ValType::Borrow(desc_ty)),
                    ("offset".into(), ValType::U64),
                ],
                Some(ValType::result(
                    Some(ValType::Own(out_ty)),
                    Some(err_code_ty.clone()),
                )),
            ),
            move |ctx, args| {
                let h = expect_handle(args.first())?;
                let offset = expect_u64(args.get(1))?;
                let stream_h = ctx.with_resources(|res| {
                    let shared = Arc::clone(
                        &res.get_payload::<WasiDescriptor>(desc_ty, h.table_id)?
                            .shared,
                    );
                    let handle = res.new_host_own(
                        out_ty,
                        WasiOutputStream::FilePositional {
                            shared: Arc::clone(&shared),
                            offset,
                            closed: false,
                            write_permit: 0,
                        },
                    )?;
                    shared.retain();
                    Ok(handle)
                })?;
                Ok(Some(ComponentVal::ok(Some(ComponentVal::Own(stream_h)))))
            },
        )?;

        // append-via-stream (retains SharedFd so dropping parent descriptor keeps fd live)
        fs_types.func(
            "[method]descriptor.append-via-stream",
            ComponentFuncType::new(
                vec![("self".into(), ValType::Borrow(desc_ty))],
                Some(ValType::result(
                    Some(ValType::Own(out_ty)),
                    Some(err_code_ty.clone()),
                )),
            ),
            move |ctx, args| {
                let h = expect_handle(args.first())?;
                let stream_h = ctx.with_resources(|res| {
                    let shared = Arc::clone(
                        &res.get_payload::<WasiDescriptor>(desc_ty, h.table_id)?
                            .shared,
                    );
                    let handle = res.new_host_own(
                        out_ty,
                        WasiOutputStream::FileAppend {
                            shared: Arc::clone(&shared),
                            closed: false,
                            write_permit: 0,
                        },
                    )?;
                    shared.retain();
                    Ok(handle)
                })?;
                Ok(Some(ComponentVal::ok(Some(ComponentVal::Own(stream_h)))))
            },
        )?;

        // advise
        {
            let fac = Arc::clone(factory);
            fs_types.func(
                "[method]descriptor.advise",
                ComponentFuncType::new(
                    vec![
                        ("self".into(), ValType::Borrow(desc_ty)),
                        ("offset".into(), ValType::U64),
                        ("length".into(), ValType::U64),
                        ("advice".into(), advice_enum()),
                    ],
                    Some(ValType::result(None, Some(err_code_ty.clone()))),
                ),
                move |ctx, args| {
                    let h = expect_handle(args.first())?;
                    let offset = expect_u64(args.get(1))?;
                    let length = expect_u64(args.get(2))?;
                    let advice = expect_enum_discriminant(args.get(3))?;
                    let fd = get_descriptor_fd(ctx, desc_ty, h)?;
                    let (mut store, resources) = ctx.split();
                    let handles = fac.handles_for(&mut store, resources)?;
                    match handles.fd_advise(&mut store, &fac.get_ctx, fd, offset, length, advice) {
                        Ok(()) => Ok(Some(ComponentVal::ok(None))),
                        Err(e) => Ok(Some(ComponentVal::err(Some(errno_to_error_code(e))))),
                    }
                },
            )?;
        }

        // get-flags
        {
            let fac = Arc::clone(factory);
            fs_types.func(
                "[method]descriptor.get-flags",
                ComponentFuncType::new(
                    vec![("self".into(), ValType::Borrow(desc_ty))],
                    Some(ValType::result(
                        Some(descriptor_flags_type()),
                        Some(err_code_ty.clone()),
                    )),
                ),
                move |ctx, args| {
                    let h = expect_handle(args.first())?;
                    let fd = get_descriptor_fd(ctx, desc_ty, h)?;
                    let (mut store, resources) = ctx.split();
                    let handles = fac.handles_for(&mut store, resources)?;
                    match handles.fd_fdstat_get(&mut store, &fac.get_ctx, fd) {
                        Ok(st) => {
                            let mut bits = 0u32;
                            if (st.rights_base & (rights::FD_READ | rights::PATH_OPEN)) != 0 {
                                bits |= 1 << 0; // read
                            }
                            if (st.rights_base & rights::FD_WRITE) != 0 {
                                bits |= 1 << 1; // write
                            }
                            if (st.flags & fdflags::SYNC) != 0 {
                                bits |= 1 << 2;
                            }
                            if (st.flags & fdflags::DSYNC) != 0 {
                                bits |= 1 << 3;
                            }
                            if (st.flags & fdflags::RSYNC) != 0 {
                                bits |= 1 << 4;
                            }
                            if (st.rights_base & rights::PATH_CREATE_FILE) != 0 {
                                bits |= 1 << 5; // mutate-directory
                            }
                            Ok(Some(ComponentVal::ok(Some(ComponentVal::flags_u32(bits)))))
                        }
                        Err(e) => Ok(Some(ComponentVal::err(Some(errno_to_error_code(e))))),
                    }
                },
            )?;
        }

        // get-type
        {
            let fac = Arc::clone(factory);
            fs_types.func(
                "[method]descriptor.get-type",
                ComponentFuncType::new(
                    vec![("self".into(), ValType::Borrow(desc_ty))],
                    Some(ValType::result(
                        Some(descriptor_type_enum()),
                        Some(err_code_ty.clone()),
                    )),
                ),
                move |ctx, args| {
                    let h = expect_handle(args.first())?;
                    let fd = get_descriptor_fd(ctx, desc_ty, h)?;
                    let (mut store, resources) = ctx.split();
                    let handles = fac.handles_for(&mut store, resources)?;
                    match handles.fd_fdstat_get(&mut store, &fac.get_ctx, fd) {
                        Ok(st) => Ok(Some(ComponentVal::ok(Some(p1_filetype_to_p2(st.filetype))))),
                        Err(e) => Ok(Some(ComponentVal::err(Some(errno_to_error_code(e))))),
                    }
                },
            )?;
        }

        // set-size
        {
            let fac = Arc::clone(factory);
            fs_types.func(
                "[method]descriptor.set-size",
                ComponentFuncType::new(
                    vec![
                        ("self".into(), ValType::Borrow(desc_ty)),
                        ("size".into(), ValType::U64),
                    ],
                    Some(ValType::result(None, Some(err_code_ty.clone()))),
                ),
                move |ctx, args| {
                    let h = expect_handle(args.first())?;
                    let size = expect_u64(args.get(1))?;
                    let fd = get_descriptor_fd(ctx, desc_ty, h)?;
                    let (mut store, resources) = ctx.split();
                    let handles = fac.handles_for(&mut store, resources)?;
                    match handles.fd_filestat_set_size(&mut store, &fac.get_ctx, fd, size) {
                        Ok(()) => Ok(Some(ComponentVal::ok(None))),
                        Err(e) => Ok(Some(ComponentVal::err(Some(errno_to_error_code(e))))),
                    }
                },
            )?;
        }

        // set-times
        {
            let fac = Arc::clone(factory);
            fs_types.func(
                "[method]descriptor.set-times",
                ComponentFuncType::new(
                    vec![
                        ("self".into(), ValType::Borrow(desc_ty)),
                        ("data-access-timestamp".into(), new_timestamp_type()),
                        ("data-modification-timestamp".into(), new_timestamp_type()),
                    ],
                    Some(ValType::result(None, Some(err_code_ty.clone()))),
                ),
                move |ctx, args| {
                    let h = expect_handle(args.first())?;
                    let fd = get_descriptor_fd(ctx, desc_ty, h)?;
                    let (atim, aflag) =
                        decode_new_timestamp(args.get(1), fstflags::ATIM, fstflags::ATIM_NOW)?;
                    let (mtim, mflag) =
                        decode_new_timestamp(args.get(2), fstflags::MTIM, fstflags::MTIM_NOW)?;
                    let (mut store, resources) = ctx.split();
                    let handles = fac.handles_for(&mut store, resources)?;
                    match handles.fd_filestat_set_times(
                        &mut store,
                        &fac.get_ctx,
                        fd,
                        atim,
                        mtim,
                        aflag | mflag,
                    ) {
                        Ok(()) => Ok(Some(ComponentVal::ok(None))),
                        Err(e) => Ok(Some(ComponentVal::err(Some(errno_to_error_code(e))))),
                    }
                },
            )?;
        }

        // read
        {
            let fac = Arc::clone(factory);
            fs_types.func(
                "[method]descriptor.read",
                ComponentFuncType::new(
                    vec![
                        ("self".into(), ValType::Borrow(desc_ty)),
                        ("length".into(), ValType::U64),
                        ("offset".into(), ValType::U64),
                    ],
                    Some(ValType::result(
                        Some(ValType::Tuple(vec![
                            ValType::list(ValType::U8),
                            ValType::Bool,
                        ])),
                        Some(err_code_ty.clone()),
                    )),
                ),
                move |ctx, args| {
                    let h = expect_handle(args.first())?;
                    let length = (expect_u64(args.get(1))? as usize).min(IO_CHUNK_BYTES);
                    let offset = expect_u64(args.get(2))?;
                    let fd = get_descriptor_fd(ctx, desc_ty, h)?;
                    let (mut store, resources) = ctx.split();
                    let handles = fac.handles_for(&mut store, resources)?;
                    match handles.fd_pread(&mut store, &fac.get_ctx, fd, length, offset) {
                        Ok(bytes) => {
                            let eof = length > 0 && bytes.is_empty();
                            Ok(Some(ComponentVal::ok(Some(ComponentVal::Tuple(vec![
                                ComponentVal::bytes(&bytes),
                                ComponentVal::Bool(eof),
                            ])))))
                        }
                        Err(e) => Ok(Some(ComponentVal::err(Some(errno_to_error_code(e))))),
                    }
                },
            )?;
        }

        // write
        {
            let fac = Arc::clone(factory);
            fs_types.func(
                "[method]descriptor.write",
                ComponentFuncType::new(
                    vec![
                        ("self".into(), ValType::Borrow(desc_ty)),
                        ("buffer".into(), ValType::list(ValType::U8)),
                        ("offset".into(), ValType::U64),
                    ],
                    Some(ValType::result(
                        Some(ValType::U64),
                        Some(err_code_ty.clone()),
                    )),
                ),
                move |ctx, args| {
                    let h = expect_handle(args.first())?;
                    let buf = args
                        .get(1)
                        .ok_or_else(|| component_err(ComponentError::canon("missing buffer")))?
                        .as_bytes()
                        .map_err(component_err)?;
                    let offset = expect_u64(args.get(2))?;
                    let fd = get_descriptor_fd(ctx, desc_ty, h)?;
                    let (mut store, resources) = ctx.split();
                    let handles = fac.handles_for(&mut store, resources)?;
                    match handles.fd_pwrite_all(&mut store, &fac.get_ctx, fd, &buf, offset) {
                        Ok(n) => Ok(Some(ComponentVal::ok(Some(ComponentVal::U64(n as u64))))),
                        Err(e) => Ok(Some(ComponentVal::err(Some(errno_to_error_code(e))))),
                    }
                },
            )?;
        }

        // read-directory (incremental bounded OS DirReadCursor; retains SharedFd)
        {
            let fac = Arc::clone(factory);
            fs_types.func(
                "[method]descriptor.read-directory",
                ComponentFuncType::new(
                    vec![("self".into(), ValType::Borrow(desc_ty))],
                    Some(ValType::result(
                        Some(ValType::Own(dir_stream_ty)),
                        Some(err_code_ty.clone()),
                    )),
                ),
                move |ctx, args| {
                    let h = expect_handle(args.first())?;
                    let shared = get_descriptor_shared(ctx, desc_ty, h)?;
                    let cursor_res = (fac.get_ctx)(ctx.data_mut()).open_dir_cursor(shared.fd);
                    match cursor_res {
                        Ok(cursor) => {
                            let cursor = Arc::new(cursor);
                            let stream_h = ctx.with_resources(|res| {
                                let handle = res.new_host_own(
                                    dir_stream_ty,
                                    WasiDirEntryStream {
                                        shared: Arc::clone(&shared),
                                        cursor: Arc::clone(&cursor),
                                        buffer: VecDeque::new(),
                                        eof: false,
                                    },
                                )?;
                                shared.retain();
                                Ok(handle)
                            })?;
                            Ok(Some(ComponentVal::ok(Some(ComponentVal::Own(stream_h)))))
                        }
                        Err(e) => Ok(Some(ComponentVal::err(Some(errno_to_error_code(e))))),
                    }
                },
            )?;
        }

        // sync / sync-data
        {
            let fac = Arc::clone(factory);
            fs_types.func(
                "[method]descriptor.sync",
                ComponentFuncType::new(
                    vec![("self".into(), ValType::Borrow(desc_ty))],
                    Some(ValType::result(None, Some(err_code_ty.clone()))),
                ),
                move |ctx, args| {
                    let h = expect_handle(args.first())?;
                    let fd = get_descriptor_fd(ctx, desc_ty, h)?;
                    let (mut store, resources) = ctx.split();
                    let handles = fac.handles_for(&mut store, resources)?;
                    match handles.fd_sync(&mut store, &fac.get_ctx, fd) {
                        Ok(()) => Ok(Some(ComponentVal::ok(None))),
                        Err(e) => Ok(Some(ComponentVal::err(Some(errno_to_error_code(e))))),
                    }
                },
            )?;
        }
        {
            let fac = Arc::clone(factory);
            fs_types.func(
                "[method]descriptor.sync-data",
                ComponentFuncType::new(
                    vec![("self".into(), ValType::Borrow(desc_ty))],
                    Some(ValType::result(None, Some(err_code_ty.clone()))),
                ),
                move |ctx, args| {
                    let h = expect_handle(args.first())?;
                    let fd = get_descriptor_fd(ctx, desc_ty, h)?;
                    let (mut store, resources) = ctx.split();
                    let handles = fac.handles_for(&mut store, resources)?;
                    match handles.fd_datasync(&mut store, &fac.get_ctx, fd) {
                        Ok(()) => Ok(Some(ComponentVal::ok(None))),
                        Err(e) => Ok(Some(ComponentVal::err(Some(errno_to_error_code(e))))),
                    }
                },
            )?;
        }

        // create-directory-at
        {
            let fac = Arc::clone(factory);
            fs_types.func(
                "[method]descriptor.create-directory-at",
                ComponentFuncType::new(
                    vec![
                        ("self".into(), ValType::Borrow(desc_ty)),
                        ("path".into(), ValType::String),
                    ],
                    Some(ValType::result(None, Some(err_code_ty.clone()))),
                ),
                move |ctx, args| {
                    let h = expect_handle(args.first())?;
                    let path = expect_string(args.get(1))?;
                    let fd = get_descriptor_fd(ctx, desc_ty, h)?;
                    let (mut store, resources) = ctx.split();
                    let handles = fac.handles_for(&mut store, resources)?;
                    match handles.path_create_directory(&mut store, &fac.get_ctx, fd, path) {
                        Ok(()) => Ok(Some(ComponentVal::ok(None))),
                        Err(e) => Ok(Some(ComponentVal::err(Some(errno_to_error_code(e))))),
                    }
                },
            )?;
        }

        // stat
        {
            let fac = Arc::clone(factory);
            fs_types.func(
                "[method]descriptor.stat",
                ComponentFuncType::new(
                    vec![("self".into(), ValType::Borrow(desc_ty))],
                    Some(ValType::result(
                        Some(descriptor_stat_type()),
                        Some(err_code_ty.clone()),
                    )),
                ),
                move |ctx, args| {
                    let h = expect_handle(args.first())?;
                    let fd = get_descriptor_fd(ctx, desc_ty, h)?;
                    let (mut store, resources) = ctx.split();
                    let handles = fac.handles_for(&mut store, resources)?;
                    match handles.fd_filestat_get(&mut store, &fac.get_ctx, fd) {
                        Ok(st) => Ok(Some(ComponentVal::ok(Some(filestat_to_p2(st))))),
                        Err(e) => Ok(Some(ComponentVal::err(Some(errno_to_error_code(e))))),
                    }
                },
            )?;
        }

        // stat-at
        {
            let fac = Arc::clone(factory);
            fs_types.func(
                "[method]descriptor.stat-at",
                ComponentFuncType::new(
                    vec![
                        ("self".into(), ValType::Borrow(desc_ty)),
                        ("path-flags".into(), path_flags_type()),
                        ("path".into(), ValType::String),
                    ],
                    Some(ValType::result(
                        Some(descriptor_stat_type()),
                        Some(err_code_ty.clone()),
                    )),
                ),
                move |ctx, args| {
                    let h = expect_handle(args.first())?;
                    let pflags = expect_flags(args.get(1))?;
                    let path = expect_string(args.get(2))?;
                    let fd = get_descriptor_fd(ctx, desc_ty, h)?;
                    let dirflags = if (pflags & 1) != 0 {
                        lookupflags::SYMLINK_FOLLOW
                    } else {
                        0
                    };
                    let (mut store, resources) = ctx.split();
                    let handles = fac.handles_for(&mut store, resources)?;
                    match handles.path_filestat_get(&mut store, &fac.get_ctx, fd, dirflags, path) {
                        Ok(st) => Ok(Some(ComponentVal::ok(Some(filestat_to_p2(st))))),
                        Err(e) => Ok(Some(ComponentVal::err(Some(errno_to_error_code(e))))),
                    }
                },
            )?;
        }

        // set-times-at
        {
            let fac = Arc::clone(factory);
            fs_types.func(
                "[method]descriptor.set-times-at",
                ComponentFuncType::new(
                    vec![
                        ("self".into(), ValType::Borrow(desc_ty)),
                        ("path-flags".into(), path_flags_type()),
                        ("path".into(), ValType::String),
                        ("data-access-timestamp".into(), new_timestamp_type()),
                        ("data-modification-timestamp".into(), new_timestamp_type()),
                    ],
                    Some(ValType::result(None, Some(err_code_ty.clone()))),
                ),
                move |ctx, args| {
                    let h = expect_handle(args.first())?;
                    let pflags = expect_flags(args.get(1))?;
                    let path = expect_string(args.get(2))?;
                    let (atim, aflag) =
                        decode_new_timestamp(args.get(3), fstflags::ATIM, fstflags::ATIM_NOW)?;
                    let (mtim, mflag) =
                        decode_new_timestamp(args.get(4), fstflags::MTIM, fstflags::MTIM_NOW)?;
                    let fd = get_descriptor_fd(ctx, desc_ty, h)?;
                    let dirflags = if (pflags & 1) != 0 {
                        lookupflags::SYMLINK_FOLLOW
                    } else {
                        0
                    };
                    let (mut store, resources) = ctx.split();
                    let handles = fac.handles_for(&mut store, resources)?;
                    match handles.path_filestat_set_times(
                        &mut store,
                        &fac.get_ctx,
                        fd,
                        dirflags,
                        path,
                        atim,
                        mtim,
                        aflag | mflag,
                    ) {
                        Ok(()) => Ok(Some(ComponentVal::ok(None))),
                        Err(e) => Ok(Some(ComponentVal::err(Some(errno_to_error_code(e))))),
                    }
                },
            )?;
        }

        // link-at
        {
            let fac = Arc::clone(factory);
            fs_types.func(
                "[method]descriptor.link-at",
                ComponentFuncType::new(
                    vec![
                        ("self".into(), ValType::Borrow(desc_ty)),
                        ("old-path-flags".into(), path_flags_type()),
                        ("old-path".into(), ValType::String),
                        ("new-descriptor".into(), ValType::Borrow(desc_ty)),
                        ("new-path".into(), ValType::String),
                    ],
                    Some(ValType::result(None, Some(err_code_ty.clone()))),
                ),
                move |ctx, args| {
                    let old_h = expect_handle(args.first())?;
                    let old_pflags = expect_flags(args.get(1))?;
                    let old_path = expect_string(args.get(2))?;
                    let new_h = expect_handle(args.get(3))?;
                    let new_path = expect_string(args.get(4))?;
                    let old_fd = get_descriptor_fd(ctx, desc_ty, old_h)?;
                    let new_fd = get_descriptor_fd(ctx, desc_ty, new_h)?;
                    let old_flags = if (old_pflags & 1) != 0 {
                        lookupflags::SYMLINK_FOLLOW
                    } else {
                        0
                    };
                    let (mut store, resources) = ctx.split();
                    let handles = fac.handles_for(&mut store, resources)?;
                    match handles.path_link(
                        &mut store,
                        &fac.get_ctx,
                        old_fd,
                        old_flags,
                        old_path,
                        new_fd,
                        new_path,
                    ) {
                        Ok(()) => Ok(Some(ComponentVal::ok(None))),
                        Err(e) => Ok(Some(ComponentVal::err(Some(errno_to_error_code(e))))),
                    }
                },
            )?;
        }

        // open-at (OS handle-relative openat2/RESOLVE_BENEATH sandbox + RAII OwnedFdGuard)
        {
            let fac = Arc::clone(factory);
            fs_types.func(
                "[method]descriptor.open-at",
                ComponentFuncType::new(
                    vec![
                        ("self".into(), ValType::Borrow(desc_ty)),
                        ("path-flags".into(), path_flags_type()),
                        ("path".into(), ValType::String),
                        ("open-flags".into(), open_flags_type()),
                        ("flags".into(), descriptor_flags_type()),
                    ],
                    Some(ValType::result(
                        Some(ValType::Own(desc_ty)),
                        Some(err_code_ty.clone()),
                    )),
                ),
                move |ctx, args| {
                    let h = expect_handle(args.first())?;
                    let pflags = expect_flags(args.get(1))?;
                    let path = expect_string(args.get(2))?;
                    let oflags = expect_flags(args.get(3))?;
                    let dflags = expect_flags(args.get(4))?;
                    let dir_fd = get_descriptor_fd(ctx, desc_ty, h)?;

                    let dirflags = if (pflags & 1) != 0 {
                        lookupflags::SYMLINK_FOLLOW
                    } else {
                        0
                    };
                    let mut rights_base = 0u64;
                    if (dflags & (1 << 0)) != 0 {
                        rights_base |= rights::file_base_rights(FilePerms::READ)
                            | rights::dir_base_rights(DirPerms::READ);
                    }
                    if (dflags & (1 << 1)) != 0 {
                        rights_base |= rights::file_base_rights(FilePerms::WRITE);
                    }
                    if (dflags & (1 << 5)) != 0 {
                        rights_base |= rights::dir_base_rights(DirPerms::MUTATE);
                    }
                    if rights_base == 0 {
                        rights_base = rights::FD_FILESTAT_GET | rights::PATH_FILESTAT_GET;
                    }
                    let rights_inh =
                        rights::dir_inheriting_rights(DirPerms::all(), FilePerms::all());
                    let mut p1_fdflags = 0u32;
                    if (dflags & (1 << 2)) != 0 {
                        p1_fdflags |= u32::from(fdflags::SYNC);
                    }
                    if (dflags & (1 << 3)) != 0 {
                        p1_fdflags |= u32::from(fdflags::DSYNC);
                    }
                    if (dflags & (1 << 4)) != 0 {
                        p1_fdflags |= u32::from(fdflags::RSYNC);
                    }

                    let (mut store, resources) = ctx.split();
                    let handles = fac.handles_for(&mut store, resources)?;
                    let open_res = handles.path_open(
                        &mut store,
                        &fac.get_ctx,
                        dir_fd,
                        dirflags,
                        path,
                        oflags & 0x0f,
                        rights_base,
                        rights_inh,
                        p1_fdflags,
                    );
                    match open_res {
                        Ok(new_fd) => {
                            let mut fd_guard =
                                OwnedFdGuard::new(handles, &fac.get_ctx, store, new_fd);
                            let new_h = {
                                let mut table = resources.lock().map_err(|_| {
                                    component_err(ComponentError::resource(
                                        "resource table lock poisoned",
                                    ))
                                })?;
                                table
                                    .new_host_own(
                                        desc_ty,
                                        WasiDescriptor {
                                            shared: SharedFd::new(
                                                new_fd,
                                                false,
                                                handles.fd_close,
                                                handles.mem,
                                            ),
                                        },
                                    )
                                    .map_err(component_err)?
                            };
                            fd_guard.disarm();
                            Ok(Some(ComponentVal::ok(Some(ComponentVal::Own(new_h)))))
                        }
                        Err(e) => Ok(Some(ComponentVal::err(Some(errno_to_error_code(e))))),
                    }
                },
            )?;
        }

        // unlink-file-at
        {
            let fac = Arc::clone(factory);
            fs_types.func(
                "[method]descriptor.unlink-file-at",
                ComponentFuncType::new(
                    vec![
                        ("self".into(), ValType::Borrow(desc_ty)),
                        ("path".into(), ValType::String),
                    ],
                    Some(ValType::result(None, Some(err_code_ty.clone()))),
                ),
                move |ctx, args| {
                    let h = expect_handle(args.first())?;
                    let path = expect_string(args.get(1))?;
                    let fd = get_descriptor_fd(ctx, desc_ty, h)?;
                    let (mut store, resources) = ctx.split();
                    let handles = fac.handles_for(&mut store, resources)?;
                    match handles.path_unlink_file(&mut store, &fac.get_ctx, fd, path) {
                        Ok(()) => Ok(Some(ComponentVal::ok(None))),
                        Err(e) => Ok(Some(ComponentVal::err(Some(errno_to_error_code(e))))),
                    }
                },
            )?;
        }

        // remove-directory-at
        {
            let fac = Arc::clone(factory);
            fs_types.func(
                "[method]descriptor.remove-directory-at",
                ComponentFuncType::new(
                    vec![
                        ("self".into(), ValType::Borrow(desc_ty)),
                        ("path".into(), ValType::String),
                    ],
                    Some(ValType::result(None, Some(err_code_ty.clone()))),
                ),
                move |ctx, args| {
                    let h = expect_handle(args.first())?;
                    let path = expect_string(args.get(1))?;
                    let fd = get_descriptor_fd(ctx, desc_ty, h)?;
                    let (mut store, resources) = ctx.split();
                    let handles = fac.handles_for(&mut store, resources)?;
                    match handles.path_remove_directory(&mut store, &fac.get_ctx, fd, path) {
                        Ok(()) => Ok(Some(ComponentVal::ok(None))),
                        Err(e) => Ok(Some(ComponentVal::err(Some(errno_to_error_code(e))))),
                    }
                },
            )?;
        }

        // rename-at
        {
            let fac = Arc::clone(factory);
            fs_types.func(
                "[method]descriptor.rename-at",
                ComponentFuncType::new(
                    vec![
                        ("self".into(), ValType::Borrow(desc_ty)),
                        ("old-path".into(), ValType::String),
                        ("new-descriptor".into(), ValType::Borrow(desc_ty)),
                        ("new-path".into(), ValType::String),
                    ],
                    Some(ValType::result(None, Some(err_code_ty.clone()))),
                ),
                move |ctx, args| {
                    let old_h = expect_handle(args.first())?;
                    let old_path = expect_string(args.get(1))?;
                    let new_h = expect_handle(args.get(2))?;
                    let new_path = expect_string(args.get(3))?;
                    let old_fd = get_descriptor_fd(ctx, desc_ty, old_h)?;
                    let new_fd = get_descriptor_fd(ctx, desc_ty, new_h)?;
                    let (mut store, resources) = ctx.split();
                    let handles = fac.handles_for(&mut store, resources)?;
                    match handles.path_rename(
                        &mut store,
                        &fac.get_ctx,
                        old_fd,
                        old_path,
                        new_fd,
                        new_path,
                    ) {
                        Ok(()) => Ok(Some(ComponentVal::ok(None))),
                        Err(e) => Ok(Some(ComponentVal::err(Some(errno_to_error_code(e))))),
                    }
                },
            )?;
        }

        // readlink-at
        {
            let fac = Arc::clone(factory);
            fs_types.func(
                "[method]descriptor.readlink-at",
                ComponentFuncType::new(
                    vec![
                        ("self".into(), ValType::Borrow(desc_ty)),
                        ("path".into(), ValType::String),
                    ],
                    Some(ValType::result(
                        Some(ValType::String),
                        Some(err_code_ty.clone()),
                    )),
                ),
                move |ctx, args| {
                    let h = expect_handle(args.first())?;
                    let path = expect_string(args.get(1))?;
                    let fd = get_descriptor_fd(ctx, desc_ty, h)?;
                    let (mut store, resources) = ctx.split();
                    let handles = fac.handles_for(&mut store, resources)?;
                    match handles.path_readlink(&mut store, &fac.get_ctx, fd, path) {
                        Ok(target) => {
                            Ok(Some(ComponentVal::ok(Some(ComponentVal::String(target)))))
                        }
                        Err(e) => Ok(Some(ComponentVal::err(Some(errno_to_error_code(e))))),
                    }
                },
            )?;
        }

        // symlink-at
        {
            let fac = Arc::clone(factory);
            fs_types.func(
                "[method]descriptor.symlink-at",
                ComponentFuncType::new(
                    vec![
                        ("self".into(), ValType::Borrow(desc_ty)),
                        ("old-path".into(), ValType::String),
                        ("new-path".into(), ValType::String),
                    ],
                    Some(ValType::result(None, Some(err_code_ty.clone()))),
                ),
                move |ctx, args| {
                    let h = expect_handle(args.first())?;
                    let old_path = expect_string(args.get(1))?;
                    let new_path = expect_string(args.get(2))?;
                    let fd = get_descriptor_fd(ctx, desc_ty, h)?;
                    let (mut store, resources) = ctx.split();
                    let handles = fac.handles_for(&mut store, resources)?;
                    match handles.path_symlink(&mut store, &fac.get_ctx, old_path, fd, new_path) {
                        Ok(()) => Ok(Some(ComponentVal::ok(None))),
                        Err(e) => Ok(Some(ComponentVal::err(Some(errno_to_error_code(e))))),
                    }
                },
            )?;
        }

        // is-same-object
        {
            let fac = Arc::clone(factory);
            fs_types.func(
                "[method]descriptor.is-same-object",
                ComponentFuncType::new(
                    vec![
                        ("self".into(), ValType::Borrow(desc_ty)),
                        ("other".into(), ValType::Borrow(desc_ty)),
                    ],
                    Some(ValType::Bool),
                ),
                move |ctx, args| {
                    let h1 = expect_handle(args.first())?;
                    let h2 = expect_handle(args.get(1))?;
                    let fd1 = get_descriptor_fd(ctx, desc_ty, h1)?;
                    let fd2 = get_descriptor_fd(ctx, desc_ty, h2)?;
                    if fd1 == fd2 {
                        return Ok(Some(ComponentVal::Bool(true)));
                    }
                    let (mut store, resources) = ctx.split();
                    let handles = fac.handles_for(&mut store, resources)?;
                    let same = match (
                        handles.fd_filestat_get(&mut store, &fac.get_ctx, fd1),
                        handles.fd_filestat_get(&mut store, &fac.get_ctx, fd2),
                    ) {
                        (Ok(s1), Ok(s2)) => s1.dev == s2.dev && s1.ino == s2.ino,
                        _ => false,
                    };
                    Ok(Some(ComponentVal::Bool(same)))
                },
            )?;
        }

        // metadata-hash
        {
            let fac = Arc::clone(factory);
            fs_types.func(
                "[method]descriptor.metadata-hash",
                ComponentFuncType::new(
                    vec![("self".into(), ValType::Borrow(desc_ty))],
                    Some(ValType::result(
                        Some(metadata_hash_value_type()),
                        Some(err_code_ty.clone()),
                    )),
                ),
                move |ctx, args| {
                    let h = expect_handle(args.first())?;
                    let fd = get_descriptor_fd(ctx, desc_ty, h)?;
                    let (mut store, resources) = ctx.split();
                    let handles = fac.handles_for(&mut store, resources)?;
                    match handles.fd_filestat_get(&mut store, &fac.get_ctx, fd) {
                        Ok(st) => Ok(Some(ComponentVal::ok(Some(ComponentVal::Record(vec![
                            ("lower".into(), ComponentVal::U64(st.ino)),
                            ("upper".into(), ComponentVal::U64(st.dev)),
                        ]))))),
                        Err(e) => Ok(Some(ComponentVal::err(Some(errno_to_error_code(e))))),
                    }
                },
            )?;
        }

        // metadata-hash-at
        {
            let fac = Arc::clone(factory);
            fs_types.func(
                "[method]descriptor.metadata-hash-at",
                ComponentFuncType::new(
                    vec![
                        ("self".into(), ValType::Borrow(desc_ty)),
                        ("path-flags".into(), path_flags_type()),
                        ("path".into(), ValType::String),
                    ],
                    Some(ValType::result(
                        Some(metadata_hash_value_type()),
                        Some(err_code_ty.clone()),
                    )),
                ),
                move |ctx, args| {
                    let h = expect_handle(args.first())?;
                    let pflags = expect_flags(args.get(1))?;
                    let path = expect_string(args.get(2))?;
                    let fd = get_descriptor_fd(ctx, desc_ty, h)?;
                    let dirflags = if (pflags & 1) != 0 {
                        lookupflags::SYMLINK_FOLLOW
                    } else {
                        0
                    };
                    let (mut store, resources) = ctx.split();
                    let handles = fac.handles_for(&mut store, resources)?;
                    match handles.path_filestat_get(&mut store, &fac.get_ctx, fd, dirflags, path) {
                        Ok(st) => Ok(Some(ComponentVal::ok(Some(ComponentVal::Record(vec![
                            ("lower".into(), ComponentVal::U64(st.ino)),
                            ("upper".into(), ComponentVal::U64(st.dev)),
                        ]))))),
                        Err(e) => Ok(Some(ComponentVal::err(Some(errno_to_error_code(e))))),
                    }
                },
            )?;
        }

        // directory-entry-stream.read-directory-entry (incremental bounded OS cursor refills)
        fs_types.func(
            "[method]directory-entry-stream.read-directory-entry",
            ComponentFuncType::new(
                vec![("self".into(), ValType::Borrow(dir_stream_ty))],
                Some(ValType::result(
                    Some(ValType::option(directory_entry_type())),
                    Some(err_code_ty.clone()),
                )),
            ),
            move |ctx, args| {
                let h = expect_handle(args.first())?;
                loop {
                    let step = ctx.with_resources(|res| {
                        let stream =
                            res.get_payload_mut::<WasiDirEntryStream>(dir_stream_ty, h.table_id)?;
                        if let Some(item) = stream.buffer.pop_front() {
                            return Ok(DirReadStep::Entry(item));
                        }
                        if stream.eof {
                            return Ok(DirReadStep::Eof);
                        }
                        Ok(DirReadStep::Refill(Arc::clone(&stream.cursor)))
                    })?;

                    match step {
                        DirReadStep::Entry(entry) => {
                            let val = ComponentVal::some(ComponentVal::Record(vec![
                                ("type".into(), p1_filetype_to_p2(entry.filetype as u8)),
                                ("name".into(), ComponentVal::String(entry.name)),
                            ]));
                            return Ok(Some(ComponentVal::ok(Some(val))));
                        }
                        DirReadStep::Eof => {
                            return Ok(Some(ComponentVal::ok(Some(ComponentVal::none()))));
                        }
                        DirReadStep::Refill(cursor) => {
                            match cursor
                                .read_batch(DIR_READDIR_MAX_ENTRIES, DIR_READDIR_CHUNK_BYTES)
                            {
                                Ok((entries, eof)) => {
                                    ctx.with_resources(|res| {
                                        let stream = res.get_payload_mut::<WasiDirEntryStream>(
                                            dir_stream_ty,
                                            h.table_id,
                                        )?;
                                        stream.buffer.extend(entries);
                                        stream.eof = eof;
                                        Ok(())
                                    })?;
                                }
                                Err(e) => {
                                    return Ok(Some(ComponentVal::err(Some(errno_to_error_code(
                                        e,
                                    )))));
                                }
                            }
                        }
                    }
                }
            },
        )?;

        // filesystem-error-code
        fs_types.func(
            "filesystem-error-code",
            ComponentFuncType::new(
                vec![("err".into(), ValType::Borrow(err_ty))],
                Some(ValType::option(err_code_ty)),
            ),
            move |ctx, args| {
                let h = expect_handle(args.first())?;
                let maybe_errno = ctx.with_resources(|res| {
                    let e = res.get_payload::<WasiErrorResource>(err_ty, h.table_id)?;
                    Ok(e.errno)
                })?;
                Ok(Some(match maybe_errno {
                    Some(e) => ComponentVal::some(errno_to_error_code(e)),
                    None => ComponentVal::none(),
                }))
            },
        )?;
    }

    // wasi:filesystem/preopens@0.2.0
    {
        let preopens = linker.instance(WASI_FILESYSTEM_PREOPENS);
        preopens.resource("descriptor", desc_ty, dtors.descriptor.clone())?;
        let fac = Arc::clone(factory);
        preopens.func(
            "get-directories",
            ComponentFuncType::new(
                vec![],
                Some(ValType::list(ValType::Tuple(vec![
                    ValType::Own(desc_ty),
                    ValType::String,
                ]))),
            ),
            move |ctx, _args| {
                let (handles, dirs) = {
                    let (mut store, resources) = ctx.split();
                    let handles = fac.handles_for(&mut store, resources)?;
                    let dirs = handles.preopens(&mut store, &fac.get_ctx);
                    (handles, dirs)
                };
                let mut created: Vec<(ResourceHandle, String)> = Vec::with_capacity(dirs.len());
                let mut rollback_dtors = Vec::new();
                let alloc_res = ctx.with_resources(|res| {
                    for (fd, guest_path) in dirs {
                        match res.new_host_own(
                            desc_ty,
                            WasiDescriptor {
                                shared: SharedFd::new(fd, true, handles.fd_close, handles.mem),
                            },
                        ) {
                            Ok(handle) => created.push((handle, guest_path)),
                            Err(err) => {
                                for (h, _) in created.drain(..) {
                                    if let Ok(Some(dtor)) = res.drop_handle(desc_ty, h.table_id) {
                                        rollback_dtors.push(dtor);
                                    }
                                }
                                return Err(err);
                            }
                        }
                    }
                    Ok(())
                });
                for dtor in rollback_dtors {
                    let _ = dtor.invoke_host_or_into_guest();
                }
                alloc_res?;
                let out = created
                    .into_iter()
                    .map(|(handle, guest_path)| {
                        ComponentVal::Tuple(vec![
                            ComponentVal::Own(handle),
                            ComponentVal::String(guest_path),
                        ])
                    })
                    .collect();
                Ok(Some(ComponentVal::List(out)))
            },
        )?;
    }

    Ok(())
}

// -----------------------------------------------------------------------------
// Helpers & Enum Conversions
// -----------------------------------------------------------------------------

fn get_descriptor_fd<T>(
    ctx: &NativeHostCallContext<'_, T>,
    desc_ty: ResourceTypeId,
    handle: ResourceHandle,
) -> Result<u32> {
    ctx.with_resources(|res| {
        let d = res.get_payload::<WasiDescriptor>(desc_ty, handle.table_id)?;
        Ok(d.shared.fd)
    })
}

fn get_descriptor_shared<T>(
    ctx: &NativeHostCallContext<'_, T>,
    desc_ty: ResourceTypeId,
    handle: ResourceHandle,
) -> Result<Arc<SharedFd>> {
    ctx.with_resources(|res| {
        let d = res.get_payload::<WasiDescriptor>(desc_ty, handle.table_id)?;
        Ok(Arc::clone(&d.shared))
    })
}

fn expect_enum_discriminant(val: Option<&ComponentVal>) -> Result<u32> {
    match val {
        Some(ComponentVal::Enum { discriminant, .. }) => Ok(*discriminant),
        _ => Err(component_err(ComponentError::canon(
            "expected enum argument",
        ))),
    }
}

fn expect_handle(val: Option<&ComponentVal>) -> Result<ResourceHandle> {
    match val {
        Some(ComponentVal::Own(h) | ComponentVal::Borrow(h)) => Ok(*h),
        _ => Err(component_err(ComponentError::resource(
            "expected resource handle argument",
        ))),
    }
}

fn expect_u64(val: Option<&ComponentVal>) -> Result<u64> {
    match val {
        Some(ComponentVal::U64(n)) => Ok(*n),
        _ => Err(component_err(ComponentError::canon(
            "expected u64 argument",
        ))),
    }
}

fn expect_flags(val: Option<&ComponentVal>) -> Result<u32> {
    match val {
        Some(ComponentVal::Flags(words)) => Ok(words.first().copied().unwrap_or(0)),
        _ => Err(component_err(ComponentError::canon(
            "expected flags argument",
        ))),
    }
}

fn expect_string(val: Option<&ComponentVal>) -> Result<&str> {
    match val {
        Some(ComponentVal::String(s)) => Ok(s.as_str()),
        _ => Err(component_err(ComponentError::canon(
            "expected string argument",
        ))),
    }
}

fn decode_new_timestamp(
    val: Option<&ComponentVal>,
    explicit_flag: u16,
    now_flag: u16,
) -> Result<(u64, u16)> {
    let Some(ComponentVal::Variant {
        discriminant,
        payload,
        ..
    }) = val
    else {
        return Err(component_err(ComponentError::canon(
            "expected new-timestamp variant",
        )));
    };
    match discriminant {
        0 => Ok((0, 0)),
        1 => Ok((0, now_flag)),
        2 => {
            let Some(ComponentVal::Record(fields)) = payload.as_deref() else {
                return Err(component_err(ComponentError::canon(
                    "expected datetime record in timestamp",
                )));
            };
            let secs = match fields.first() {
                Some((_, ComponentVal::U64(s))) => *s,
                _ => {
                    return Err(component_err(ComponentError::canon(
                        "expected seconds: u64",
                    )));
                }
            };
            let nanos = match fields.get(1) {
                Some((_, ComponentVal::U32(n))) => *n,
                _ => {
                    return Err(component_err(ComponentError::canon(
                        "expected nanoseconds: u32",
                    )));
                }
            };
            let total = secs
                .saturating_mul(1_000_000_000)
                .saturating_add(u64::from(nanos));
            Ok((total, explicit_flag))
        }
        _ => Err(component_err(ComponentError::canon(
            "invalid new-timestamp discriminant",
        ))),
    }
}

fn p1_filetype_to_p2(ft: u8) -> ComponentVal {
    match ft {
        1 => ComponentVal::enum_val(1, "block-device"),
        2 => ComponentVal::enum_val(2, "character-device"),
        3 => ComponentVal::enum_val(3, "directory"),
        4 => ComponentVal::enum_val(6, "regular-file"),
        5 | 6 => ComponentVal::enum_val(7, "socket"),
        7 => ComponentVal::enum_val(5, "symbolic-link"),
        _ => ComponentVal::enum_val(0, "unknown"),
    }
}

fn filestat_to_p2(st: FileStatInfo) -> ComponentVal {
    let opt_ts = |ns: u64| {
        if ns == 0 {
            ComponentVal::none()
        } else {
            ComponentVal::some(ns_to_datetime_val(ns))
        }
    };
    ComponentVal::Record(vec![
        ("type".into(), p1_filetype_to_p2(st.filetype)),
        ("link-count".into(), ComponentVal::U64(st.nlink)),
        ("size".into(), ComponentVal::U64(st.size)),
        ("data-access-timestamp".into(), opt_ts(st.atim)),
        ("data-modification-timestamp".into(), opt_ts(st.mtim)),
        ("status-change-timestamp".into(), opt_ts(st.ctim)),
    ])
}

fn errno_to_error_code(e: Errno) -> ComponentVal {
    let (disc, name) = match e {
        Errno::Acces => (0, "access"),
        Errno::Again => (1, "would-block"),
        Errno::Already => (2, "already"),
        Errno::Badf => (3, "bad-descriptor"),
        Errno::Busy => (4, "busy"),
        Errno::Deadlk => (5, "deadlock"),
        Errno::Dquot => (6, "quota"),
        Errno::Exist => (7, "exist"),
        Errno::FBig => (8, "file-too-large"),
        Errno::Ilseq => (9, "illegal-byte-sequence"),
        Errno::InProgress => (10, "in-progress"),
        Errno::Intr => (11, "interrupted"),
        Errno::Inval => (12, "invalid"),
        Errno::Io => (13, "io"),
        Errno::IsDir => (14, "is-directory"),
        Errno::Loop => (15, "loop"),
        Errno::MLink => (16, "too-many-links"),
        Errno::MsgSize => (17, "message-size"),
        Errno::NameTooLong => (18, "name-too-long"),
        Errno::NoDev => (19, "no-device"),
        Errno::NoEnt => (20, "no-entry"),
        Errno::NoLck => (21, "no-lock"),
        Errno::NoMem => (22, "insufficient-memory"),
        Errno::NoSpc => (23, "insufficient-space"),
        Errno::NotDir => (24, "not-directory"),
        Errno::NotEmpty => (25, "not-empty"),
        Errno::NotRecoverable => (26, "not-recoverable"),
        Errno::NotSup | Errno::NoSys => (27, "unsupported"),
        Errno::Notty => (28, "no-tty"),
        Errno::Nxio => (29, "no-such-device"),
        Errno::Overflow => (30, "overflow"),
        Errno::Perm | Errno::NotCapable => (31, "not-permitted"),
        Errno::Pipe => (32, "pipe"),
        Errno::Rofs => (33, "read-only"),
        Errno::SPipe => (34, "invalid-seek"),
        Errno::TxtBsy => (35, "text-file-busy"),
        Errno::Xdev => (36, "cross-device"),
        _ => (13, "io"),
    };
    ComponentVal::enum_val(disc, name)
}

fn poll_block_tcp_read_with_reactor(
    stream: &SharedTcpStream,
    reactor: &OsReactor,
) -> std::result::Result<(), Errno> {
    if stream.is_read_ready() {
        return Ok(());
    }
    let token = ReactorToken(1);
    let mut registered = false;
    let mut events = Vec::with_capacity(4);
    let mut res = Ok(());
    while !stream.is_read_ready() {
        if !registered {
            match stream.register_in_reactor(reactor, token, ReactorInterest::READABLE) {
                Ok(()) => registered = true,
                Err(err) => {
                    if !stream.is_read_ready() {
                        res = Err(io_err_to_errno(&err));
                    }
                    break;
                }
            }
            if stream.is_read_ready() {
                break;
            }
        }
        if let Err(err) = reactor.poll(&mut events, Some(Duration::from_millis(50))) {
            if !stream.is_read_ready() {
                res = Err(io_err_to_errno(&err));
            }
            break;
        }
    }
    if registered {
        let _ = reactor.deregister_token(token);
    }
    res
}

fn io_err_to_errno(err: &std::io::Error) -> Errno {
    match err.kind() {
        std::io::ErrorKind::PermissionDenied => Errno::Acces,
        std::io::ErrorKind::WouldBlock => Errno::Again,
        std::io::ErrorKind::TimedOut => Errno::TimedOut,
        std::io::ErrorKind::BrokenPipe => Errno::Pipe,
        std::io::ErrorKind::ConnectionReset => Errno::ConnReset,
        std::io::ErrorKind::ConnectionAborted => Errno::ConnAborted,
        std::io::ErrorKind::ConnectionRefused => Errno::ConnRefused,
        std::io::ErrorKind::InvalidInput => Errno::Inval,
        std::io::ErrorKind::NotFound => Errno::NoEnt,
        std::io::ErrorKind::OutOfMemory => Errno::NoMem,
        std::io::ErrorKind::Unsupported => Errno::NoSys,
        std::io::ErrorKind::Interrupted => Errno::Intr,
        _ => Errno::Io,
    }
}

fn errno_from_raw(raw: u16) -> Errno {
    match raw {
        0 => Errno::Success,
        1 => Errno::TooBig,
        2 => Errno::Acces,
        3 => Errno::AddrInUse,
        4 => Errno::AddrNotAvail,
        5 => Errno::AfNoSupport,
        6 => Errno::Again,
        7 => Errno::Already,
        8 => Errno::Badf,
        9 => Errno::BadMsg,
        10 => Errno::Busy,
        11 => Errno::Canceled,
        12 => Errno::Child,
        13 => Errno::ConnAborted,
        14 => Errno::ConnRefused,
        15 => Errno::ConnReset,
        16 => Errno::Deadlk,
        17 => Errno::DestAddrReq,
        18 => Errno::Dom,
        19 => Errno::Dquot,
        20 => Errno::Exist,
        21 => Errno::Fault,
        22 => Errno::FBig,
        23 => Errno::HostUnreach,
        24 => Errno::Idrm,
        25 => Errno::Ilseq,
        26 => Errno::InProgress,
        27 => Errno::Intr,
        28 => Errno::Inval,
        29 => Errno::Io,
        30 => Errno::IsConn,
        31 => Errno::IsDir,
        32 => Errno::Loop,
        33 => Errno::MFile,
        34 => Errno::MLink,
        35 => Errno::MsgSize,
        36 => Errno::Multihop,
        37 => Errno::NameTooLong,
        38 => Errno::NetDown,
        39 => Errno::NetReset,
        40 => Errno::NetUnreach,
        41 => Errno::NFile,
        42 => Errno::NoBufs,
        43 => Errno::NoDev,
        44 => Errno::NoEnt,
        45 => Errno::NoExec,
        46 => Errno::NoLck,
        47 => Errno::NoLink,
        48 => Errno::NoMem,
        49 => Errno::NoMsg,
        50 => Errno::NoProtoOpt,
        51 => Errno::NoSpc,
        52 => Errno::NoSys,
        53 => Errno::NotConn,
        54 => Errno::NotDir,
        55 => Errno::NotEmpty,
        56 => Errno::NotRecoverable,
        57 => Errno::NotSock,
        58 => Errno::NotSup,
        59 => Errno::Notty,
        60 => Errno::Nxio,
        61 => Errno::Overflow,
        62 => Errno::OwnerDead,
        63 => Errno::Perm,
        64 => Errno::Pipe,
        65 => Errno::Proto,
        66 => Errno::ProtoNoSupport,
        67 => Errno::ProtoType,
        68 => Errno::Range,
        69 => Errno::Rofs,
        70 => Errno::SPipe,
        71 => Errno::Srch,
        72 => Errno::Stale,
        73 => Errno::TimedOut,
        74 => Errno::TxtBsy,
        75 => Errno::Xdev,
        76 => Errno::NotCapable,
        _ => Errno::Io,
    }
}

#[cfg(test)]
mod tests {
    use super::{BridgeHandles, DIR_READDIR_CHUNK_BYTES, DIR_READDIR_MAX_ENTRIES, GetWasiCtx};
    use std::fs;
    use std::sync::Arc;
    use wtime_aot_host::{AsContextMut, Config, Engine, Linker as CoreLinker, Store};
    use wtime_wasi_host::{
        DirPerms, FilePerms, FileType, WasiHostCtx, WasiHostCtxBuilder,
        add_to_linker as add_wasi_p1_to_linker,
    };

    #[test]
    fn readdir_streams_incrementally_in_bounded_batches() {
        let base = std::env::temp_dir().join(format!(
            "wtime_comp_host_readdir_chunk_{}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&base);
        fs::create_dir_all(&base).unwrap();

        let total_entries = 250usize;
        let mut expected = Vec::with_capacity(total_entries);
        for i in 0..total_entries {
            let name = format!("entry_{i:04}_padding_filename_for_bounded_chunk_test.txt");
            fs::write(base.join(&name), b"x").unwrap();
            expected.push(name);
        }
        expected.sort();

        let engine = Engine::new(&Config::new()).unwrap();
        let mut builder = WasiHostCtxBuilder::new();
        builder
            .preopened_dir(&base, "/dir", DirPerms::READ, FilePerms::READ)
            .unwrap();
        let mut store = Store::new(&engine, builder.build());

        let get_ctx: GetWasiCtx<WasiHostCtx> = Arc::new(|ctx: &mut WasiHostCtx| ctx);
        let mut p1_linker = CoreLinker::new(&engine);
        let get_ctx_p1 = Arc::clone(&get_ctx);
        add_wasi_p1_to_linker(&mut p1_linker, move |c: &mut WasiHostCtx| (get_ctx_p1)(c)).unwrap();

        let mut ctx_mut = store.as_context_mut();
        let handles = BridgeHandles::create(&p1_linker, &mut ctx_mut).unwrap();

        let preopens = handles.preopens(&mut ctx_mut, &get_ctx);
        assert_eq!(preopens.len(), 1);
        let dir_fd = preopens[0].0;

        let cursor = ctx_mut.data().open_dir_cursor(dir_fd).unwrap();
        let mut collected = Vec::new();
        let mut chunks = 0usize;
        loop {
            let (batch, eof) = cursor
                .read_batch(DIR_READDIR_MAX_ENTRIES, DIR_READDIR_CHUNK_BYTES)
                .unwrap();
            chunks += 1;
            assert!(
                batch.len() <= DIR_READDIR_MAX_ENTRIES,
                "single incremental batch buffered {} entries, exceeding cap {}",
                batch.len(),
                DIR_READDIR_MAX_ENTRIES
            );
            for entry in batch {
                assert_eq!(entry.filetype, FileType::RegularFile);
                collected.push(entry.name);
            }
            if eof {
                break;
            }
        }

        assert!(
            chunks >= 4,
            "expected multi-batch incremental streaming across {total_entries} entries, got {chunks} batch(es)"
        );
        collected.sort();
        assert_eq!(collected, expected);

        let _ = fs::remove_dir_all(&base);
    }

    fn check_mid_scan_arrival(use_async: bool) {
        use super::{AsyncPollWaitFuture, BridgeFactory, SharedTcpStream, WasiPollable};
        use crate::async_rt::{NativeAsyncHostCallContext, TimerRegistration, block_on};
        use std::io::Write;
        use std::net::{TcpListener, TcpStream};
        use std::sync::Mutex;
        use std::time::{Duration, Instant};
        use wtime_component::ResourceTable;

        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let peer = TcpStream::connect(listener.local_addr().unwrap()).unwrap();
        let (server, _) = listener.accept().unwrap();
        server.set_nonblocking(true).unwrap();
        let stream = SharedTcpStream::new(server, None);
        let specs = [
            WasiPollable::TcpRead(Arc::clone(&stream)),
            WasiPollable::TcpWrite(Arc::clone(&stream)),
            WasiPollable::MonotonicDeadline { when_ns: 0 },
            WasiPollable::TcpRead(Arc::clone(&stream)),
        ];

        let engine = Engine::new(&Config::new()).unwrap();
        let mut store = Store::new(&engine, WasiHostCtxBuilder::new().build());
        let mut linker = CoreLinker::new(&engine);
        add_wasi_p1_to_linker(&mut linker, |ctx| ctx).unwrap();
        // The clock lookup sits between the two read subscriptions. Deliver
        // a byte here so the transition doesn't depend on thread scheduling.
        let get_ctx: GetWasiCtx<WasiHostCtx> = Arc::new(move |ctx| {
            if !stream.is_read_ready() {
                (&peer).write_all(b"x").unwrap();
                let deadline = Instant::now() + Duration::from_secs(3);
                while !stream.is_read_ready() {
                    assert!(Instant::now() < deadline, "loopback byte did not arrive");
                    std::thread::yield_now();
                }
            }
            ctx
        });
        let fac = Arc::new(BridgeFactory::new(linker, get_ctx));
        let resources = Arc::new(Mutex::new(ResourceTable::new(8)));
        let mut poll = || {
            let mut ctx = store.as_context_mut();
            if use_async {
                block_on(AsyncPollWaitFuture {
                    ctx: Some(NativeAsyncHostCallContext::from_store(
                        ctx,
                        Arc::clone(&resources),
                    )),
                    fac: Arc::clone(&fac),
                    specs: specs.to_vec(),
                    monotonic_probe: None,
                    io_guards: Vec::new(),
                    timer: TimerRegistration::new(),
                })
                .unwrap()
                .1
            } else {
                let handles = fac.handles_for(&mut ctx, &resources).unwrap();
                handles.poll_many(&mut ctx, &fac.get_ctx, &specs).unwrap()
            }
        };
        assert_eq!(poll(), [1, 2]);
        assert_eq!(poll(), [0, 1, 2, 3]);
    }

    #[test]
    fn duplicate_reads_agree_when_data_arrives_mid_scan() {
        check_mid_scan_arrival(false);
    }

    #[test]
    fn async_duplicate_reads_agree_when_data_arrives_mid_scan() {
        check_mid_scan_arrival(true);
    }

    #[test]
    fn pollable_block_propagates_reactor_registration_error_when_unready() {
        use super::poll_block_tcp_read_with_reactor;
        use crate::wasi_net::SharedTcpStream;
        use std::io::Write;
        use std::net::{TcpListener, TcpStream};
        use wtime_wasi_host::{Errno, OsReactor, ReactorInterest, ReactorToken};

        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let mut peer = TcpStream::connect(addr).unwrap();
        let (server, _) = listener.accept().unwrap();
        server.set_nonblocking(true).unwrap();

        let shared = SharedTcpStream::new(server, None);
        assert!(!shared.is_read_ready());

        // Pre-register the same socket on `reactor` so `poll_block_tcp_read_with_reactor` hits
        // `AlreadyExists` while the socket is still unready: it MUST propagate `Err`, never return
        // `Ok(())` silently on an unready socket.
        let reactor = OsReactor::new().unwrap();
        shared
            .register_in_reactor(&reactor, ReactorToken(99), ReactorInterest::READABLE)
            .unwrap();
        let err = poll_block_tcp_read_with_reactor(&shared, &reactor).unwrap_err();
        assert_eq!(err, Errno::Io);

        // Once the peer actually sends data, the socket IS ready so it returns `Ok(())`.
        peer.write_all(b"ready").unwrap();
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(2);
        while !shared.is_read_ready() && std::time::Instant::now() < deadline {
            std::thread::sleep(std::time::Duration::from_millis(1));
        }
        assert!(shared.is_read_ready());
        assert_eq!(poll_block_tcp_read_with_reactor(&shared, &reactor), Ok(()));

        let _ = reactor.deregister_token(ReactorToken(99));
    }

    #[test]
    fn splice_respects_memory_output_stream_capacity_without_losing_input_bytes() {
        use super::{
            MemoryInputStreamBuffer, MemoryOutputStreamBuffer, WASI_IO_STREAMS, WasiInputStream,
            WasiOutputStream, add_wasi_p2_with_config_to_linker,
        };
        use crate::linker::{NativeComponentLinker, NativeHostCallContext};
        use crate::wasi_net::WasiP2Config;
        use std::sync::Mutex;
        use wtime_component::{ComponentVal, ResourceTable};

        let engine = Engine::new(&Config::new()).unwrap();
        let mut linker = NativeComponentLinker::<WasiHostCtx>::new(&engine);
        let types =
            add_wasi_p2_with_config_to_linker(&mut linker, WasiP2Config::default(), |c| c).unwrap();
        let streams = linker.instances.get(WASI_IO_STREAMS).unwrap();
        let splice_fn = streams
            .funcs
            .get("[method]output-stream.splice")
            .unwrap()
            .clone();
        let blocking_splice_fn = streams
            .funcs
            .get("[method]output-stream.blocking-splice")
            .unwrap()
            .clone();

        let mut store = Store::new(&engine, WasiHostCtxBuilder::new().build());
        let resources = Arc::new(Mutex::new(ResourceTable::new(64)));
        {
            let mut tbl = resources.lock().unwrap();
            for r in linker.collect_all_resources() {
                tbl.register_type(
                    r.type_id,
                    Some(r.name),
                    false,
                    wtime_component::ResourceDestructor::None,
                );
            }
        }

        let src_buf = Arc::new(Mutex::new(MemoryInputStreamBuffer {
            data: b"abcdef".to_vec(),
            cursor: 0,
            closed: false,
        }));
        let mut dst_init = MemoryOutputStreamBuffer::new(10); // 1 byte remaining after 9 bytes
        dst_init.data.extend_from_slice(b"123456789");
        let dst_buf = Arc::new(Mutex::new(dst_init));

        let mut dst2_init = MemoryOutputStreamBuffer::new(4); // 2 bytes remaining after 2 bytes
        dst2_init.data.extend_from_slice(b"xy");
        let dst2_buf = Arc::new(Mutex::new(dst2_init));

        let (src_h, dst_h, dst2_h) = {
            let mut tbl = resources.lock().unwrap();
            let s = tbl
                .new_host_own(
                    types.input_stream,
                    WasiInputStream::Memory(Arc::clone(&src_buf)),
                )
                .unwrap();
            let d1 = tbl
                .new_host_own(
                    types.output_stream,
                    WasiOutputStream::Memory {
                        buf: Arc::clone(&dst_buf),
                        write_permit: 0,
                    },
                )
                .unwrap();
            let d2 = tbl
                .new_host_own(
                    types.output_stream,
                    WasiOutputStream::Memory {
                        buf: Arc::clone(&dst2_buf),
                        write_permit: 0,
                    },
                )
                .unwrap();
            (s, d1, d2)
        };

        // Non-blocking splice(..., 2) with 1 byte remaining MUST splice 1 byte and leave "bcdef".
        let mut ctx = NativeHostCallContext::new(store.as_context_mut(), &resources);
        let out = (splice_fn.callback)(
            &mut ctx,
            &[
                ComponentVal::Borrow(dst_h),
                ComponentVal::Borrow(src_h),
                ComponentVal::U64(2),
            ],
        )
        .unwrap();
        assert_eq!(out, Some(ComponentVal::ok(Some(ComponentVal::U64(1)))));
        assert_eq!(dst_buf.lock().unwrap().data, b"123456789a");
        assert_eq!(src_buf.lock().unwrap().cursor, 1);

        // Non-blocking splice(..., 2) with 0 bytes remaining MUST return Ok(0) and NOT consume src.
        let out2 = (splice_fn.callback)(
            &mut ctx,
            &[
                ComponentVal::Borrow(dst_h),
                ComponentVal::Borrow(src_h),
                ComponentVal::U64(2),
            ],
        )
        .unwrap();
        assert_eq!(out2, Some(ComponentVal::ok(Some(ComponentVal::U64(0)))));
        assert_eq!(src_buf.lock().unwrap().cursor, 1);

        // Blocking splice(..., 2) with 0 bytes remaining MUST error without consuming src.
        let out3 = (blocking_splice_fn.callback)(
            &mut ctx,
            &[
                ComponentVal::Borrow(dst_h),
                ComponentVal::Borrow(src_h),
                ComponentVal::U64(2),
            ],
        )
        .unwrap();
        assert!(
            matches!(out3, Some(ComponentVal::Result(Err(_)))),
            "expected stream error on full memory output stream, got {out3:?}"
        );
        assert_eq!(src_buf.lock().unwrap().cursor, 1);

        // Blocking splice(..., 3) onto dst2 with 2 bytes remaining MUST splice 2 bytes ("bc") and
        // leave "def" intact in src.
        let out4 = (blocking_splice_fn.callback)(
            &mut ctx,
            &[
                ComponentVal::Borrow(dst2_h),
                ComponentVal::Borrow(src_h),
                ComponentVal::U64(3),
            ],
        )
        .unwrap();
        assert_eq!(out4, Some(ComponentVal::ok(Some(ComponentVal::U64(2)))));
        assert_eq!(dst2_buf.lock().unwrap().data, b"xybc");
        assert_eq!(src_buf.lock().unwrap().cursor, 3);
    }

    #[test]
    fn async_blocking_write_zeroes_and_flush_yields_cooperatively_under_tcp_backpressure() {
        use super::{WASI_IO_STREAMS, WasiOutputStream, add_wasi_p2_with_config_async_to_linker};
        use crate::async_rt::{AsyncComponentRuntime, NativeAsyncHostCallContext};
        use crate::linker::NativeComponentLinker;
        use crate::wasi_net::{SharedTcpStream, WasiNetPolicy, WasiP2Config};
        use std::io::Read;
        use std::net::{TcpListener, TcpStream};
        use std::pin::Pin;
        use std::sync::Mutex;
        use std::task::{Context, Poll};
        use std::time::Duration;
        use wtime_component::{ComponentVal, ResourceTable};

        let engine = Engine::new(&Config::new()).unwrap();
        let mut linker = NativeComponentLinker::<WasiHostCtx>::new(&engine);
        let types = add_wasi_p2_with_config_async_to_linker(
            &mut linker,
            WasiP2Config::new()
                .with_net_policy(WasiNetPolicy::AllowLoopbackOnly)
                .with_async_io(true)
                .with_io_timeout(Duration::from_secs(3)),
            |c| c,
        )
        .unwrap();
        let streams = linker.instances.get(WASI_IO_STREAMS).unwrap();
        let bzero_fn = streams
            .funcs
            .get("[method]output-stream.blocking-write-zeroes-and-flush")
            .unwrap()
            .clone();
        let async_cb = bzero_fn
            .async_callback
            .as_ref()
            .expect("blocking-write-zeroes-and-flush must be registered asynchronously")
            .clone();

        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let client = TcpStream::connect(addr).unwrap();
        let (mut server, _) = listener.accept().unwrap();
        client.set_nonblocking(true).unwrap();
        server.set_nonblocking(true).unwrap();

        let shared = SharedTcpStream::new(client, None);
        let mut store = Store::new(&engine, WasiHostCtxBuilder::new().build());
        let resources = Arc::new(Mutex::new(ResourceTable::new(32)));
        let out_h = {
            let mut tbl = resources.lock().unwrap();
            for r in linker.collect_all_resources() {
                tbl.register_type(
                    r.type_id,
                    Some(r.name),
                    false,
                    wtime_component::ResourceDestructor::None,
                );
            }
            tbl.new_host_own(
                types.output_stream,
                WasiOutputStream::Tcp {
                    stream: Arc::clone(&shared),
                    write_permit: 0,
                },
            )
            .unwrap()
        };

        struct YieldOnce(bool);
        impl std::future::Future for YieldOnce {
            type Output = ();
            fn poll(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<()> {
                if self.0 {
                    Poll::Ready(())
                } else {
                    self.0 = true;
                    cx.waker().wake_by_ref();
                    Poll::Pending
                }
            }
        }

        // A nonblocking write can briefly stall and then drain before the
        // host call polls the socket. Keep filling until the actual zero-byte
        // flush yields to the peer on the same executor thread.
        let extra_zeroes = 256usize;
        let total_written = std::cell::Cell::new(0usize);
        let mut drained = Vec::new();

        let rt = AsyncComponentRuntime::new();
        let flush_fut: Pin<Box<dyn std::future::Future<Output = ()> + '_>> = Box::pin(async {
            let mut async_ctx = NativeAsyncHostCallContext::from_store(
                store.as_context_mut(),
                Arc::clone(&resources),
            );
            let chunk = vec![b'Z'; 32 * 1024];
            let mut yielded = false;
            for _ in 0..512 {
                shared.write_nonblocking(&chunk).unwrap();
                total_written.set(total_written.get() + chunk.len());
                let mut flush = async_cb(
                    async_ctx,
                    vec![ComponentVal::Borrow(out_h), ComponentVal::U64(0)],
                );
                let (ctx, res0) = std::future::poll_fn(|cx| {
                    let result = flush.as_mut().poll(cx);
                    yielded |= result.is_pending();
                    result
                })
                .await
                .expect("0-byte async blocking-write-zeroes-and-flush");
                assert_eq!(res0, Some(ComponentVal::ok(None)));
                async_ctx = ctx;
                if yielded {
                    break;
                }
            }
            assert!(
                yielded,
                "flush never yielded after {} bytes",
                total_written.get()
            );

            let (_async_ctx, res_n) = async_cb(
                async_ctx,
                vec![
                    ComponentVal::Borrow(out_h),
                    ComponentVal::U64(extra_zeroes as u64),
                ],
            )
            .await
            .expect("non-zero async blocking-write-zeroes-and-flush");
            assert_eq!(res_n, Some(ComponentVal::ok(None)));
        });
        let drain_fut: Pin<Box<dyn std::future::Future<Output = ()> + '_>> = Box::pin(async {
            let mut buf = [0u8; 16 * 1024];
            let deadline = std::time::Instant::now() + Duration::from_secs(3);
            loop {
                match server.read(&mut buf) {
                    Ok(0) => break,
                    Ok(n) => {
                        drained.extend_from_slice(&buf[..n]);
                        if drained.len() >= total_written.get() + extra_zeroes {
                            break;
                        }
                    }
                    Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                        if std::time::Instant::now() >= deadline {
                            break;
                        }
                        YieldOnce(false).await;
                    }
                    Err(e) => panic!("peer read error: {e}"),
                }
            }
        });

        let _ = rt.run_concurrent(vec![flush_fut, drain_fut]);
        let total_written = total_written.get();
        assert_eq!(drained.len(), total_written + extra_zeroes);
        assert!(drained[..total_written].iter().all(|&b| b == b'Z'));
        assert!(drained[total_written..].iter().all(|&b| b == 0));
    }
}
