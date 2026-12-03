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

use std::collections::VecDeque;
use std::sync::{Arc, Mutex, Weak};

use wtime_aot_host::{
    AsContextMut, Error, Extern, Func, Linker as CoreLinker, Memory, MemoryType, Result,
    StoreContextMut, Val,
};
use wtime_component::{
    ComponentError, ComponentFuncType, ComponentType, ComponentVal, ResourceHandle, ResourceTable,
    ResourceTypeId, ValType, VariantCase, WasiP2Types, fresh_resource_type_id,
};
use wtime_wasi_host::{
    ClockId, DirPerms, Errno, FilePerms, FileType, WASI_SNAPSHOT_PREVIEW1, WasiExit, WasiHostCtx,
    add_to_linker as add_wasi_p1_to_linker, fdflags, fstflags, lookupflags, poll, rights,
};

use crate::instance::NativeComponentInstance;
use crate::linker::{NativeComponentLinker, NativeHostCallContext};
use crate::resource::{NativeResourceDestructor, component_err};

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
/// Interface name for `wasi:cli/run@0.2.0`.
pub const WASI_CLI_RUN: &str = "wasi:cli/run@0.2.0";
/// Interface name for `wasi:filesystem/types@0.2.0`.
pub const WASI_FILESYSTEM_TYPES: &str = "wasi:filesystem/types@0.2.0";
/// Interface name for `wasi:filesystem/preopens@0.2.0`.
pub const WASI_FILESYSTEM_PREOPENS: &str = "wasi:filesystem/preopens@0.2.0";

const IO_CHUNK_BYTES: usize = 64 * 1024;
const DIR_READDIR_CHUNK_BYTES: usize = 4 * 1024;
const DIR_READDIR_MAX_CHUNK_BYTES: usize = IO_CHUNK_BYTES;
const MAX_EMPTY_DIR_REFILLS: usize = 8;
const MAX_RANDOM_BYTES: usize = 16 * 1024 * 1024;
const MAX_POLL_SUBSCRIPTIONS: usize = 4096;
const INITIAL_SCRATCH_PAGES: u32 = 4; // 256 KiB initial bridge scratch
const MAX_SCRATCH_PAGES: u32 = 16; // 1 MiB max bridge scratch
const MAX_SCRATCH_BYTES: usize = (MAX_SCRATCH_PAGES as usize) * 65_536;

type GetWasiCtx<T> = Arc<dyn Fn(&mut T) -> &mut WasiHostCtx + Send + Sync>;

// -----------------------------------------------------------------------------
// Host Resource Payloads
// -----------------------------------------------------------------------------

struct WasiErrorResource {
    message: String,
    errno: Option<Errno>,
}

#[derive(Clone, Copy)]
enum WasiPollable {
    Immediate,
    MonotonicDeadline { when_ns: u64 },
    FdRead { fd: u32 },
    FdWrite { fd: u32 },
}

enum WasiInputStream {
    Stdin { fd: u32, closed: bool },
    File { fd: u32, offset: u64, closed: bool },
}

enum WasiOutputStream {
    Stdio { fd: u32, closed: bool },
    FilePositional { fd: u32, offset: u64, closed: bool },
    FileAppend { fd: u32, closed: bool },
}

struct WasiDescriptor {
    fd: u32,
    is_preopen: bool,
    fd_close_fn: Func,
    scratch_mem: Memory,
}

struct WasiDirEntryStream {
    dir_fd: u32,
    cookie: u64,
    buffer: VecDeque<(String, FileType)>,
    eof: bool,
}

struct DirReadChunk {
    entries: VecDeque<(String, FileType)>,
    next_cookie: u64,
    eof: bool,
}

enum DirReadStep {
    Entry((String, FileType)),
    Eof,
    Refill { dir_fd: u32, cookie: u64 },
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
    fd_readdir: Func,
    fd_sync: Func,
    fd_write: Func,
    path_create_directory: Func,
    path_filestat_get: Func,
    path_open: Func,
    path_readlink: Func,
    path_remove_directory: Func,
    path_rename: Func,
    path_symlink: Func,
    path_unlink_file: Func,
    poll_oneoff: Func,
}

