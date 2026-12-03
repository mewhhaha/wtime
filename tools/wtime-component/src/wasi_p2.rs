//! WASI Preview 2 (`0.2.0`) host interface implementations backed by [`wtime_wasi::WasiCtx`].
//!
//! Wires core WASI `0.2.0` interfaces onto a [`ComponentLinker`]:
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
//! Every I/O operation, clock query, entropy request, exit signal, and capability-confined
//! filesystem access is delegated directly to the supplied [`wtime_wasi::WasiCtx`], preserving
//! full sandbox confinement and observability (`stdout_bytes`, `stderr_bytes`, `exit_code`,
//! deterministic clocks/RNG, and preopened directories).

use std::collections::VecDeque;
use std::sync::{Arc, Mutex};

use wtime_runtime::{Config, Engine, External, Func, Linker, Memory, RunOutcome, Store, Value};
use wtime_wasi::{
    ClockId, DirPerms, Errno, FilePerms, FileType, WASI_SNAPSHOT_PREVIEW1, WasiCtx, fdflags,
    fstflags, instantiate_wasi, lookupflags, poll, register_wasi_preview1, rights,
};

use crate::linker::{ComponentLinker, HostCallContext};
use crate::resource::{ResourceDestructor, fresh_resource_type_id};
use crate::types::{
    ComponentError, ComponentFuncType, ComponentResult, ComponentType, ResourceTypeId, ValType,
    VariantCase,
};
use crate::value::{ComponentVal, ResourceHandle};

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
/// Interface name for `wasi:filesystem/types@0.2.0`.
pub const WASI_FILESYSTEM_TYPES: &str = "wasi:filesystem/types@0.2.0";
/// Interface name for `wasi:filesystem/preopens@0.2.0`.
pub const WASI_FILESYSTEM_PREOPENS: &str = "wasi:filesystem/preopens@0.2.0";

const IO_CHUNK_BYTES: usize = 64 * 1024;
const DIR_READDIR_CHUNK_BYTES: usize = 4 * 1024;
const DIR_READDIR_MAX_CHUNK_BYTES: usize = IO_CHUNK_BYTES;
const MAX_EMPTY_DIR_REFILLS: usize = 8;
const MAX_RANDOM_BYTES: usize = 16 * 1024 * 1024;
const SCRATCH_PAGES: u32 = 16; // 1 MiB internal bridge scratch space
const SCRATCH_SIZE: usize = (SCRATCH_PAGES as usize) * 65_536;

/// Nominal resource type IDs registered by [`add_wasi_p2_to_linker`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct WasiP2Types {
    /// `wasi:io/error@0.2.0::error`
    pub error: ResourceTypeId,
    /// `wasi:io/poll@0.2.0::pollable`
    pub pollable: ResourceTypeId,
    /// `wasi:io/streams@0.2.0::input-stream`
    pub input_stream: ResourceTypeId,
    /// `wasi:io/streams@0.2.0::output-stream`
    pub output_stream: ResourceTypeId,
    /// `wasi:filesystem/types@0.2.0::descriptor`
    pub descriptor: ResourceTypeId,
    /// `wasi:filesystem/types@0.2.0::directory-entry-stream`
    pub directory_entry_stream: ResourceTypeId,
}

// -----------------------------------------------------------------------------
// Host Resource Payloads
// -----------------------------------------------------------------------------

struct WasiErrorResource {
    message: String,
    errno: Option<Errno>,
}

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

/// RAII cleanup guard ensuring a newly opened WASI file descriptor is closed immediately
/// if inserting it into the component's [`crate::ResourceTable`] fails (or unwinds).
struct OwnedFdGuard<'a> {
    bridge: &'a Mutex<WasiP1Bridge>,
    fd: Option<u32>,
}

impl<'a> OwnedFdGuard<'a> {
    fn new(bridge: &'a Mutex<WasiP1Bridge>, fd: u32) -> Self {
        Self {
            bridge,
            fd: Some(fd),
        }
    }

    fn disarm(&mut self) {
        self.fd = None;
    }
}

impl Drop for OwnedFdGuard<'_> {
    fn drop(&mut self) {
        if let Some(fd) = self.fd.take()
            && let Ok(mut guard) = self.bridge.lock()
        {
            let _ = guard.fd_close(fd);
        }
    }
}

// -----------------------------------------------------------------------------
// Internal Bridge Delegating to `wtime_wasi::WasiCtx`
// -----------------------------------------------------------------------------

struct WasiP1Bridge {
    store: Store,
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

impl WasiP1Bridge {
    fn new(ctx: &WasiCtx) -> ComponentResult<Self> {
        let engine = Engine::new(Config::default())?;
        let mut store = Store::new(&engine);
        let mut linker = Linker::new(&engine);
        register_wasi_preview1(&mut store, &mut linker, ctx)?;

        let bridge_bytes = build_p1_bridge_module();
        let module = engine.compile(&bridge_bytes)?;
        let inst = instantiate_wasi(&mut store, &linker, &module, ctx)?;

        let External::Memory(mem) = inst.export(&store, "memory")? else {
            return Err(ComponentError::link("bridge module missing memory"));
        };
        let get_fn = |name: &str| -> ComponentResult<Func> {
            match inst.export(&store, name)? {
                External::Func(f) => Ok(f),
                _ => Err(ComponentError::link(format!(
                    "bridge export '{name}' is not a function"
                ))),
            }
        };

        Ok(Self {
            args_sizes_get: get_fn("args_sizes_get")?,
            args_get: get_fn("args_get")?,
            environ_sizes_get: get_fn("environ_sizes_get")?,
            environ_get: get_fn("environ_get")?,
            clock_res_get: get_fn("clock_res_get")?,
            clock_time_get: get_fn("clock_time_get")?,
            random_get: get_fn("random_get")?,
            proc_exit: get_fn("proc_exit")?,
            fd_close: get_fn("fd_close")?,
            fd_datasync: get_fn("fd_datasync")?,
            fd_fdstat_get: get_fn("fd_fdstat_get")?,
            fd_filestat_get: get_fn("fd_filestat_get")?,
            fd_filestat_set_size: get_fn("fd_filestat_set_size")?,
            fd_filestat_set_times: get_fn("fd_filestat_set_times")?,
            fd_pread: get_fn("fd_pread")?,
            fd_prestat_get: get_fn("fd_prestat_get")?,
            fd_prestat_dir_name: get_fn("fd_prestat_dir_name")?,
            fd_pwrite: get_fn("fd_pwrite")?,
            fd_read: get_fn("fd_read")?,
            fd_readdir: get_fn("fd_readdir")?,
            fd_sync: get_fn("fd_sync")?,
            fd_write: get_fn("fd_write")?,
            path_create_directory: get_fn("path_create_directory")?,
            path_filestat_get: get_fn("path_filestat_get")?,
            path_open: get_fn("path_open")?,
            path_readlink: get_fn("path_readlink")?,
            path_remove_directory: get_fn("path_remove_directory")?,
            path_rename: get_fn("path_rename")?,
            path_symlink: get_fn("path_symlink")?,
            path_unlink_file: get_fn("path_unlink_file")?,
            poll_oneoff: get_fn("poll_oneoff")?,
            store,
            mem,
        })
    }

    fn call_errno(&mut self, func: Func, args: &[Value]) -> Result<(), Errno> {
        let outcome = self.store.invoke(func, args).map_err(|_| Errno::Io)?;
        match outcome {
            RunOutcome::Returned(vals) => match vals.first() {
                Some(Value::I32(0)) => Ok(()),
                Some(Value::I32(code)) => Err(errno_from_raw(*code as u16)),
                _ => Err(Errno::Io),
            },
            _ => Err(Errno::Io),
        }
    }

    fn read_u32(&self, off: u32) -> u32 {
        let b = self
            .store
            .read_memory(self.mem, u64::from(off), 4)
            .unwrap_or_else(|_| vec![0; 4]);
        u32::from_le_bytes([b[0], b[1], b[2], b[3]])
    }

    fn read_u64(&self, off: u32) -> u64 {
        let b = self
            .store
            .read_memory(self.mem, u64::from(off), 8)
            .unwrap_or_else(|_| vec![0; 8]);
        u64::from_le_bytes([b[0], b[1], b[2], b[3], b[4], b[5], b[6], b[7]])
    }