struct BridgeFactory<T> {
    p1_linker: CoreLinker<T>,
    get_ctx: GetWasiCtx<T>,
    cache: Mutex<Vec<(Weak<Mutex<ResourceTable>>, BridgeHandles)>>,
}

impl<T: 'static> BridgeFactory<T> {
    fn new(p1_linker: CoreLinker<T>, get_ctx: GetWasiCtx<T>) -> Self {
        Self {
            p1_linker,
            get_ctx,
            cache: Mutex::new(Vec::new()),
        }
    }

    fn handles_for(
        &self,
        store: &mut StoreContextMut<'_, T>,
        resources: &Arc<Mutex<ResourceTable>>,
    ) -> Result<BridgeHandles> {
        let target_ptr = Arc::as_ptr(resources);
        if let Ok(mut guard) = self.cache.lock() {
            guard.retain(|(w, _)| w.strong_count() > 0);
            if let Some((_, h)) = guard.iter().find(|(w, _)| w.as_ptr() == target_ptr) {
                return Ok(*h);
            }
        }
        let handles = BridgeHandles::create(&self.p1_linker, store)?;
        if let Ok(mut guard) = self.cache.lock() {
            guard.retain(|(w, _)| w.strong_count() > 0);
            guard.push((Arc::downgrade(resources), handles));
        }
        Ok(handles)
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
            fd_readdir: get_fn(store, "fd_readdir")?,
            fd_sync: get_fn(store, "fd_sync")?,
            fd_write: get_fn(store, "fd_write")?,
            path_create_directory: get_fn(store, "path_create_directory")?,
            path_filestat_get: get_fn(store, "path_filestat_get")?,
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
                break;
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
                break;
            }
            data = &data[nwritten..];
        }
        Ok(total)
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

    /// Streams directory entries in bounded 4 KiB cookie-paginated chunks (growing up to 64 KiB
    /// only when a single very long entry cannot fit in 4 KiB).
    fn fd_readdir_chunk<T>(
        &self,
        store: &mut StoreContextMut<'_, T>,
        get_ctx: &GetWasiCtx<T>,
        dir_fd: u32,
        cookie: u64,
    ) -> std::result::Result<DirReadChunk, Errno> {
        let buf_ptr = 16u32;
        let mut buf_len = DIR_READDIR_CHUNK_BYTES as u32;
        loop {
            self.ensure_scratch(store, (buf_ptr as usize) + (buf_len as usize))?;
            self.call_errno(
                store,
                get_ctx,
                self.fd_readdir,
                &[
                    Val::I32(dir_fd as i32),
                    Val::I32(buf_ptr as i32),
                    Val::I32(buf_len as i32),
                    Val::I64(cookie as i64),
                    Val::I32(0),
                ],
            )?;
            let used = self.read_u32(store, 0) as usize;
            if used == 0 {
                return Ok(DirReadChunk {
                    entries: VecDeque::new(),
                    next_cookie: cookie,
                    eof: true,
                });
            }
            if used > buf_len as usize {
                return Err(Errno::Io);
            }
            let raw = self.read_bytes(store, buf_ptr, used)?;
            let mut entries = VecDeque::new();
            let mut next_cookie = cookie;
            let mut parsed_any = false;
            let mut pos = 0usize;
            while pos + 24 <= raw.len() {
                let d_next = u64::from_le_bytes(raw[pos..pos + 8].try_into().unwrap());
                let d_namlen =
                    u32::from_le_bytes(raw[pos + 16..pos + 20].try_into().unwrap()) as usize;
                let d_type = filetype_from_u8(raw[pos + 20]);
                pos += 24;
                if d_namlen > raw.len() - pos {
                    break;
                }
                let name = String::from_utf8_lossy(&raw[pos..pos + d_namlen]).into_owned();
                pos += d_namlen;
                next_cookie = d_next;
                parsed_any = true;
                if name != "." && name != ".." {
                    entries.push_back((name, d_type));
                }
            }
            let eof = used < buf_len as usize;
            if !parsed_any {
                if !eof && (buf_len as usize) < DIR_READDIR_MAX_CHUNK_BYTES {
                    buf_len = DIR_READDIR_MAX_CHUNK_BYTES as u32;
                    continue;
                }
                return Err(Errno::Overflow);
            }
            if !eof && next_cookie <= cookie {
                return Err(Errno::Io);
            }
            return Ok(DirReadChunk {
                entries,
                next_cookie,
                eof,
            });
        }
    }

    /// Non-blocking readiness check for a file descriptor using `poll_oneoff` paired with a
    /// zero-timeout clock subscription so real Unix `poll(2)`/`FIONREAD` never blocks.
    fn poll_fd_ready<T>(
        &self,
        store: &mut StoreContextMut<'_, T>,
        get_ctx: &GetWasiCtx<T>,
        fd: u32,
        write: bool,
    ) -> bool {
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
            return true;
        }
        if self
            .call_errno(
                store,
                get_ctx,
                self.poll_oneoff,
                &[Val::I32(0), Val::I32(128), Val::I32(2), Val::I32(256)],
            )
            .is_err()
        {
            return true;
        }
        let nevents = (self.read_u32(store, 256) as usize).min(2);
        let Ok(raw) = self.read_bytes(store, 128, nevents * 32) else {
            return true;
        };
        for i in 0..nevents {
            let ud = u64::from_le_bytes(raw[i * 32..i * 32 + 8].try_into().unwrap());
            if ud == 1 {
                return true;
            }
        }
        false
    }

    fn poll_block_single<T>(
        &self,
        store: &mut StoreContextMut<'_, T>,
        get_ctx: &GetWasiCtx<T>,
        pollable: WasiPollable,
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
            WasiPollable::FdRead { fd } => {
                sub[8] = poll::EVENTTYPE_FD_READ;
                sub[16..20].copy_from_slice(&fd.to_le_bytes());
            }
            WasiPollable::FdWrite { fd } => {
                sub[8] = poll::EVENTTYPE_FD_WRITE;
                sub[16..20].copy_from_slice(&fd.to_le_bytes());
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

    /// Multiplexes arbitrary combinations of immediate pollables, monotonic deadlines, and OS file
    /// descriptors in a single `wtime-wasi-host` `poll_oneoff` call.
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
        for (idx, &spec) in specs.iter().enumerate() {
            let s = &mut subs_buf[idx * 48..(idx + 1) * 48];
            s[0..8].copy_from_slice(&(idx as u64).to_le_bytes());
            match spec {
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
                WasiPollable::FdRead { fd } => {
                    s[8] = poll::EVENTTYPE_FD_READ;
                    s[16..20].copy_from_slice(&fd.to_le_bytes());
                }
                WasiPollable::FdWrite { fd } => {
                    s[8] = poll::EVENTTYPE_FD_WRITE;
                    s[16..20].copy_from_slice(&fd.to_le_bytes());
                }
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

/// Registers all 13 core WASI Preview 2 (`0.2.0`) interfaces on `linker` backed by the
/// [`WasiHostCtx`] stored in the [`wtime_aot_host::Store`] user data `T`.
///
/// Returns the [`WasiP2Types`] nominal resource type IDs shared across the registered interfaces.
pub fn add_wasi_p2_to_linker<T: 'static>(
    linker: &mut NativeComponentLinker<T>,
    get_ctx: impl Fn(&mut T) -> &mut WasiHostCtx + Send + Sync + 'static,
) -> Result<WasiP2Types> {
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

    register_io_error(linker, types)?;
    register_io_poll(linker, &factory, types)?;
    register_io_streams(linker, &factory, types)?;
    register_clocks(linker, &factory, types)?;
    register_random(linker, &factory)?;
    register_cli(linker, &factory, types)?;
    register_filesystem(linker, &factory, types)?;

    Ok(types)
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
) -> Result<()> {
    let inst = linker.instance(WASI_IO_POLL);
    inst.resource("pollable", types.pollable, NativeResourceDestructor::None)?;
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
                    Ok(*p)
                })?;
                let (mut store, resources) = ctx.split();
                let handles = fac.handles_for(&mut store, resources)?;
                let ready = match spec {
                    WasiPollable::Immediate => true,
                    WasiPollable::MonotonicDeadline { when_ns } => {
                        let now =
                            handles.clock_time(&mut store, &fac.get_ctx, ClockId::Monotonic)?;
                        now >= when_ns
                    }
                    WasiPollable::FdRead { fd } => {
                        handles.poll_fd_ready(&mut store, &fac.get_ctx, fd, false)
                    }
                    WasiPollable::FdWrite { fd } => {
                        handles.poll_fd_ready(&mut store, &fac.get_ctx, fd, true)
                    }
                };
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
                    Ok(*p)
                })?;
                let (mut store, resources) = ctx.split();
                let handles = fac.handles_for(&mut store, resources)?;
                let _ = handles.poll_block_single(&mut store, &fac.get_ctx, spec);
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
                        Ok(*p)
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