    fn get_string_table(&mut self, sizes_fn: Func, get_fn: Func) -> ComponentResult<Vec<String>> {
        self.call_errno(sizes_fn, &[Value::I32(0), Value::I32(4)])
            .map_err(|e| ComponentError::canon(format!("WASI string table sizes failed: {e}")))?;
        let count = self.read_u32(0) as usize;
        let buf_size = self.read_u32(4) as usize;
        if count == 0 {
            return Ok(Vec::new());
        }
        let ptrs_off = 16usize;
        let ptrs_bytes = count
            .checked_mul(4)
            .ok_or_else(|| ComponentError::limit("WASI string table pointer overflow"))?;
        let buf_off = ptrs_off
            .checked_add(ptrs_bytes)
            .ok_or_else(|| ComponentError::limit("WASI string table offset overflow"))?;
        let end = buf_off
            .checked_add(buf_size)
            .ok_or_else(|| ComponentError::limit("WASI string table size overflow"))?;
        if end > SCRATCH_SIZE {
            return Err(ComponentError::limit(
                "WASI args/env payload exceeds bridge scratch buffer",
            ));
        }
        self.call_errno(
            get_fn,
            &[Value::I32(ptrs_off as i32), Value::I32(buf_off as i32)],
        )
        .map_err(|e| ComponentError::canon(format!("WASI string table get failed: {e}")))?;
        let raw_buf = self.store.read_memory(self.mem, buf_off as u64, buf_size)?;
        let mut out = Vec::with_capacity(count);
        for slice in raw_buf.split(|&b| b == 0).take(count) {
            out.push(String::from_utf8_lossy(slice).into_owned());
        }
        Ok(out)
    }

    fn get_arguments(&mut self) -> ComponentResult<Vec<String>> {
        let f1 = self.args_sizes_get;
        let f2 = self.args_get;
        self.get_string_table(f1, f2)
    }

    fn get_environment(&mut self) -> ComponentResult<Vec<(String, String)>> {
        let f1 = self.environ_sizes_get;
        let f2 = self.environ_get;
        let raw = self.get_string_table(f1, f2)?;
        Ok(raw
            .into_iter()
            .map(|entry| match entry.split_once('=') {
                Some((k, v)) => (k.to_owned(), v.to_owned()),
                None => (entry, String::new()),
            })
            .collect())
    }

    fn clock_time(&mut self, clock_id: ClockId) -> ComponentResult<u64> {
        let f = self.clock_time_get;
        self.call_errno(
            f,
            &[Value::I32(clock_id as i32), Value::I64(0), Value::I32(0)],
        )
        .map_err(|e| ComponentError::canon(format!("clock_time_get failed: {e}")))?;
        Ok(self.read_u64(0))
    }

    fn clock_res(&mut self, clock_id: ClockId) -> ComponentResult<u64> {
        let f = self.clock_res_get;
        self.call_errno(f, &[Value::I32(clock_id as i32), Value::I32(0)])
            .map_err(|e| ComponentError::canon(format!("clock_res_get failed: {e}")))?;
        Ok(self.read_u64(0))
    }

    fn random_bytes(&mut self, len: usize) -> ComponentResult<Vec<u8>> {
        if len > MAX_RANDOM_BYTES {
            return Err(ComponentError::limit(format!(
                "random byte request {len} exceeds cap {MAX_RANDOM_BYTES}"
            )));
        }
        let mut out = Vec::with_capacity(len);
        let f = self.random_get;
        let mut rem = len;
        while rem > 0 {
            let chunk = rem.min(IO_CHUNK_BYTES);
            self.call_errno(f, &[Value::I32(0), Value::I32(chunk as i32)])
                .map_err(|e| ComponentError::canon(format!("random_get failed: {e}")))?;
            let bytes = self.store.read_memory(self.mem, 0, chunk)?;
            out.extend_from_slice(&bytes);
            rem -= chunk;
        }
        Ok(out)
    }

    fn proc_exit(&mut self, code: i32) -> ComponentError {
        let f = self.proc_exit;
        match self.store.invoke(f, &[Value::I32(code)]) {
            Err(err) => ComponentError::from(err),
            Ok(_) => ComponentError::canon(format!("proc_exit({code}) returned unexpectedly")),
        }
    }

    fn fd_read(&mut self, fd: u32, max_len: usize) -> Result<Vec<u8>, Errno> {
        let chunk = max_len.min(IO_CHUNK_BYTES) as u32;
        let data_off = 16u32;
        let mut iov = [0u8; 8];
        iov[0..4].copy_from_slice(&data_off.to_le_bytes());
        iov[4..8].copy_from_slice(&chunk.to_le_bytes());
        self.store
            .write_memory(self.mem, 0, &iov)
            .map_err(|_| Errno::Io)?;
        let f = self.fd_read;
        self.call_errno(
            f,
            &[
                Value::I32(fd as i32),
                Value::I32(0),
                Value::I32(1),
                Value::I32(8),
            ],
        )?;
        let nread = self.read_u32(8) as usize;
        self.store
            .read_memory(self.mem, u64::from(data_off), nread)
            .map_err(|_| Errno::Io)
    }

    fn fd_pread(&mut self, fd: u32, max_len: usize, offset: u64) -> Result<Vec<u8>, Errno> {
        let chunk = max_len.min(IO_CHUNK_BYTES) as u32;
        let data_off = 16u32;
        let mut iov = [0u8; 8];
        iov[0..4].copy_from_slice(&data_off.to_le_bytes());
        iov[4..8].copy_from_slice(&chunk.to_le_bytes());
        self.store
            .write_memory(self.mem, 0, &iov)
            .map_err(|_| Errno::Io)?;
        let f = self.fd_pread;
        self.call_errno(
            f,
            &[
                Value::I32(fd as i32),
                Value::I32(0),
                Value::I32(1),
                Value::I64(offset as i64),
                Value::I32(8),
            ],
        )?;
        let nread = self.read_u32(8) as usize;
        self.store
            .read_memory(self.mem, u64::from(data_off), nread)
            .map_err(|_| Errno::Io)
    }

    fn fd_write_all(&mut self, fd: u32, mut data: &[u8]) -> Result<usize, Errno> {
        let mut total = 0usize;
        let f = self.fd_write;
        while !data.is_empty() {
            let chunk = data.len().min(IO_CHUNK_BYTES);
            let data_off = 16u32;
            let mut iov = [0u8; 8];
            iov[0..4].copy_from_slice(&data_off.to_le_bytes());
            iov[4..8].copy_from_slice(&(chunk as u32).to_le_bytes());
            self.store
                .write_memory(self.mem, 0, &iov)
                .map_err(|_| Errno::Io)?;
            self.store
                .write_memory(self.mem, u64::from(data_off), &data[..chunk])
                .map_err(|_| Errno::Io)?;
            self.call_errno(
                f,
                &[
                    Value::I32(fd as i32),
                    Value::I32(0),
                    Value::I32(1),
                    Value::I32(8),
                ],
            )?;
            let nwritten = self.read_u32(8) as usize;
            total += nwritten;
            if nwritten == 0 {
                break;
            }
            data = &data[nwritten..];
        }
        Ok(total)
    }

    fn fd_pwrite_all(&mut self, fd: u32, mut data: &[u8], mut offset: u64) -> Result<usize, Errno> {
        let mut total = 0usize;
        let f = self.fd_pwrite;
        while !data.is_empty() {
            let chunk = data.len().min(IO_CHUNK_BYTES);
            let data_off = 16u32;
            let mut iov = [0u8; 8];
            iov[0..4].copy_from_slice(&data_off.to_le_bytes());
            iov[4..8].copy_from_slice(&(chunk as u32).to_le_bytes());
            self.store
                .write_memory(self.mem, 0, &iov)
                .map_err(|_| Errno::Io)?;
            self.store
                .write_memory(self.mem, u64::from(data_off), &data[..chunk])
                .map_err(|_| Errno::Io)?;
            self.call_errno(
                f,
                &[
                    Value::I32(fd as i32),
                    Value::I32(0),
                    Value::I32(1),
                    Value::I64(offset as i64),
                    Value::I32(8),
                ],
            )?;
            let nwritten = self.read_u32(8) as usize;
            total += nwritten;
            offset = offset.saturating_add(nwritten as u64);
            if nwritten == 0 {
                break;
            }
            data = &data[nwritten..];
        }
        Ok(total)
    }

    fn fd_close(&mut self, fd: u32) -> Result<(), Errno> {
        let f = self.fd_close;
        self.call_errno(f, &[Value::I32(fd as i32)])
    }

    fn fd_sync(&mut self, fd: u32) -> Result<(), Errno> {
        let f = self.fd_sync;
        self.call_errno(f, &[Value::I32(fd as i32)])
    }

    fn fd_datasync(&mut self, fd: u32) -> Result<(), Errno> {
        let f = self.fd_datasync;
        self.call_errno(f, &[Value::I32(fd as i32)])
    }

    fn fd_fdstat_get(&mut self, fd: u32) -> Result<FdStatInfo, Errno> {
        let f = self.fd_fdstat_get;
        self.call_errno(f, &[Value::I32(fd as i32), Value::I32(0)])?;
        let raw = self
            .store
            .read_memory(self.mem, 0, 24)
            .map_err(|_| Errno::Io)?;
        Ok(FdStatInfo {
            filetype: raw[0],
            flags: u16::from_le_bytes([raw[2], raw[3]]),
            rights_base: u64::from_le_bytes(raw[8..16].try_into().unwrap()),
        })
    }

    fn fd_filestat_get(&mut self, fd: u32) -> Result<FileStatInfo, Errno> {
        let f = self.fd_filestat_get;
        self.call_errno(f, &[Value::I32(fd as i32), Value::I32(0)])?;
        self.read_filestat(0)
    }