fn register_io_streams<T: 'static>(
    linker: &mut NativeComponentLinker<T>,
    factory: &Arc<BridgeFactory<T>>,
    types: WasiP2Types,
) -> Result<()> {
    let inst = linker.instance(WASI_IO_STREAMS);
    inst.resource("error", types.error, NativeResourceDestructor::None)?;
    inst.resource("pollable", types.pollable, NativeResourceDestructor::None)?;
    inst.resource(
        "input-stream",
        types.input_stream,
        NativeResourceDestructor::None,
    )?;
    inst.resource(
        "output-stream",
        types.output_stream,
        NativeResourceDestructor::None,
    )?;
    inst.ty(
        "stream-error",
        ComponentType::Val(stream_error_type(types.error)),
    );

    let err_ty = types.error;
    let poll_ty = types.pollable;
    let in_ty = types.input_stream;
    let out_ty = types.output_stream;
    let s_err = stream_error_type(err_ty);

    for method in [
        "[method]input-stream.read",
        "[method]input-stream.blocking-read",
    ] {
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
                let val = input_stream_read(ctx, &fac, in_ty, err_ty, h, len)?;
                Ok(Some(val))
            },
        )?;
    }

    for method in [
        "[method]input-stream.skip",
        "[method]input-stream.blocking-skip",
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
                let val = match input_stream_read_bytes(ctx, &fac, in_ty, err_ty, h, len)? {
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
                let stream = res.get_payload::<WasiInputStream>(in_ty, h.table_id)?;
                let p = match stream {
                    WasiInputStream::Stdin { fd, .. } | WasiInputStream::File { fd, .. } => {
                        WasiPollable::FdRead { fd: *fd }
                    }
                };
                res.new_host_own(poll_ty, p)
            })?;
            Ok(Some(ComponentVal::Own(pollable)))
        },
    )?;

    inst.func(
        "[method]output-stream.check-write",
        ComponentFuncType::new(
            vec![("self".into(), ValType::Borrow(out_ty))],
            Some(ValType::result(Some(ValType::U64), Some(s_err.clone()))),
        ),
        move |ctx, args| {
            let h = expect_handle(args.first())?;
            let closed = ctx.with_resources(|res| {
                let s = res.get_payload::<WasiOutputStream>(out_ty, h.table_id)?;
                Ok(match s {
                    WasiOutputStream::Stdio { closed, .. }
                    | WasiOutputStream::FilePositional { closed, .. }
                    | WasiOutputStream::FileAppend { closed, .. } => *closed,
                })
            })?;
            if closed {
                Ok(Some(ComponentVal::err(Some(stream_closed_val()))))
            } else {
                Ok(Some(ComponentVal::ok(Some(ComponentVal::U64(
                    IO_CHUNK_BYTES as u64,
                )))))
            }
        },
    )?;

    for method in [
        "[method]output-stream.write",
        "[method]output-stream.blocking-write-and-flush",
    ] {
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
                let res = output_stream_write(ctx, &fac, out_ty, err_ty, h, &bytes)?;
                Ok(Some(res))
            },
        )?;
    }

    for method in [
        "[method]output-stream.flush",
        "[method]output-stream.blocking-flush",
    ] {
        inst.func(
            method,
            ComponentFuncType::new(
                vec![("self".into(), ValType::Borrow(out_ty))],
                Some(ValType::result(None, Some(s_err.clone()))),
            ),
            move |ctx, args| {
                let h = expect_handle(args.first())?;
                let closed = ctx.with_resources(|res| {
                    let s = res.get_payload::<WasiOutputStream>(out_ty, h.table_id)?;
                    Ok(match s {
                        WasiOutputStream::Stdio { closed, .. }
                        | WasiOutputStream::FilePositional { closed, .. }
                        | WasiOutputStream::FileAppend { closed, .. } => *closed,
                    })
                })?;
                if closed {
                    Ok(Some(ComponentVal::err(Some(stream_closed_val()))))
                } else {
                    Ok(Some(ComponentVal::ok(None)))
                }
            },
        )?;
    }

    for method in [
        "[method]output-stream.write-zeroes",
        "[method]output-stream.blocking-write-zeroes-and-flush",
    ] {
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
                let len = (expect_u64(args.get(1))? as usize).min(IO_CHUNK_BYTES);
                let zeroes = vec![0u8; len];
                let res = output_stream_write(ctx, &fac, out_ty, err_ty, h, &zeroes)?;
                Ok(Some(res))
            },
        )?;
    }

    for method in [
        "[method]output-stream.splice",
        "[method]output-stream.blocking-splice",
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
                match input_stream_read_bytes(ctx, &fac, in_ty, err_ty, src_h, len)? {
                    Ok(bytes) => {
                        let count = bytes.len() as u64;
                        match output_stream_write_raw(ctx, &fac, out_ty, err_ty, dst_h, &bytes)? {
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
                let s = res.get_payload::<WasiOutputStream>(out_ty, h.table_id)?;
                let fd = match s {
                    WasiOutputStream::Stdio { fd, .. }
                    | WasiOutputStream::FilePositional { fd, .. }
                    | WasiOutputStream::FileAppend { fd, .. } => *fd,
                };
                res.new_host_own(poll_ty, WasiPollable::FdWrite { fd })
            })?;
            Ok(Some(ComponentVal::Own(pollable)))
        },
    )?;

    Ok(())
}