    fn read_filestat(&self, off: u32) -> Result<FileStatInfo, Errno> {
        let raw = self
            .store
            .read_memory(self.mem, u64::from(off), 64)
            .map_err(|_| Errno::Io)?;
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

    fn fd_filestat_set_size(&mut self, fd: u32, size: u64) -> Result<(), Errno> {
        let f = self.fd_filestat_set_size;
        self.call_errno(f, &[Value::I32(fd as i32), Value::I64(size as i64)])
    }

    fn fd_filestat_set_times(
        &mut self,
        fd: u32,
        atim: u64,
        mtim: u64,
        flags: u16,
    ) -> Result<(), Errno> {
        let f = self.fd_filestat_set_times;
        self.call_errno(
            f,
            &[
                Value::I32(fd as i32),
                Value::I64(atim as i64),
                Value::I64(mtim as i64),
                Value::I32(i32::from(flags)),
            ],
        )
    }

    fn preopens(&mut self) -> Vec<(u32, String)> {
        let mut out = Vec::new();
        let f_get = self.fd_prestat_get;
        let f_name = self.fd_prestat_dir_name;
        for fd in 3u32..4096 {
            if self
                .call_errno(f_get, &[Value::I32(fd as i32), Value::I32(0)])
                .is_err()
            {
                break;
            }
            let tag = self
                .store
                .read_memory(self.mem, 0, 1)
                .map(|b| b[0])
                .unwrap_or(1);
            if tag != 0 {
                continue;
            }
            let name_len = self.read_u32(4) as usize;
            if name_len + 16 > SCRATCH_SIZE {
                continue;
            }
            if self
                .call_errno(
                    f_name,
                    &[
                        Value::I32(fd as i32),
                        Value::I32(16),
                        Value::I32(name_len as i32),
                    ],
                )
                .is_ok()
                && let Ok(bytes) = self.store.read_memory(self.mem, 16, name_len)
            {
                out.push((fd, String::from_utf8_lossy(&bytes).into_owned()));
            }
        }
        out
    }

    fn write_path(&mut self, off: u32, path: &str) -> Result<(u32, u32), Errno> {
        let bytes = path.as_bytes();
        let end = (off as usize)
            .checked_add(bytes.len())
            .ok_or(Errno::NameTooLong)?;
        if end > SCRATCH_SIZE {
            return Err(Errno::NameTooLong);
        }
        self.store
            .write_memory(self.mem, u64::from(off), bytes)
            .map_err(|_| Errno::Io)?;
        Ok((off, bytes.len() as u32))
    }

    #[allow(clippy::too_many_arguments)]
    fn path_open(
        &mut self,
        dir_fd: u32,
        dirflags: u32,
        path: &str,
        open_flags: u32,
        rights_base: u64,
        rights_inh: u64,
        fd_flags: u32,
    ) -> Result<u32, Errno> {
        let (p_ptr, p_len) = self.write_path(16, path)?;
        let f = self.path_open;
        self.call_errno(
            f,
            &[
                Value::I32(dir_fd as i32),
                Value::I32(dirflags as i32),
                Value::I32(p_ptr as i32),
                Value::I32(p_len as i32),
                Value::I32(open_flags as i32),
                Value::I64(rights_base as i64),
                Value::I64(rights_inh as i64),
                Value::I32(fd_flags as i32),
                Value::I32(0),
            ],
        )?;
        Ok(self.read_u32(0))
    }

    fn path_filestat_get(
        &mut self,
        dir_fd: u32,
        flags: u32,
        path: &str,
    ) -> Result<FileStatInfo, Errno> {
        let (p_ptr, p_len) = self.write_path(128, path)?;
        let f = self.path_filestat_get;
        self.call_errno(
            f,
            &[
                Value::I32(dir_fd as i32),
                Value::I32(flags as i32),
                Value::I32(p_ptr as i32),
                Value::I32(p_len as i32),
                Value::I32(0),
            ],
        )?;
        self.read_filestat(0)
    }

    fn path_create_directory(&mut self, dir_fd: u32, path: &str) -> Result<(), Errno> {
        let (p_ptr, p_len) = self.write_path(16, path)?;
        let f = self.path_create_directory;
        self.call_errno(
            f,
            &[
                Value::I32(dir_fd as i32),
                Value::I32(p_ptr as i32),
                Value::I32(p_len as i32),
            ],
        )
    }

    fn path_unlink_file(&mut self, dir_fd: u32, path: &str) -> Result<(), Errno> {
        let (p_ptr, p_len) = self.write_path(16, path)?;
        let f = self.path_unlink_file;
        self.call_errno(
            f,
            &[
                Value::I32(dir_fd as i32),
                Value::I32(p_ptr as i32),
                Value::I32(p_len as i32),
            ],
        )
    }

    fn path_remove_directory(&mut self, dir_fd: u32, path: &str) -> Result<(), Errno> {
        let (p_ptr, p_len) = self.write_path(16, path)?;
        let f = self.path_remove_directory;
        self.call_errno(
            f,
            &[
                Value::I32(dir_fd as i32),
                Value::I32(p_ptr as i32),
                Value::I32(p_len as i32),
            ],
        )
    }

    fn path_rename(
        &mut self,
        old_fd: u32,
        old_path: &str,
        new_fd: u32,
        new_path: &str,
    ) -> Result<(), Errno> {
        let (op, ol) = self.write_path(16, old_path)?;
        let next_off = op
            .checked_add(ol)
            .and_then(|v| v.checked_add(16))
            .ok_or(Errno::NameTooLong)?;
        let (np, nl) = self.write_path(next_off, new_path)?;
        let f = self.path_rename;
        self.call_errno(
            f,
            &[
                Value::I32(old_fd as i32),
                Value::I32(op as i32),
                Value::I32(ol as i32),
                Value::I32(new_fd as i32),
                Value::I32(np as i32),
                Value::I32(nl as i32),
            ],
        )
    }

    fn path_readlink(&mut self, dir_fd: u32, path: &str) -> Result<String, Errno> {
        let (p_ptr, p_len) = self.write_path(16, path)?;
        let buf_ptr = 65_536u32;
        let buf_len = 65_536u32;
        let f = self.path_readlink;
        self.call_errno(
            f,
            &[
                Value::I32(dir_fd as i32),
                Value::I32(p_ptr as i32),
                Value::I32(p_len as i32),
                Value::I32(buf_ptr as i32),
                Value::I32(buf_len as i32),
                Value::I32(0),
            ],
        )?;
        let used = self.read_u32(0) as usize;
        let raw = self
            .store
            .read_memory(self.mem, u64::from(buf_ptr), used)
            .map_err(|_| Errno::Io)?;
        String::from_utf8(raw).map_err(|_| Errno::Ilseq)
    }

    fn path_symlink(&mut self, old_path: &str, dir_fd: u32, new_path: &str) -> Result<(), Errno> {
        let (op, ol) = self.write_path(16, old_path)?;
        let next_off = op
            .checked_add(ol)
            .and_then(|v| v.checked_add(16))
            .ok_or(Errno::NameTooLong)?;
        let (np, nl) = self.write_path(next_off, new_path)?;
        let f = self.path_symlink;
        self.call_errno(
            f,
            &[
                Value::I32(op as i32),
                Value::I32(ol as i32),
                Value::I32(dir_fd as i32),
                Value::I32(np as i32),
                Value::I32(nl as i32),
            ],
        )
    }

    fn fd_readdir_chunk(&mut self, dir_fd: u32, cookie: u64) -> Result<DirReadChunk, Errno> {
        let buf_ptr = 16u32;
        let mut buf_len = DIR_READDIR_CHUNK_BYTES as u32;
        let f = self.fd_readdir;
        loop {
            self.call_errno(
                f,
                &[
                    Value::I32(dir_fd as i32),
                    Value::I32(buf_ptr as i32),
                    Value::I32(buf_len as i32),
                    Value::I64(cookie as i64),
                    Value::I32(0),
                ],
            )?;
            let used = self.read_u32(0) as usize;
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
            let raw = self
                .store
                .read_memory(self.mem, u64::from(buf_ptr), used)
                .map_err(|_| Errno::Io)?;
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

    fn poll_clock_abstime(&mut self, clock_id: ClockId, when_ns: u64) -> Result<(), Errno> {
        let mut sub = [0u8; 48];
        sub[8] = poll::EVENTTYPE_CLOCK;
        sub[16..20].copy_from_slice(&(clock_id as u32).to_le_bytes());
        sub[24..32].copy_from_slice(&when_ns.to_le_bytes());
        sub[40..42].copy_from_slice(&poll::SUBCLOCKFLAGS_ABSTIME.to_le_bytes());
        self.store
            .write_memory(self.mem, 0, &sub)
            .map_err(|_| Errno::Io)?;
        let f = self.poll_oneoff;
        self.call_errno(
            f,
            &[
                Value::I32(0),
                Value::I32(64),
                Value::I32(1),
                Value::I32(128),
            ],
        )
    }

    fn poll_fd_ready(&mut self, fd: u32, write: bool) -> bool {
        let mut sub = [0u8; 48];
        sub[8] = if write {
            poll::EVENTTYPE_FD_WRITE
        } else {
            poll::EVENTTYPE_FD_READ
        };
        sub[16..20].copy_from_slice(&fd.to_le_bytes());
        if self.store.write_memory(self.mem, 0, &sub).is_err() {
            return true;
        }
        let f = self.poll_oneoff;
        if self
            .call_errno(
                f,
                &[
                    Value::I32(0),
                    Value::I32(64),
                    Value::I32(1),
                    Value::I32(128),
                ],
            )
            .is_err()
        {
            return true;
        }
        self.read_u32(128) > 0
    }
}

/// Synthesizes a minimal core WebAssembly module importing all needed `wasi_snapshot_preview1`
/// functions, defining a scratch memory, and re-exporting them so [`WasiP1Bridge`] can invoke
/// `wtime-wasi` directly without modifying `tools/wtime-wasi`.
fn build_p1_bridge_module() -> Vec<u8> {
    fn leb_u32(out: &mut Vec<u8>, mut v: u32) {
        loop {
            let b = (v & 0x7f) as u8;
            v >>= 7;
            if v == 0 {
                out.push(b);
                break;
            }
            out.push(b | 0x80);
        }
    }
    fn push_str(out: &mut Vec<u8>, s: &str) {
        leb_u32(out, s.len() as u32);
        out.extend_from_slice(s.as_bytes());
    }
    fn section(out: &mut Vec<u8>, id: u8, body: &[u8]) {
        out.push(id);
        leb_u32(out, body.len() as u32);
        out.extend_from_slice(body);
    }

    const I32: u8 = 0x7f;
    const I64: u8 = 0x7e;

    // Distinct core function signatures needed.
    let sigs: &[(&[u8], &[u8])] = &[
        (&[I32, I32], &[I32]),                                    // 0
        (&[I32, I64, I32], &[I32]),                               // 1
        (&[I32], &[]),                                            // 2 (proc_exit)
        (&[I32], &[I32]),                                         // 3
        (&[I32, I64], &[I32]),                                    // 4
        (&[I32, I64, I64, I32], &[I32]),                          // 5
        (&[I32, I32, I32, I64, I32], &[I32]),                     // 6
        (&[I32, I32, I32], &[I32]),                               // 7
        (&[I32, I32, I32, I32], &[I32]),                          // 8
        (&[I32, I32, I32, I32, I32], &[I32]),                     // 9
        (&[I32, I32, I32, I32, I32, I64, I64, I32, I32], &[I32]), // 10 (path_open)
        (&[I32, I32, I32, I32, I32, I32], &[I32]),                // 11
    ];

    let imports: &[(&str, u32)] = &[
        ("args_sizes_get", 0),
        ("args_get", 0),
        ("environ_sizes_get", 0),
        ("environ_get", 0),
        ("clock_res_get", 0),
        ("clock_time_get", 1),
        ("random_get", 0),
        ("proc_exit", 2),
        ("fd_close", 3),
        ("fd_datasync", 3),
        ("fd_fdstat_get", 0),
        ("fd_filestat_get", 0),
        ("fd_filestat_set_size", 4),
        ("fd_filestat_set_times", 5),
        ("fd_pread", 6),
        ("fd_prestat_get", 0),
        ("fd_prestat_dir_name", 7),
        ("fd_pwrite", 6),
        ("fd_read", 8),
        ("fd_readdir", 6),
        ("fd_sync", 3),
        ("fd_write", 8),
        ("path_create_directory", 7),
        ("path_filestat_get", 9),
        ("path_open", 10),
        ("path_readlink", 11),
        ("path_remove_directory", 7),
        ("path_rename", 11),
        ("path_symlink", 9),
        ("path_unlink_file", 7),
        ("poll_oneoff", 8),
    ];

    let mut wasm = vec![0x00, 0x61, 0x73, 0x6d, 0x01, 0x00, 0x00, 0x00];

    // Type section (1)
    let mut type_sec = Vec::new();
    leb_u32(&mut type_sec, sigs.len() as u32);
    for (params, results) in sigs {
        type_sec.push(0x60);
        leb_u32(&mut type_sec, params.len() as u32);
        type_sec.extend_from_slice(params);
        leb_u32(&mut type_sec, results.len() as u32);
        type_sec.extend_from_slice(results);
    }
    section(&mut wasm, 1, &type_sec);

    // Import section (2)
    let mut imp_sec = Vec::new();
    leb_u32(&mut imp_sec, imports.len() as u32);
    for (name, sig_idx) in imports {
        push_str(&mut imp_sec, WASI_SNAPSHOT_PREVIEW1);
        push_str(&mut imp_sec, name);
        imp_sec.push(0x00); // func
        leb_u32(&mut imp_sec, *sig_idx);
    }
    section(&mut wasm, 2, &imp_sec);

    // Memory section (5): 16 pages min/max
    let mut mem_sec = Vec::new();
    leb_u32(&mut mem_sec, 1);
    mem_sec.push(0x01); // has max
    leb_u32(&mut mem_sec, SCRATCH_PAGES);
    leb_u32(&mut mem_sec, SCRATCH_PAGES);
    section(&mut wasm, 5, &mem_sec);

    // Export section (7): memory + all imported functions
    let mut exp_sec = Vec::new();
    leb_u32(&mut exp_sec, (imports.len() + 1) as u32);
    push_str(&mut exp_sec, "memory");
    exp_sec.push(0x02); // memory
    leb_u32(&mut exp_sec, 0);
    for (idx, (name, _)) in imports.iter().enumerate() {
        push_str(&mut exp_sec, name);
        exp_sec.push(0x00); // func
        leb_u32(&mut exp_sec, idx as u32);
    }
    section(&mut wasm, 7, &exp_sec);

    wasm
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
// Registration Entry Point
// -----------------------------------------------------------------------------

/// Registers all core WASI Preview 2 (`0.2.0`) interfaces on `linker` backed by `ctx`.
///
/// Returns the [`WasiP2Types`] nominal resource type IDs shared across the registered interfaces.
pub fn add_wasi_p2_to_linker(
    linker: &mut ComponentLinker,
    ctx: &WasiCtx,
) -> ComponentResult<WasiP2Types> {
    let bridge = Arc::new(Mutex::new(WasiP1Bridge::new(ctx)?));

    let types = WasiP2Types {
        error: fresh_resource_type_id(),
        pollable: fresh_resource_type_id(),
        input_stream: fresh_resource_type_id(),
        output_stream: fresh_resource_type_id(),
        descriptor: fresh_resource_type_id(),
        directory_entry_stream: fresh_resource_type_id(),
    };

    register_io_error(linker, types)?;
    register_io_poll(linker, &bridge, types)?;
    register_io_streams(linker, &bridge, types)?;
    register_clocks(linker, &bridge, types)?;
    register_random(linker, &bridge)?;
    register_cli(linker, &bridge, types)?;
    register_filesystem(linker, &bridge, types)?;

    Ok(types)
}

fn register_io_error(linker: &mut ComponentLinker, types: WasiP2Types) -> ComponentResult<()> {
    let inst = linker.instance(WASI_IO_ERROR);
    inst.resource("error", types.error, ResourceDestructor::None)?;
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

fn register_io_poll(
    linker: &mut ComponentLinker,
    bridge: &Arc<Mutex<WasiP1Bridge>>,
    types: WasiP2Types,
) -> ComponentResult<()> {
    let inst = linker.instance(WASI_IO_POLL);
    inst.resource("pollable", types.pollable, ResourceDestructor::None)?;
    let poll_ty = types.pollable;

    {
        let br = Arc::clone(bridge);
        inst.func(
            "[method]pollable.ready",
            ComponentFuncType::new(
                vec![("self".into(), ValType::Borrow(poll_ty))],
                Some(ValType::Bool),
            ),
            move |ctx, args| {
                let h = expect_handle(args.first())?;
                let kind = ctx.with_resources(|res| {
                    let p = res.get_payload::<WasiPollable>(poll_ty, h.table_id)?;
                    Ok(match p {
                        WasiPollable::Immediate => (0u8, 0u64, 0u32),
                        WasiPollable::MonotonicDeadline { when_ns } => (1, *when_ns, 0),
                        WasiPollable::FdRead { fd } => (2, 0, *fd),
                        WasiPollable::FdWrite { fd } => (3, 0, *fd),
                    })
                })?;
                let ready = match kind {
                    (0, _, _) => true,
                    (1, when_ns, _) => {
                        let now = lock_bridge(&br)?.clock_time(ClockId::Monotonic)?;
                        now >= when_ns
                    }
                    (2, _, fd) => lock_bridge(&br)?.poll_fd_ready(fd, false),
                    (3, _, fd) => lock_bridge(&br)?.poll_fd_ready(fd, true),
                    _ => true,
                };
                Ok(Some(ComponentVal::Bool(ready)))
            },
        )?;
    }

    {
        let br = Arc::clone(bridge);
        inst.func(
            "[method]pollable.block",
            ComponentFuncType::new(vec![("self".into(), ValType::Borrow(poll_ty))], None),
            move |ctx, args| {
                let h = expect_handle(args.first())?;
                let deadline = ctx.with_resources(|res| {
                    let p = res.get_payload::<WasiPollable>(poll_ty, h.table_id)?;
                    Ok(match p {
                        WasiPollable::MonotonicDeadline { when_ns } => Some(*when_ns),
                        _ => None,
                    })
                })?;
                if let Some(when_ns) = deadline {
                    let _ = lock_bridge(&br)?.poll_clock_abstime(ClockId::Monotonic, when_ns);
                }
                Ok(None)
            },
        )?;
    }

    {
        let br = Arc::clone(bridge);
        inst.func(
            "poll",
            ComponentFuncType::new(
                vec![("in".into(), ValType::list(ValType::Borrow(poll_ty)))],
                Some(ValType::list(ValType::U32)),
            ),
            move |ctx, args| {
                let Some(ComponentVal::List(items)) = args.first() else {
                    return Err(ComponentError::canon(
                        "poll expected list<borrow<pollable>>",
                    ));
                };
                if items.is_empty() {
                    return Err(ComponentError::canon("poll list must not be empty"));
                }
                let mut specs = Vec::with_capacity(items.len());
                for item in items {
                    let h = expect_handle(Some(item))?;
                    let spec = ctx.with_resources(|res| {
                        let p = res.get_payload::<WasiPollable>(poll_ty, h.table_id)?;
                        Ok(match p {
                            WasiPollable::Immediate => (0u8, 0u64, 0u32),
                            WasiPollable::MonotonicDeadline { when_ns } => (1, *when_ns, 0),
                            WasiPollable::FdRead { fd } => (2, 0, *fd),
                            WasiPollable::FdWrite { fd } => (3, 0, *fd),
                        })
                    })?;
                    specs.push(spec);
                }
                let mut ready = Vec::new();
                let mut min_deadline: Option<u64> = None;
                {
                    let mut guard = lock_bridge(&br)?;
                    let now = guard.clock_time(ClockId::Monotonic)?;
                    for (idx, &(kind, when_ns, fd)) in specs.iter().enumerate() {
                        let is_ready = match kind {
                            0 => true,
                            1 => {
                                if now >= when_ns {
                                    true
                                } else {
                                    min_deadline =
                                        Some(min_deadline.map_or(when_ns, |m| m.min(when_ns)));
                                    false
                                }
                            }
                            2 => guard.poll_fd_ready(fd, false),
                            3 => guard.poll_fd_ready(fd, true),
                            _ => true,
                        };
                        if is_ready {
                            ready.push(ComponentVal::U32(idx as u32));
                        }
                    }
                    if ready.is_empty()
                        && let Some(when_ns) = min_deadline
                    {
                        let _ = guard.poll_clock_abstime(ClockId::Monotonic, when_ns);
                        for (idx, &(kind, w, _)) in specs.iter().enumerate() {
                            if kind == 1 && w <= when_ns {
                                ready.push(ComponentVal::U32(idx as u32));
                            }
                        }
                    }
                }
                Ok(Some(ComponentVal::List(ready)))
            },
        )?;
    }

    Ok(())
}

fn register_io_streams(
    linker: &mut ComponentLinker,
    bridge: &Arc<Mutex<WasiP1Bridge>>,
    types: WasiP2Types,
) -> ComponentResult<()> {
    let inst = linker.instance(WASI_IO_STREAMS);
    inst.resource("error", types.error, ResourceDestructor::None)?;
    inst.resource("pollable", types.pollable, ResourceDestructor::None)?;
    inst.resource("input-stream", types.input_stream, ResourceDestructor::None)?;
    inst.resource(
        "output-stream",
        types.output_stream,
        ResourceDestructor::None,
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

    // input-stream.read & blocking-read
    for method in [
        "[method]input-stream.read",
        "[method]input-stream.blocking-read",
    ] {
        let br = Arc::clone(bridge);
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
                let read_res = input_stream_read(ctx, &br, in_ty, err_ty, h, len)?;
                Ok(Some(read_res))
            },
        )?;
    }

    // input-stream.skip & blocking-skip
    for method in [
        "[method]input-stream.skip",
        "[method]input-stream.blocking-skip",
    ] {
        let br = Arc::clone(bridge);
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
                let val = match input_stream_read_bytes(ctx, &br, in_ty, err_ty, h, len)? {
                    Ok(bytes) => ComponentVal::ok(Some(ComponentVal::U64(bytes.len() as u64))),
                    Err(se) => ComponentVal::err(Some(se)),
                };
                Ok(Some(val))
            },
        )?;
    }

    // input-stream.subscribe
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

    // output-stream.check-write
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

    // output-stream.write & blocking-write-and-flush
    for method in [
        "[method]output-stream.write",
        "[method]output-stream.blocking-write-and-flush",
    ] {
        let br = Arc::clone(bridge);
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
                    .ok_or_else(|| ComponentError::canon("missing contents argument"))?
                    .as_bytes()?;
                let res = output_stream_write(ctx, &br, out_ty, err_ty, h, &bytes)?;
                Ok(Some(res))
            },
        )?;
    }

    // output-stream.flush & blocking-flush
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

    // output-stream.write-zeroes & blocking-write-zeroes-and-flush
    for method in [
        "[method]output-stream.write-zeroes",
        "[method]output-stream.blocking-write-zeroes-and-flush",
    ] {
        let br = Arc::clone(bridge);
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
                let res = output_stream_write(ctx, &br, out_ty, err_ty, h, &zeroes)?;
                Ok(Some(res))
            },
        )?;
    }

    // output-stream.splice & blocking-splice
    for method in [
        "[method]output-stream.splice",
        "[method]output-stream.blocking-splice",
    ] {
        let br = Arc::clone(bridge);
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
                match input_stream_read_bytes(ctx, &br, in_ty, err_ty, src_h, len)? {
                    Ok(bytes) => {
                        let count = bytes.len() as u64;
                        match output_stream_write_raw(ctx, &br, out_ty, err_ty, dst_h, &bytes)? {
                            Ok(()) => Ok(Some(ComponentVal::ok(Some(ComponentVal::U64(count))))),
                            Err(se) => Ok(Some(ComponentVal::err(Some(se)))),
                        }
                    }
                    Err(se) => Ok(Some(ComponentVal::err(Some(se)))),
                }
            },
        )?;
    }

    // output-stream.subscribe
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