fn input_stream_read<T: 'static>(
    ctx: &mut NativeHostCallContext<'_, T>,
    factory: &BridgeFactory<T>,
    in_ty: ResourceTypeId,
    err_ty: ResourceTypeId,
    handle: ResourceHandle,
    len: u64,
) -> Result<ComponentVal> {
    match input_stream_read_bytes(ctx, factory, in_ty, err_ty, handle, len)? {
        Ok(bytes) => Ok(ComponentVal::ok(Some(ComponentVal::bytes(&bytes)))),
        Err(se) => Ok(ComponentVal::err(Some(se))),
    }
}

fn input_stream_read_bytes<T: 'static>(
    ctx: &mut NativeHostCallContext<'_, T>,
    factory: &BridgeFactory<T>,
    in_ty: ResourceTypeId,
    err_ty: ResourceTypeId,
    handle: ResourceHandle,
    len: u64,
) -> Result<std::result::Result<Vec<u8>, ComponentVal>> {
    let info = ctx.with_resources(|res| {
        let stream = res.get_payload::<WasiInputStream>(in_ty, handle.table_id)?;
        Ok(match stream {
            WasiInputStream::Stdin { fd, closed } => (false, *fd, 0u64, *closed),
            WasiInputStream::File { fd, offset, closed } => (true, *fd, *offset, *closed),
        })
    })?;
    if info.3 {
        return Ok(Err(stream_closed_val()));
    }
    let want = (len as usize).min(IO_CHUNK_BYTES);
    let read_result = {
        let (mut store, resources) = ctx.split();
        let handles = factory.handles_for(&mut store, resources)?;
        if info.0 {
            handles.fd_pread(&mut store, &factory.get_ctx, info.1, want, info.2)
        } else {
            handles.fd_read(&mut store, &factory.get_ctx, info.1, want)
        }
    };
    match read_result {
        Ok(bytes) => {
            if bytes.is_empty() && want > 0 {
                let _ = ctx.with_resources(|res| {
                    let s = res.get_payload_mut::<WasiInputStream>(in_ty, handle.table_id)?;
                    match s {
                        WasiInputStream::Stdin { closed, .. }
                        | WasiInputStream::File { closed, .. } => *closed = true,
                    }
                    Ok(())
                });
                return Ok(Err(stream_closed_val()));
            }
            if info.0 {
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
        Err(errno) => Ok(Err(make_stream_failed(ctx, err_ty, errno)?)),
    }
}

fn output_stream_write<T: 'static>(
    ctx: &mut NativeHostCallContext<'_, T>,
    factory: &BridgeFactory<T>,
    out_ty: ResourceTypeId,
    err_ty: ResourceTypeId,
    handle: ResourceHandle,
    bytes: &[u8],
) -> Result<ComponentVal> {
    match output_stream_write_raw(ctx, factory, out_ty, err_ty, handle, bytes)? {
        Ok(()) => Ok(ComponentVal::ok(None)),
        Err(se) => Ok(ComponentVal::err(Some(se))),
    }
}

fn output_stream_write_raw<T: 'static>(
    ctx: &mut NativeHostCallContext<'_, T>,
    factory: &BridgeFactory<T>,
    out_ty: ResourceTypeId,
    err_ty: ResourceTypeId,
    handle: ResourceHandle,
    bytes: &[u8],
) -> Result<std::result::Result<(), ComponentVal>> {
    let info = ctx.with_resources(|res| {
        let s = res.get_payload::<WasiOutputStream>(out_ty, handle.table_id)?;
        Ok(match s {
            WasiOutputStream::Stdio { fd, closed } => (0u8, *fd, 0u64, *closed),
            WasiOutputStream::FilePositional { fd, offset, closed } => (1, *fd, *offset, *closed),
            WasiOutputStream::FileAppend { fd, closed } => (2, *fd, 0, *closed),
        })
    })?;
    if info.3 {
        return Ok(Err(stream_closed_val()));
    }
    let write_res = {
        let (mut store, resources) = ctx.split();
        let handles = factory.handles_for(&mut store, resources)?;
        match info.0 {
            1 => handles.fd_pwrite_all(&mut store, &factory.get_ctx, info.1, bytes, info.2),
            2 => handles.fd_append_all(&mut store, &factory.get_ctx, info.1, bytes),
            _ => handles.fd_write_all(&mut store, &factory.get_ctx, info.1, bytes),
        }
    };
    match write_res {
        Ok(written) => {
            if info.0 == 1 {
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
        Err(errno) => Ok(Err(make_stream_failed(ctx, err_ty, errno)?)),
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
        mono.resource("pollable", types.pollable, NativeResourceDestructor::None)?;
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

fn register_cli<T: 'static>(
    linker: &mut NativeComponentLinker<T>,
    factory: &Arc<BridgeFactory<T>>,
    types: WasiP2Types,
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

    // wasi:cli/exit@0.2.0
    {
        let exit = linker.instance(WASI_CLI_EXIT);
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

    // wasi:cli/stdin@0.2.0
    {
        let stdin = linker.instance(WASI_CLI_STDIN);
        stdin.resource(
            "input-stream",
            types.input_stream,
            NativeResourceDestructor::None,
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
            NativeResourceDestructor::None,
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
            NativeResourceDestructor::None,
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
) -> Result<()> {
    let desc_ty = types.descriptor;
    let dir_stream_ty = types.directory_entry_stream;
    let in_ty = types.input_stream;
    let out_ty = types.output_stream;
    let err_ty = types.error;
    let err_code_ty = error_code_enum();

    // Deferred store-aware destructor closing non-preopen WASI file descriptors outside locks.
    let desc_dtor = {
        let get_ctx = Arc::clone(&factory.get_ctx);
        NativeResourceDestructor::host_with_store(move |store, _rep, payload| {
            if let Some(p) = payload
                && let Ok(desc) = p.downcast::<WasiDescriptor>()
                && !desc.is_preopen
            {
                (get_ctx)(store.data_mut()).set_memory(desc.scratch_mem);
                let mut res = [Val::I32(0)];
                let _ = desc
                    .fd_close_fn
                    .call(&mut *store, &[Val::I32(desc.fd as i32)], &mut res);
            }
            Ok(())
        })
    };

    // wasi:filesystem/types@0.2.0
    {
        let fs_types = linker.instance(WASI_FILESYSTEM_TYPES);
        fs_types.resource("descriptor", desc_ty, desc_dtor.clone())?;
        fs_types.resource(
            "directory-entry-stream",
            dir_stream_ty,
            NativeResourceDestructor::None,
        )?;
        fs_types.resource("input-stream", in_ty, NativeResourceDestructor::None)?;
        fs_types.resource("output-stream", out_ty, NativeResourceDestructor::None)?;
        fs_types.resource("error", err_ty, NativeResourceDestructor::None)?;
        fs_types.ty("filesize", ComponentType::Val(ValType::U64));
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
        fs_types.ty("new-timestamp", ComponentType::Val(new_timestamp_type()));

        // read-via-stream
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
                let fd = get_descriptor_fd(ctx, desc_ty, h)?;
                let stream_h = ctx.with_resources(|res| {
                    res.new_host_own(
                        in_ty,
                        WasiInputStream::File {
                            fd,
                            offset,
                            closed: false,
                        },
                    )
                })?;
                Ok(Some(ComponentVal::ok(Some(ComponentVal::Own(stream_h)))))
            },
        )?;

        // write-via-stream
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
                let fd = get_descriptor_fd(ctx, desc_ty, h)?;
                let stream_h = ctx.with_resources(|res| {
                    res.new_host_own(
                        out_ty,
                        WasiOutputStream::FilePositional {
                            fd,
                            offset,
                            closed: false,
                        },
                    )
                })?;
                Ok(Some(ComponentVal::ok(Some(ComponentVal::Own(stream_h)))))
            },
        )?;

        // append-via-stream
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
                let fd = get_descriptor_fd(ctx, desc_ty, h)?;
                let stream_h = ctx.with_resources(|res| {
                    res.new_host_own(out_ty, WasiOutputStream::FileAppend { fd, closed: false })
                })?;
                Ok(Some(ComponentVal::ok(Some(ComponentVal::Own(stream_h)))))
            },
        )?;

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

        // read-directory (bounded 4 KiB cookie-paginated chunks)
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
                    let fd = get_descriptor_fd(ctx, desc_ty, h)?;
                    let first_chunk = {
                        let (mut store, resources) = ctx.split();
                        let handles = fac.handles_for(&mut store, resources)?;
                        handles.fd_readdir_chunk(&mut store, &fac.get_ctx, fd, 0)
                    };
                    match first_chunk {
                        Ok(chunk) => {
                            let stream_h = ctx.with_resources(|res| {
                                res.new_host_own(
                                    dir_stream_ty,
                                    WasiDirEntryStream {
                                        dir_fd: fd,
                                        cookie: chunk.next_cookie,
                                        buffer: chunk.entries,
                                        eof: chunk.eof,
                                    },
                                )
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
                                            fd: new_fd,
                                            is_preopen: false,
                                            fd_close_fn: handles.fd_close,
                                            scratch_mem: handles.mem,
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

        // directory-entry-stream.read-directory-entry (incremental cookie pagination)
        {
            let fac = Arc::clone(factory);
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
                    let mut empty_refills = 0usize;
                    loop {
                        let step = ctx.with_resources(|res| {
                            let stream = res
                                .get_payload_mut::<WasiDirEntryStream>(dir_stream_ty, h.table_id)?;
                            if let Some(item) = stream.buffer.pop_front() {
                                return Ok(DirReadStep::Entry(item));
                            }
                            if stream.eof {
                                return Ok(DirReadStep::Eof);
                            }
                            Ok(DirReadStep::Refill {
                                dir_fd: stream.dir_fd,
                                cookie: stream.cookie,
                            })
                        })?;

                        match step {
                            DirReadStep::Entry((name, ft)) => {
                                let val = ComponentVal::some(ComponentVal::Record(vec![
                                    ("type".into(), p1_filetype_to_p2(ft as u8)),
                                    ("name".into(), ComponentVal::String(name)),
                                ]));
                                return Ok(Some(ComponentVal::ok(Some(val))));
                            }
                            DirReadStep::Eof => {
                                return Ok(Some(ComponentVal::ok(Some(ComponentVal::none()))));
                            }
                            DirReadStep::Refill { dir_fd, cookie } => {
                                let chunk = {
                                    let (mut store, resources) = ctx.split();
                                    let handles = fac.handles_for(&mut store, resources)?;
                                    handles.fd_readdir_chunk(
                                        &mut store,
                                        &fac.get_ctx,
                                        dir_fd,
                                        cookie,
                                    )
                                };
                                match chunk {
                                    Ok(page) => {
                                        let was_empty = page.entries.is_empty();
                                        let eof = page.eof;
                                        ctx.with_resources(|res| {
                                            let stream = res
                                                .get_payload_mut::<WasiDirEntryStream>(
                                                    dir_stream_ty,
                                                    h.table_id,
                                                )?;
                                            stream.buffer = page.entries;
                                            stream.cookie = page.next_cookie;
                                            stream.eof = page.eof;
                                            Ok(())
                                        })?;
                                        if was_empty && !eof {
                                            empty_refills += 1;
                                            if empty_refills >= MAX_EMPTY_DIR_REFILLS {
                                                return Ok(Some(ComponentVal::err(Some(
                                                    errno_to_error_code(Errno::Io),
                                                ))));
                                            }
                                        }
                                    }
                                    Err(e) => {
                                        return Ok(Some(ComponentVal::err(Some(
                                            errno_to_error_code(e),
                                        ))));
                                    }
                                }
                            }
                        }
                    }
                },
            )?;
        }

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
        preopens.resource("descriptor", desc_ty, desc_dtor)?;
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
                                fd,
                                is_preopen: true,
                                fd_close_fn: handles.fd_close,
                                scratch_mem: handles.mem,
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
        Ok(d.fd)
    })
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

fn filetype_from_u8(v: u8) -> FileType {
    match v {
        1 => FileType::BlockDevice,
        2 => FileType::CharacterDevice,
        3 => FileType::Directory,
        4 => FileType::RegularFile,
        5 => FileType::SocketDgram,
        6 => FileType::SocketStream,
        7 => FileType::SymbolicLink,
        _ => FileType::Unknown,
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
    use super::{BridgeHandles, DIR_READDIR_CHUNK_BYTES, GetWasiCtx};
    use std::fs;
    use std::sync::Arc;
    use wtime_aot_host::{AsContextMut, Config, Engine, Linker as CoreLinker, Store};
    use wtime_wasi_host::{
        DirPerms, FilePerms, FileType, WasiHostCtx, WasiHostCtxBuilder,
        add_to_linker as add_wasi_p1_to_linker,
    };

    #[test]
    fn readdir_streams_in_bounded_4kib_chunks() {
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

        let mut cookie = 0u64;
        let mut collected = Vec::new();
        let mut chunks = 0usize;
        let max_expected_per_chunk = DIR_READDIR_CHUNK_BYTES / (24 + 40);
        loop {
            let chunk = handles
                .fd_readdir_chunk(&mut ctx_mut, &get_ctx, dir_fd, cookie)
                .unwrap();
            chunks += 1;
            assert!(
                chunk.entries.len() <= max_expected_per_chunk,
                "single readdir chunk buffered {} entries, exceeding bounded page cap {}",
                chunk.entries.len(),
                max_expected_per_chunk
            );
            for (name, ft) in chunk.entries {
                assert_eq!(ft, FileType::RegularFile);
                collected.push(name);
            }
            if chunk.eof {
                break;
            }
            assert!(
                chunk.next_cookie > cookie,
                "cookie must advance across paginated chunks"
            );
            cookie = chunk.next_cookie;
        }

        assert!(
            chunks >= 4,
            "expected multi-chunk pagination across {total_entries} entries, got {chunks} chunk(s)"
        );
        collected.sort();
        assert_eq!(collected, expected);

        let _ = fs::remove_dir_all(&base);
    }
}