fn input_stream_read(
    ctx: &mut HostCallContext<'_>,
    bridge: &Arc<Mutex<WasiP1Bridge>>,
    in_ty: ResourceTypeId,
    err_ty: ResourceTypeId,
    handle: ResourceHandle,
    len: u64,
) -> ComponentResult<ComponentVal> {
    match input_stream_read_bytes(ctx, bridge, in_ty, err_ty, handle, len)? {
        Ok(bytes) => Ok(ComponentVal::ok(Some(ComponentVal::bytes(&bytes)))),
        Err(se) => Ok(ComponentVal::err(Some(se))),
    }
}

fn input_stream_read_bytes(
    ctx: &mut HostCallContext<'_>,
    bridge: &Arc<Mutex<WasiP1Bridge>>,
    in_ty: ResourceTypeId,
    err_ty: ResourceTypeId,
    handle: ResourceHandle,
    len: u64,
) -> ComponentResult<Result<Vec<u8>, ComponentVal>> {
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
        let mut guard = lock_bridge(bridge)?;
        if info.0 {
            guard.fd_pread(info.1, want, info.2)
        } else {
            guard.fd_read(info.1, want)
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

fn output_stream_write(
    ctx: &mut HostCallContext<'_>,
    bridge: &Arc<Mutex<WasiP1Bridge>>,
    out_ty: ResourceTypeId,
    err_ty: ResourceTypeId,
    handle: ResourceHandle,
    bytes: &[u8],
) -> ComponentResult<ComponentVal> {
    match output_stream_write_raw(ctx, bridge, out_ty, err_ty, handle, bytes)? {
        Ok(()) => Ok(ComponentVal::ok(None)),
        Err(se) => Ok(ComponentVal::err(Some(se))),
    }
}

fn output_stream_write_raw(
    ctx: &mut HostCallContext<'_>,
    bridge: &Arc<Mutex<WasiP1Bridge>>,
    out_ty: ResourceTypeId,
    err_ty: ResourceTypeId,
    handle: ResourceHandle,
    bytes: &[u8],
) -> ComponentResult<Result<(), ComponentVal>> {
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
        let mut guard = lock_bridge(bridge)?;
        if info.0 == 1 {
            guard.fd_pwrite_all(info.1, bytes, info.2)
        } else {
            guard.fd_write_all(info.1, bytes)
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

fn make_stream_failed(
    ctx: &HostCallContext<'_>,
    err_ty: ResourceTypeId,
    errno: Errno,
) -> ComponentResult<ComponentVal> {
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

fn register_clocks(
    linker: &mut ComponentLinker,
    bridge: &Arc<Mutex<WasiP1Bridge>>,
    types: WasiP2Types,
) -> ComponentResult<()> {
    // wasi:clocks/wall-clock@0.2.0
    {
        let wall = linker.instance(WASI_CLOCKS_WALL);
        wall.ty("datetime", ComponentType::Val(datetime_type()));
        {
            let br = Arc::clone(bridge);
            wall.func(
                "now",
                ComponentFuncType::new(vec![], Some(datetime_type())),
                move |_ctx, _args| {
                    let ns = lock_bridge(&br)?.clock_time(ClockId::Realtime)?;
                    Ok(Some(ns_to_datetime_val(ns)))
                },
            )?;
        }
        {
            let br = Arc::clone(bridge);
            wall.func(
                "resolution",
                ComponentFuncType::new(vec![], Some(datetime_type())),
                move |_ctx, _args| {
                    let ns = lock_bridge(&br)?.clock_res(ClockId::Realtime)?;
                    Ok(Some(ns_to_datetime_val(ns)))
                },
            )?;
        }
    }

    // wasi:clocks/monotonic-clock@0.2.0
    {
        let mono = linker.instance(WASI_CLOCKS_MONOTONIC);
        mono.resource("pollable", types.pollable, ResourceDestructor::None)?;
        mono.ty("instant", ComponentType::Val(ValType::U64));
        mono.ty("duration", ComponentType::Val(ValType::U64));
        let poll_ty = types.pollable;

        {
            let br = Arc::clone(bridge);
            mono.func(
                "now",
                ComponentFuncType::new(vec![], Some(ValType::U64)),
                move |_ctx, _args| {
                    let ns = lock_bridge(&br)?.clock_time(ClockId::Monotonic)?;
                    Ok(Some(ComponentVal::U64(ns)))
                },
            )?;
        }
        {
            let br = Arc::clone(bridge);
            mono.func(
                "resolution",
                ComponentFuncType::new(vec![], Some(ValType::U64)),
                move |_ctx, _args| {
                    let ns = lock_bridge(&br)?.clock_res(ClockId::Monotonic)?;
                    Ok(Some(ComponentVal::U64(ns)))
                },
            )?;
        }
        {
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
        }
        {
            let br = Arc::clone(bridge);
            mono.func(
                "subscribe-duration",
                ComponentFuncType::new(
                    vec![("when".into(), ValType::U64)],
                    Some(ValType::Own(poll_ty)),
                ),
                move |ctx, args| {
                    let dur = expect_u64(args.first())?;
                    let now = lock_bridge(&br)?.clock_time(ClockId::Monotonic)?;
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

fn register_random(
    linker: &mut ComponentLinker,
    bridge: &Arc<Mutex<WasiP1Bridge>>,
) -> ComponentResult<()> {
    let rand = linker.instance(WASI_RANDOM);
    {
        let br = Arc::clone(bridge);
        rand.func(
            "get-random-bytes",
            ComponentFuncType::new(
                vec![("len".into(), ValType::U64)],
                Some(ValType::list(ValType::U8)),
            ),
            move |_ctx, args| {
                let len = usize::try_from(expect_u64(args.first())?)
                    .map_err(|_| ComponentError::limit("random byte length overflow"))?;
                let bytes = lock_bridge(&br)?.random_bytes(len)?;
                Ok(Some(ComponentVal::bytes(&bytes)))
            },
        )?;
    }
    {
        let br = Arc::clone(bridge);
        rand.func(
            "get-random-u64",
            ComponentFuncType::new(vec![], Some(ValType::U64)),
            move |_ctx, _args| {
                let bytes = lock_bridge(&br)?.random_bytes(8)?;
                let v = u64::from_le_bytes(bytes.try_into().unwrap());
                Ok(Some(ComponentVal::U64(v)))
            },
        )?;
    }
    Ok(())
}

fn register_cli(
    linker: &mut ComponentLinker,
    bridge: &Arc<Mutex<WasiP1Bridge>>,
    types: WasiP2Types,
) -> ComponentResult<()> {
    // wasi:cli/environment@0.2.0
    {
        let env = linker.instance(WASI_CLI_ENVIRONMENT);
        {
            let br = Arc::clone(bridge);
            env.func(
                "get-environment",
                ComponentFuncType::new(
                    vec![],
                    Some(ValType::list(ValType::Tuple(vec![
                        ValType::String,
                        ValType::String,
                    ]))),
                ),
                move |_ctx, _args| {
                    let pairs = lock_bridge(&br)?.get_environment()?;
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
            let br = Arc::clone(bridge);
            env.func(
                "get-arguments",
                ComponentFuncType::new(vec![], Some(ValType::list(ValType::String))),
                move |_ctx, _args| {
                    let items = lock_bridge(&br)?.get_arguments()?;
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
        let br = Arc::clone(bridge);
        exit.func(
            "exit",
            ComponentFuncType::new(vec![("status".into(), ValType::result(None, None))], None),
            move |_ctx, args| {
                let code = match args.first() {
                    Some(ComponentVal::Result(Ok(_))) => 0,
                    Some(ComponentVal::Result(Err(_))) => 1,
                    _ => return Err(ComponentError::canon("exit expected result<_, _>")),
                };
                Err(lock_bridge(&br)?.proc_exit(code))
            },
        )?;
    }

    // wasi:cli/stdin@0.2.0
    {
        let stdin = linker.instance(WASI_CLI_STDIN);
        stdin.resource("input-stream", types.input_stream, ResourceDestructor::None)?;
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
            ResourceDestructor::None,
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
            ResourceDestructor::None,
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

fn register_filesystem(
    linker: &mut ComponentLinker,
    bridge: &Arc<Mutex<WasiP1Bridge>>,
    types: WasiP2Types,
) -> ComponentResult<()> {
    let desc_ty = types.descriptor;
    let dir_stream_ty = types.directory_entry_stream;
    let in_ty = types.input_stream;
    let out_ty = types.output_stream;
    let err_ty = types.error;
    let err_code_ty = error_code_enum();

    let desc_dtor = {
        let br = Arc::clone(bridge);
        ResourceDestructor::Host(Arc::new(move |_rep, payload| {
            if let Some(p) = payload
                && let Ok(desc) = p.downcast::<WasiDescriptor>()
                && !desc.is_preopen
                && let Ok(mut guard) = br.lock()
            {
                let _ = guard.fd_close(desc.fd);
            }
        }))
    };

    // wasi:filesystem/types@0.2.0
    {
        let fs_types = linker.instance(WASI_FILESYSTEM_TYPES);
        fs_types.resource("descriptor", desc_ty, desc_dtor.clone())?;
        fs_types.resource(
            "directory-entry-stream",
            dir_stream_ty,
            ResourceDestructor::None,
        )?;
        fs_types.resource("input-stream", in_ty, ResourceDestructor::None)?;
        fs_types.resource("output-stream", out_ty, ResourceDestructor::None)?;
        fs_types.resource("error", err_ty, ResourceDestructor::None)?;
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
            let br = Arc::clone(bridge);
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
                    match lock_bridge(&br)?.fd_fdstat_get(fd) {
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
            let br = Arc::clone(bridge);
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
                    match lock_bridge(&br)?.fd_fdstat_get(fd) {
                        Ok(st) => Ok(Some(ComponentVal::ok(Some(p1_filetype_to_p2(st.filetype))))),
                        Err(e) => Ok(Some(ComponentVal::err(Some(errno_to_error_code(e))))),
                    }
                },
            )?;
        }

        // set-size
        {
            let br = Arc::clone(bridge);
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
                    match lock_bridge(&br)?.fd_filestat_set_size(fd, size) {
                        Ok(()) => Ok(Some(ComponentVal::ok(None))),
                        Err(e) => Ok(Some(ComponentVal::err(Some(errno_to_error_code(e))))),
                    }
                },
            )?;
        }

        // set-times
        {
            let br = Arc::clone(bridge);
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
                    match lock_bridge(&br)?.fd_filestat_set_times(fd, atim, mtim, aflag | mflag) {
                        Ok(()) => Ok(Some(ComponentVal::ok(None))),
                        Err(e) => Ok(Some(ComponentVal::err(Some(errno_to_error_code(e))))),
                    }
                },
            )?;
        }

        // read
        {
            let br = Arc::clone(bridge);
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
                    match lock_bridge(&br)?.fd_pread(fd, length, offset) {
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
            let br = Arc::clone(bridge);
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
                        .ok_or_else(|| ComponentError::canon("missing buffer"))?
                        .as_bytes()?;
                    let offset = expect_u64(args.get(2))?;
                    let fd = get_descriptor_fd(ctx, desc_ty, h)?;
                    match lock_bridge(&br)?.fd_pwrite_all(fd, &buf, offset) {
                        Ok(n) => Ok(Some(ComponentVal::ok(Some(ComponentVal::U64(n as u64))))),
                        Err(e) => Ok(Some(ComponentVal::err(Some(errno_to_error_code(e))))),
                    }
                },
            )?;
        }

        // read-directory (streams entries incrementally in bounded cookie-paginated chunks)
        {
            let br = Arc::clone(bridge);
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
                    let first_chunk = lock_bridge(&br)?.fd_readdir_chunk(fd, 0);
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
            let br = Arc::clone(bridge);
            fs_types.func(
                "[method]descriptor.sync",
                ComponentFuncType::new(
                    vec![("self".into(), ValType::Borrow(desc_ty))],
                    Some(ValType::result(None, Some(err_code_ty.clone()))),
                ),
                move |ctx, args| {
                    let h = expect_handle(args.first())?;
                    let fd = get_descriptor_fd(ctx, desc_ty, h)?;
                    match lock_bridge(&br)?.fd_sync(fd) {
                        Ok(()) => Ok(Some(ComponentVal::ok(None))),
                        Err(e) => Ok(Some(ComponentVal::err(Some(errno_to_error_code(e))))),
                    }
                },
            )?;
        }
        {
            let br = Arc::clone(bridge);
            fs_types.func(
                "[method]descriptor.sync-data",
                ComponentFuncType::new(
                    vec![("self".into(), ValType::Borrow(desc_ty))],
                    Some(ValType::result(None, Some(err_code_ty.clone()))),
                ),
                move |ctx, args| {
                    let h = expect_handle(args.first())?;
                    let fd = get_descriptor_fd(ctx, desc_ty, h)?;
                    match lock_bridge(&br)?.fd_datasync(fd) {
                        Ok(()) => Ok(Some(ComponentVal::ok(None))),
                        Err(e) => Ok(Some(ComponentVal::err(Some(errno_to_error_code(e))))),
                    }
                },
            )?;
        }

        // create-directory-at
        {
            let br = Arc::clone(bridge);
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
                    match lock_bridge(&br)?.path_create_directory(fd, path) {
                        Ok(()) => Ok(Some(ComponentVal::ok(None))),
                        Err(e) => Ok(Some(ComponentVal::err(Some(errno_to_error_code(e))))),
                    }
                },
            )?;
        }

        // stat
        {
            let br = Arc::clone(bridge);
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
                    match lock_bridge(&br)?.fd_filestat_get(fd) {
                        Ok(st) => Ok(Some(ComponentVal::ok(Some(filestat_to_p2(st))))),
                        Err(e) => Ok(Some(ComponentVal::err(Some(errno_to_error_code(e))))),
                    }
                },
            )?;
        }

        // stat-at
        {
            let br = Arc::clone(bridge);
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
                    match lock_bridge(&br)?.path_filestat_get(fd, dirflags, path) {
                        Ok(st) => Ok(Some(ComponentVal::ok(Some(filestat_to_p2(st))))),
                        Err(e) => Ok(Some(ComponentVal::err(Some(errno_to_error_code(e))))),
                    }
                },
            )?;
        }

        // open-at (capability-confined via wtime-wasi's sandbox!)
        {
            let br = Arc::clone(bridge);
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

                    let open_res = lock_bridge(&br)?.path_open(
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
                            let mut fd_guard = OwnedFdGuard::new(&br, new_fd);
                            let new_h = ctx.with_resources(|res| {
                                res.new_host_own(
                                    desc_ty,
                                    WasiDescriptor {
                                        fd: new_fd,
                                        is_preopen: false,
                                    },
                                )
                            })?;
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
            let br = Arc::clone(bridge);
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
                    match lock_bridge(&br)?.path_unlink_file(fd, path) {
                        Ok(()) => Ok(Some(ComponentVal::ok(None))),
                        Err(e) => Ok(Some(ComponentVal::err(Some(errno_to_error_code(e))))),
                    }
                },
            )?;
        }

        // remove-directory-at
        {
            let br = Arc::clone(bridge);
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
                    match lock_bridge(&br)?.path_remove_directory(fd, path) {
                        Ok(()) => Ok(Some(ComponentVal::ok(None))),
                        Err(e) => Ok(Some(ComponentVal::err(Some(errno_to_error_code(e))))),
                    }
                },
            )?;
        }

        // rename-at
        {
            let br = Arc::clone(bridge);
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
                    match lock_bridge(&br)?.path_rename(old_fd, old_path, new_fd, new_path) {
                        Ok(()) => Ok(Some(ComponentVal::ok(None))),
                        Err(e) => Ok(Some(ComponentVal::err(Some(errno_to_error_code(e))))),
                    }
                },
            )?;
        }

        // readlink-at
        {
            let br = Arc::clone(bridge);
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
                    match lock_bridge(&br)?.path_readlink(fd, path) {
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
            let br = Arc::clone(bridge);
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
                    match lock_bridge(&br)?.path_symlink(old_path, fd, new_path) {
                        Ok(()) => Ok(Some(ComponentVal::ok(None))),
                        Err(e) => Ok(Some(ComponentVal::err(Some(errno_to_error_code(e))))),
                    }
                },
            )?;
        }

        // is-same-object
        {
            let br = Arc::clone(bridge);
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
                    let mut guard = lock_bridge(&br)?;
                    let same = match (guard.fd_filestat_get(fd1), guard.fd_filestat_get(fd2)) {
                        (Ok(s1), Ok(s2)) => s1.dev == s2.dev && s1.ino == s2.ino,
                        _ => false,
                    };
                    Ok(Some(ComponentVal::Bool(same)))
                },
            )?;
        }

        // metadata-hash
        {
            let br = Arc::clone(bridge);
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
                    match lock_bridge(&br)?.fd_filestat_get(fd) {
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
            let br = Arc::clone(bridge);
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
                    match lock_bridge(&br)?.path_filestat_get(fd, dirflags, path) {
                        Ok(st) => Ok(Some(ComponentVal::ok(Some(ComponentVal::Record(vec![
                            ("lower".into(), ComponentVal::U64(st.ino)),
                            ("upper".into(), ComponentVal::U64(st.dev)),
                        ]))))),
                        Err(e) => Ok(Some(ComponentVal::err(Some(errno_to_error_code(e))))),
                    }
                },
            )?;
        }

        // directory-entry-stream.read-directory-entry (paginates incrementally via WASI cookie)
        {
            let br = Arc::clone(bridge);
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
                                let chunk = lock_bridge(&br)?.fd_readdir_chunk(dir_fd, cookie);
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
        let br = Arc::clone(bridge);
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
                let dirs = lock_bridge(&br)?.preopens();
                let mut created: Vec<(ResourceHandle, String)> = Vec::with_capacity(dirs.len());
                let mut rollback_dtors = Vec::new();
                let alloc_res = ctx.with_resources(|res| {
                    for (fd, guest_path) in dirs {
                        match res.new_host_own(
                            desc_ty,
                            WasiDescriptor {
                                fd,
                                is_preopen: true,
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

fn lock_bridge(
    bridge: &Mutex<WasiP1Bridge>,
) -> ComponentResult<std::sync::MutexGuard<'_, WasiP1Bridge>> {
    bridge
        .lock()
        .map_err(|_| ComponentError::canon("WASI Preview 2 bridge lock poisoned"))
}

fn get_descriptor_fd(
    ctx: &HostCallContext<'_>,
    desc_ty: ResourceTypeId,
    handle: ResourceHandle,
) -> ComponentResult<u32> {
    ctx.with_resources(|res| {
        let d = res.get_payload::<WasiDescriptor>(desc_ty, handle.table_id)?;
        Ok(d.fd)
    })
}

fn expect_handle(val: Option<&ComponentVal>) -> ComponentResult<ResourceHandle> {
    match val {
        Some(ComponentVal::Own(h) | ComponentVal::Borrow(h)) => Ok(*h),
        _ => Err(ComponentError::resource(
            "expected resource handle argument",
        )),
    }
}

fn expect_u64(val: Option<&ComponentVal>) -> ComponentResult<u64> {
    match val {
        Some(ComponentVal::U64(n)) => Ok(*n),
        _ => Err(ComponentError::canon("expected u64 argument")),
    }
}

fn expect_flags(val: Option<&ComponentVal>) -> ComponentResult<u32> {
    match val {
        Some(ComponentVal::Flags(words)) => Ok(words.first().copied().unwrap_or(0)),
        _ => Err(ComponentError::canon("expected flags argument")),
    }
}

fn expect_string(val: Option<&ComponentVal>) -> ComponentResult<&str> {
    match val {
        Some(ComponentVal::String(s)) => Ok(s.as_str()),
        _ => Err(ComponentError::canon("expected string argument")),
    }
}

fn decode_new_timestamp(
    val: Option<&ComponentVal>,
    explicit_flag: u16,
    now_flag: u16,
) -> ComponentResult<(u64, u16)> {
    let Some(ComponentVal::Variant {
        discriminant,
        payload,
        ..
    }) = val
    else {
        return Err(ComponentError::canon("expected new-timestamp variant"));
    };
    match discriminant {
        0 => Ok((0, 0)),
        1 => Ok((0, now_flag)),
        2 => {
            let Some(ComponentVal::Record(fields)) = payload.as_deref() else {
                return Err(ComponentError::canon(
                    "expected datetime record in timestamp",
                ));
            };
            let secs = match fields.first() {
                Some((_, ComponentVal::U64(s))) => *s,
                _ => return Err(ComponentError::canon("expected seconds: u64")),
            };
            let nanos = match fields.get(1) {
                Some((_, ComponentVal::U32(n))) => *n,
                _ => return Err(ComponentError::canon("expected nanoseconds: u32")),
            };
            let total = secs
                .saturating_mul(1_000_000_000)
                .saturating_add(u64::from(nanos));
            Ok((total, explicit_flag))
        }
        _ => Err(ComponentError::canon("invalid new-timestamp discriminant")),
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
    use super::{DIR_READDIR_CHUNK_BYTES, WasiP1Bridge};
    use std::fs;
    use wtime_wasi::{DirPerms, FilePerms, FileType, WasiCtxBuilder};

    #[test]
    fn readdir_streams_in_bounded_chunks_without_full_materialization() {
        let base = std::env::temp_dir().join(format!(
            "wtime_comp_p2_readdir_chunk_unit_{}",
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

        let mut builder = WasiCtxBuilder::new();
        builder
            .preopened_dir(&base, "/dir", DirPerms::READ, FilePerms::READ)
            .unwrap();
        let ctx = builder.build();
        let mut bridge = WasiP1Bridge::new(&ctx).unwrap();

        let preopens = bridge.preopens();
        assert_eq!(preopens.len(), 1);
        let dir_fd = preopens[0].0;

        let mut cookie = 0u64;
        let mut collected = Vec::new();
        let mut chunks = 0usize;
        let max_expected_per_chunk = DIR_READDIR_CHUNK_BYTES / (24 + 40);
        loop {
            let chunk = bridge.fd_readdir_chunk(dir_fd, cookie).unwrap();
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
        assert_eq!(collected, expected);

        let _ = fs::remove_dir_all(&base);
    }
}
