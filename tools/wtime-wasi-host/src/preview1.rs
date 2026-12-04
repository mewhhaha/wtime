//! Full WASI Preview 1 (`wasi_snapshot_preview1`, 46 imports) linker registration for
//! [`wtime_aot_host::Linker`].

use std::io::SeekFrom;
use std::sync::Arc;
use std::sync::atomic::{AtomicU8, Ordering};
use std::thread;
#[cfg(not(windows))]
use std::time::Duration;
#[cfg(unix)]
use std::time::Instant;

use wtime_aot_host::{
    Caller, Error, Extern, Linker, Memory, Result as HostResult, SharedMemory, Trap,
};

use crate::clock::WasiClock;
use crate::os_fs::{FileStat, OpenPathOptions, OpenedPath};
use crate::state::{DirEntry, FdEntry, FileEntry, ReaddirStreamCache, WasiState};
use crate::stdio::{StdinStream, StdoutStream};
use crate::types::{
    ClockId, DirPerms, Errno, FilePerms, FileType, WASI_SNAPSHOT_PREVIEW1, fdflags, lookupflags,
    oflags, poll, rights, whence,
};
use crate::{WasiExit, WasiHostCtx};

/// Bounded per-chunk host buffer size to prevent DoS from oversized guest I/O lengths.
const IO_CHUNK_BYTES: usize = 64 * 1024;

/// Maximum guest path byte length accepted by `path_*` calls.
const MAX_GUEST_PATH_BYTES: usize = 64 * 1024;

enum WasiError {
    Errno(Errno),
    Host(Error),
}

impl From<Errno> for WasiError {
    fn from(value: Errno) -> Self {
        Self::Errno(value)
    }
}

type WasiResult<T> = Result<T, WasiError>;

#[inline]
fn finish_errno(result: WasiResult<()>) -> HostResult<i32> {
    match result {
        Ok(()) => Ok(Errno::Success.as_i32()),
        Err(WasiError::Errno(e)) => Ok(e.as_i32()),
        Err(WasiError::Host(err)) => Err(err),
    }
}

fn map_mem_err(err: Error) -> WasiError {
    if err.downcast_ref::<Trap>() == Some(&Trap::MemoryOutOfBounds) {
        WasiError::Errno(Errno::Fault)
    } else {
        WasiError::Host(err)
    }
}

enum GuestMemory {
    Private(Memory),
    Shared(SharedMemory),
}

impl GuestMemory {
    fn data_size<T>(&self, caller: &Caller<'_, T>) -> usize {
        match self {
            Self::Private(mem) => mem.data_size(caller),
            Self::Shared(sm) => sm.data_size(),
        }
    }

    fn read<T>(&self, caller: &Caller<'_, T>, offset: usize, dst: &mut [u8]) -> WasiResult<()> {
        match self {
            Self::Private(mem) => mem.read(caller, offset, dst).map_err(map_mem_err),
            Self::Shared(sm) => {
                let data = sm.data();
                let end = offset
                    .checked_add(dst.len())
                    .filter(|&e| e <= data.len())
                    .ok_or(Errno::Fault)?;
                for (out, cell) in dst.iter_mut().zip(&data[offset..end]) {
                    // SAFETY: `cell.get()` points to an aligned committed shared-memory byte;
                    // atomic relaxed byte loads avoid Rust data races with concurrent guest threads.
                    *out = unsafe { AtomicU8::from_ptr(cell.get()) }.load(Ordering::Relaxed);
                }
                Ok(())
            }
        }
    }

    fn write<T>(&self, caller: &mut Caller<'_, T>, offset: usize, src: &[u8]) -> WasiResult<()> {
        match self {
            Self::Private(mem) => mem.write(caller, offset, src).map_err(map_mem_err),
            Self::Shared(sm) => {
                let data = sm.data();
                let end = offset
                    .checked_add(src.len())
                    .filter(|&e| e <= data.len())
                    .ok_or(Errno::Fault)?;
                for (&b, cell) in src.iter().zip(&data[offset..end]) {
                    // SAFETY: `cell.get()` points to an aligned committed shared-memory byte;
                    // atomic relaxed byte stores avoid Rust data races with concurrent guest threads.
                    unsafe { AtomicU8::from_ptr(cell.get()) }.store(b, Ordering::Relaxed);
                }
                Ok(())
            }
        }
    }
}

fn resolve_memory<T>(
    caller: &mut Caller<'_, T>,
    get_ctx: &dyn Fn(&mut T) -> &mut WasiHostCtx,
) -> WasiResult<GuestMemory> {
    match caller.get_export("memory") {
        Some(Extern::Memory(mem)) => return Ok(GuestMemory::Private(mem)),
        Some(Extern::SharedMemory(sm)) => return Ok(GuestMemory::Shared(sm)),
        _ => {}
    }
    if let Some(mem) = get_ctx(caller.data_mut()).state.memory {
        return Ok(GuestMemory::Private(mem));
    }
    Err(WasiError::Host(Error::msg(
        "WASI guest module does not export linear memory 'memory'",
    )))
}

fn check_mem_range<T>(
    caller: &Caller<'_, T>,
    mem: &GuestMemory,
    ptr: u32,
    len: u32,
) -> WasiResult<()> {
    let size = mem.data_size(caller);
    let start = ptr as usize;
    let end = start.checked_add(len as usize).ok_or(Errno::Fault)?;
    if end > size {
        return Err(Errno::Fault.into());
    }
    Ok(())
}

fn read_mem<T>(
    caller: &Caller<'_, T>,
    mem: &GuestMemory,
    ptr: u32,
    len: usize,
) -> WasiResult<Vec<u8>> {
    let mut buf = vec![0u8; len];
    mem.read(caller, ptr as usize, &mut buf)?;
    Ok(buf)
}

fn read_mem_into<T>(
    caller: &Caller<'_, T>,
    mem: &GuestMemory,
    ptr: u32,
    dst: &mut [u8],
) -> WasiResult<()> {
    mem.read(caller, ptr as usize, dst)
}

fn write_mem<T>(
    caller: &mut Caller<'_, T>,
    mem: &GuestMemory,
    ptr: u32,
    bytes: &[u8],
) -> WasiResult<()> {
    mem.write(caller, ptr as usize, bytes)
}

fn write_u32<T>(
    caller: &mut Caller<'_, T>,
    mem: &GuestMemory,
    ptr: u32,
    value: u32,
) -> WasiResult<()> {
    write_mem(caller, mem, ptr, &value.to_le_bytes())
}

fn write_u64<T>(
    caller: &mut Caller<'_, T>,
    mem: &GuestMemory,
    ptr: u32,
    value: u64,
) -> WasiResult<()> {
    write_mem(caller, mem, ptr, &value.to_le_bytes())
}

fn read_iovecs<T>(
    caller: &Caller<'_, T>,
    mem: &GuestMemory,
    iovs_ptr: u32,
    iovs_len: u32,
) -> WasiResult<Vec<(u32, u32)>> {
    let byte_len = iovs_len.checked_mul(8).ok_or(Errno::Fault)?;
    check_mem_range(caller, mem, iovs_ptr, byte_len)?;
    let raw = read_mem(caller, mem, iovs_ptr, byte_len as usize)?;
    let mut out = Vec::with_capacity(iovs_len as usize);
    let (chunks, _) = raw.as_chunks::<8>();
    for chunk in chunks {
        let ptr = u32::from_le_bytes([chunk[0], chunk[1], chunk[2], chunk[3]]);
        let len = u32::from_le_bytes([chunk[4], chunk[5], chunk[6], chunk[7]]);
        out.push((ptr, len));
    }
    Ok(out)
}

fn read_guest_path<T>(
    caller: &Caller<'_, T>,
    mem: &GuestMemory,
    ptr: u32,
    len: u32,
) -> WasiResult<String> {
    if (len as usize) > MAX_GUEST_PATH_BYTES {
        return Err(Errno::NameTooLong.into());
    }
    let raw = read_mem(caller, mem, ptr, len as usize)?;
    String::from_utf8(raw).map_err(|_| Errno::Ilseq.into())
}

/// Registers all 46 `wasi_snapshot_preview1` imports onto `linker`.
pub fn register_all<T: 'static>(
    linker: &mut Linker<T>,
    get_ctx: impl Fn(&mut T) -> &mut WasiHostCtx + Send + Sync + 'static,
) -> HostResult<()> {
    let get_ctx: Arc<dyn Fn(&mut T) -> &mut WasiHostCtx + Send + Sync> = Arc::new(get_ctx);

    // 1. args_get
    {
        let get_ctx = Arc::clone(&get_ctx);
        linker.func_wrap(
            WASI_SNAPSHOT_PREVIEW1,
            "args_get",
            move |mut caller: Caller<'_, T>, argv: u32, argv_buf: u32| -> HostResult<i32> {
                finish_errno(args_get(&mut caller, &*get_ctx, argv, argv_buf))
            },
        )?;
    }

    // 2. args_sizes_get
    {
        let get_ctx = Arc::clone(&get_ctx);
        linker.func_wrap(
            WASI_SNAPSHOT_PREVIEW1,
            "args_sizes_get",
            move |mut caller: Caller<'_, T>, argc_ptr: u32, buf_size_ptr: u32| -> HostResult<i32> {
                finish_errno(args_sizes_get(
                    &mut caller,
                    &*get_ctx,
                    argc_ptr,
                    buf_size_ptr,
                ))
            },
        )?;
    }

    // 3. environ_get
    {
        let get_ctx = Arc::clone(&get_ctx);
        linker.func_wrap(
            WASI_SNAPSHOT_PREVIEW1,
            "environ_get",
            move |mut caller: Caller<'_, T>, env: u32, env_buf: u32| -> HostResult<i32> {
                finish_errno(environ_get(&mut caller, &*get_ctx, env, env_buf))
            },
        )?;
    }

    // 4. environ_sizes_get
    {
        let get_ctx = Arc::clone(&get_ctx);
        linker.func_wrap(
            WASI_SNAPSHOT_PREVIEW1,
            "environ_sizes_get",
            move |mut caller: Caller<'_, T>,
                  count_ptr: u32,
                  buf_size_ptr: u32|
                  -> HostResult<i32> {
                finish_errno(environ_sizes_get(
                    &mut caller,
                    &*get_ctx,
                    count_ptr,
                    buf_size_ptr,
                ))
            },
        )?;
    }

    // 5. clock_res_get
    {
        let get_ctx = Arc::clone(&get_ctx);
        linker.func_wrap(
            WASI_SNAPSHOT_PREVIEW1,
            "clock_res_get",
            move |mut caller: Caller<'_, T>, clock_id: u32, out_ptr: u32| -> HostResult<i32> {
                finish_errno(clock_res_get(&mut caller, &*get_ctx, clock_id, out_ptr))
            },
        )?;
    }

    // 6. clock_time_get
    {
        let get_ctx = Arc::clone(&get_ctx);
        linker.func_wrap(
            WASI_SNAPSHOT_PREVIEW1,
            "clock_time_get",
            move |mut caller: Caller<'_, T>,
                  clock_id: u32,
                  precision: u64,
                  out_ptr: u32|
                  -> HostResult<i32> {
                finish_errno(clock_time_get(
                    &mut caller,
                    &*get_ctx,
                    clock_id,
                    precision,
                    out_ptr,
                ))
            },
        )?;
    }

    // 7. random_get
    {
        let get_ctx = Arc::clone(&get_ctx);
        linker.func_wrap(
            WASI_SNAPSHOT_PREVIEW1,
            "random_get",
            move |mut caller: Caller<'_, T>, buf_ptr: u32, buf_len: u32| -> HostResult<i32> {
                finish_errno(random_get(&mut caller, &*get_ctx, buf_ptr, buf_len))
            },
        )?;
    }

    // 8. proc_exit
    {
        let get_ctx = Arc::clone(&get_ctx);
        linker.func_wrap(
            WASI_SNAPSHOT_PREVIEW1,
            "proc_exit",
            move |mut caller: Caller<'_, T>, code: i32| -> HostResult<()> {
                get_ctx(caller.data_mut()).state.exit_code = Some(code);
                Err(Error::new(WasiExit { code }))
            },
        )?;
    }

    // 9. proc_raise
    linker.func_wrap(
        WASI_SNAPSHOT_PREVIEW1,
        "proc_raise",
        move |_caller: Caller<'_, T>, _sig: u32| -> i32 { Errno::NoSys.as_i32() },
    )?;

    // 10. sched_yield
    linker.func_wrap(
        WASI_SNAPSHOT_PREVIEW1,
        "sched_yield",
        move |_caller: Caller<'_, T>| -> i32 {
            thread::yield_now();
            Errno::Success.as_i32()
        },
    )?;

    // 11. fd_advise
    {
        let get_ctx = Arc::clone(&get_ctx);
        linker.func_wrap(
            WASI_SNAPSHOT_PREVIEW1,
            "fd_advise",
            move |mut caller: Caller<'_, T>,
                  fd: u32,
                  offset: u64,
                  len: u64,
                  advice: u32|
                  -> HostResult<i32> {
                finish_errno(fd_advise(&mut caller, &*get_ctx, fd, offset, len, advice))
            },
        )?;
    }

    // 12. fd_allocate
    {
        let get_ctx = Arc::clone(&get_ctx);
        linker.func_wrap(
            WASI_SNAPSHOT_PREVIEW1,
            "fd_allocate",
            move |mut caller: Caller<'_, T>, fd: u32, offset: u64, len: u64| -> HostResult<i32> {
                finish_errno(fd_allocate(&mut caller, &*get_ctx, fd, offset, len))
            },
        )?;
    }

    // 13. fd_close
    {
        let get_ctx = Arc::clone(&get_ctx);
        linker.func_wrap(
            WASI_SNAPSHOT_PREVIEW1,
            "fd_close",
            move |mut caller: Caller<'_, T>, fd: u32| -> HostResult<i32> {
                finish_errno(fd_close(&mut caller, &*get_ctx, fd))
            },
        )?;
    }

    // 14. fd_datasync
    {
        let get_ctx = Arc::clone(&get_ctx);
        linker.func_wrap(
            WASI_SNAPSHOT_PREVIEW1,
            "fd_datasync",
            move |mut caller: Caller<'_, T>, fd: u32| -> HostResult<i32> {
                finish_errno(fd_datasync(&mut caller, &*get_ctx, fd))
            },
        )?;
    }

    // 15. fd_fdstat_get
    {
        let get_ctx = Arc::clone(&get_ctx);
        linker.func_wrap(
            WASI_SNAPSHOT_PREVIEW1,
            "fd_fdstat_get",
            move |mut caller: Caller<'_, T>, fd: u32, stat_ptr: u32| -> HostResult<i32> {
                finish_errno(fd_fdstat_get(&mut caller, &*get_ctx, fd, stat_ptr))
            },
        )?;
    }

    // 16. fd_fdstat_set_flags
    {
        let get_ctx = Arc::clone(&get_ctx);
        linker.func_wrap(
            WASI_SNAPSHOT_PREVIEW1,
            "fd_fdstat_set_flags",
            move |mut caller: Caller<'_, T>, fd: u32, flags: u32| -> HostResult<i32> {
                finish_errno(fd_fdstat_set_flags(&mut caller, &*get_ctx, fd, flags))
            },
        )?;
    }

    // 17. fd_fdstat_set_rights
    {
        let get_ctx = Arc::clone(&get_ctx);
        linker.func_wrap(
            WASI_SNAPSHOT_PREVIEW1,
            "fd_fdstat_set_rights",
            move |mut caller: Caller<'_, T>,
                  fd: u32,
                  rights_base: u64,
                  rights_inheriting: u64|
                  -> HostResult<i32> {
                finish_errno(fd_fdstat_set_rights(
                    &mut caller,
                    &*get_ctx,
                    fd,
                    rights_base,
                    rights_inheriting,
                ))
            },
        )?;
    }

    // 18. fd_filestat_get
    {
        let get_ctx = Arc::clone(&get_ctx);
        linker.func_wrap(
            WASI_SNAPSHOT_PREVIEW1,
            "fd_filestat_get",
            move |mut caller: Caller<'_, T>, fd: u32, buf_ptr: u32| -> HostResult<i32> {
                finish_errno(fd_filestat_get(&mut caller, &*get_ctx, fd, buf_ptr))
            },
        )?;
    }

    // 19. fd_filestat_set_size
    {
        let get_ctx = Arc::clone(&get_ctx);
        linker.func_wrap(
            WASI_SNAPSHOT_PREVIEW1,
            "fd_filestat_set_size",
            move |mut caller: Caller<'_, T>, fd: u32, size: u64| -> HostResult<i32> {
                finish_errno(fd_filestat_set_size(&mut caller, &*get_ctx, fd, size))
            },
        )?;
    }

    // 20. fd_filestat_set_times
    {
        let get_ctx = Arc::clone(&get_ctx);
        linker.func_wrap(
            WASI_SNAPSHOT_PREVIEW1,
            "fd_filestat_set_times",
            move |mut caller: Caller<'_, T>,
                  fd: u32,
                  atim: u64,
                  mtim: u64,
                  fst_flags: u32|
                  -> HostResult<i32> {
                finish_errno(fd_filestat_set_times(
                    &mut caller,
                    &*get_ctx,
                    fd,
                    atim,
                    mtim,
                    fst_flags,
                ))
            },
        )?;
    }

    // 21. fd_pread
    {
        let get_ctx = Arc::clone(&get_ctx);
        linker.func_wrap(
            WASI_SNAPSHOT_PREVIEW1,
            "fd_pread",
            move |mut caller: Caller<'_, T>,
                  fd: u32,
                  iovs_ptr: u32,
                  iovs_len: u32,
                  offset: u64,
                  nread_ptr: u32|
                  -> HostResult<i32> {
                finish_errno(fd_pread(
                    &mut caller,
                    &*get_ctx,
                    fd,
                    iovs_ptr,
                    iovs_len,
                    offset,
                    nread_ptr,
                ))
            },
        )?;
    }

    // 22. fd_prestat_get
    {
        let get_ctx = Arc::clone(&get_ctx);
        linker.func_wrap(
            WASI_SNAPSHOT_PREVIEW1,
            "fd_prestat_get",
            move |mut caller: Caller<'_, T>, fd: u32, buf_ptr: u32| -> HostResult<i32> {
                finish_errno(fd_prestat_get(&mut caller, &*get_ctx, fd, buf_ptr))
            },
        )?;
    }

    // 23. fd_prestat_dir_name
    {
        let get_ctx = Arc::clone(&get_ctx);
        linker.func_wrap(
            WASI_SNAPSHOT_PREVIEW1,
            "fd_prestat_dir_name",
            move |mut caller: Caller<'_, T>,
                  fd: u32,
                  path_ptr: u32,
                  path_len: u32|
                  -> HostResult<i32> {
                finish_errno(fd_prestat_dir_name(
                    &mut caller,
                    &*get_ctx,
                    fd,
                    path_ptr,
                    path_len,
                ))
            },
        )?;
    }

    // 24. fd_pwrite
    {
        let get_ctx = Arc::clone(&get_ctx);
        linker.func_wrap(
            WASI_SNAPSHOT_PREVIEW1,
            "fd_pwrite",
            move |mut caller: Caller<'_, T>,
                  fd: u32,
                  iovs_ptr: u32,
                  iovs_len: u32,
                  offset: u64,
                  nwritten_ptr: u32|
                  -> HostResult<i32> {
                finish_errno(fd_pwrite(
                    &mut caller,
                    &*get_ctx,
                    fd,
                    iovs_ptr,
                    iovs_len,
                    offset,
                    nwritten_ptr,
                ))
            },
        )?;
    }

    // 25. fd_read
    {
        let get_ctx = Arc::clone(&get_ctx);
        linker.func_wrap(
            WASI_SNAPSHOT_PREVIEW1,
            "fd_read",
            move |mut caller: Caller<'_, T>,
                  fd: u32,
                  iovs_ptr: u32,
                  iovs_len: u32,
                  nread_ptr: u32|
                  -> HostResult<i32> {
                finish_errno(fd_read(
                    &mut caller,
                    &*get_ctx,
                    fd,
                    iovs_ptr,
                    iovs_len,
                    nread_ptr,
                ))
            },
        )?;
    }

    // 26. fd_readdir
    {
        let get_ctx = Arc::clone(&get_ctx);
        linker.func_wrap(
            WASI_SNAPSHOT_PREVIEW1,
            "fd_readdir",
            move |mut caller: Caller<'_, T>,
                  fd: u32,
                  buf_ptr: u32,
                  buf_len: u32,
                  cookie: u64,
                  bufused_ptr: u32|
                  -> HostResult<i32> {
                finish_errno(fd_readdir(
                    &mut caller,
                    &*get_ctx,
                    fd,
                    buf_ptr,
                    buf_len,
                    cookie,
                    bufused_ptr,
                ))
            },
        )?;
    }

    // 27. fd_renumber
    {
        let get_ctx = Arc::clone(&get_ctx);
        linker.func_wrap(
            WASI_SNAPSHOT_PREVIEW1,
            "fd_renumber",
            move |mut caller: Caller<'_, T>, from: u32, to: u32| -> HostResult<i32> {
                finish_errno(fd_renumber(&mut caller, &*get_ctx, from, to))
            },
        )?;
    }

    // 28. fd_seek
    {
        let get_ctx = Arc::clone(&get_ctx);
        linker.func_wrap(
            WASI_SNAPSHOT_PREVIEW1,
            "fd_seek",
            move |mut caller: Caller<'_, T>,
                  fd: u32,
                  offset: i64,
                  whence_raw: u32,
                  newoffset_ptr: u32|
                  -> HostResult<i32> {
                finish_errno(fd_seek(
                    &mut caller,
                    &*get_ctx,
                    fd,
                    offset,
                    whence_raw,
                    newoffset_ptr,
                ))
            },
        )?;
    }

    // 29. fd_sync
    {
        let get_ctx = Arc::clone(&get_ctx);
        linker.func_wrap(
            WASI_SNAPSHOT_PREVIEW1,
            "fd_sync",
            move |mut caller: Caller<'_, T>, fd: u32| -> HostResult<i32> {
                finish_errno(fd_sync(&mut caller, &*get_ctx, fd))
            },
        )?;
    }

    // 30. fd_tell
    {
        let get_ctx = Arc::clone(&get_ctx);
        linker.func_wrap(
            WASI_SNAPSHOT_PREVIEW1,
            "fd_tell",
            move |mut caller: Caller<'_, T>, fd: u32, offset_ptr: u32| -> HostResult<i32> {
                finish_errno(fd_tell(&mut caller, &*get_ctx, fd, offset_ptr))
            },
        )?;
    }

    // 31. fd_write
    {
        let get_ctx = Arc::clone(&get_ctx);
        linker.func_wrap(
            WASI_SNAPSHOT_PREVIEW1,
            "fd_write",
            move |mut caller: Caller<'_, T>,
                  fd: u32,
                  iovs_ptr: u32,
                  iovs_len: u32,
                  nwritten_ptr: u32|
                  -> HostResult<i32> {
                finish_errno(fd_write(
                    &mut caller,
                    &*get_ctx,
                    fd,
                    iovs_ptr,
                    iovs_len,
                    nwritten_ptr,
                ))
            },
        )?;
    }

    // 32. path_create_directory
    {
        let get_ctx = Arc::clone(&get_ctx);
        linker.func_wrap(
            WASI_SNAPSHOT_PREVIEW1,
            "path_create_directory",
            move |mut caller: Caller<'_, T>,
                  fd: u32,
                  path_ptr: u32,
                  path_len: u32|
                  -> HostResult<i32> {
                finish_errno(path_create_directory(
                    &mut caller,
                    &*get_ctx,
                    fd,
                    path_ptr,
                    path_len,
                ))
            },
        )?;
    }

    // 33. path_filestat_get
    {
        let get_ctx = Arc::clone(&get_ctx);
        linker.func_wrap(
            WASI_SNAPSHOT_PREVIEW1,
            "path_filestat_get",
            move |mut caller: Caller<'_, T>,
                  fd: u32,
                  flags: u32,
                  path_ptr: u32,
                  path_len: u32,
                  buf_ptr: u32|
                  -> HostResult<i32> {
                finish_errno(path_filestat_get(
                    &mut caller,
                    &*get_ctx,
                    fd,
                    flags,
                    path_ptr,
                    path_len,
                    buf_ptr,
                ))
            },
        )?;
    }

    // 34. path_filestat_set_times
    {
        let get_ctx = Arc::clone(&get_ctx);
        linker.func_wrap(
            WASI_SNAPSHOT_PREVIEW1,
            "path_filestat_set_times",
            move |mut caller: Caller<'_, T>,
                  fd: u32,
                  lookup_flags: u32,
                  path_ptr: u32,
                  path_len: u32,
                  atim: u64,
                  mtim: u64,
                  fst_flags: u32|
                  -> HostResult<i32> {
                finish_errno(path_filestat_set_times(
                    &mut caller,
                    &*get_ctx,
                    fd,
                    lookup_flags,
                    path_ptr,
                    path_len,
                    atim,
                    mtim,
                    fst_flags,
                ))
            },
        )?;
    }

    // 35. path_link
    {
        let get_ctx = Arc::clone(&get_ctx);
        linker.func_wrap(
            WASI_SNAPSHOT_PREVIEW1,
            "path_link",
            move |mut caller: Caller<'_, T>,
                  old_fd: u32,
                  old_flags: u32,
                  old_ptr: u32,
                  old_len: u32,
                  new_fd: u32,
                  new_ptr: u32,
                  new_len: u32|
                  -> HostResult<i32> {
                finish_errno(path_link(
                    &mut caller,
                    &*get_ctx,
                    old_fd,
                    old_flags,
                    old_ptr,
                    old_len,
                    new_fd,
                    new_ptr,
                    new_len,
                ))
            },
        )?;
    }

    // 36. path_open
    {
        let get_ctx = Arc::clone(&get_ctx);
        linker.func_wrap(
            WASI_SNAPSHOT_PREVIEW1,
            "path_open",
            move |mut caller: Caller<'_, T>,
                  dir_fd: u32,
                  dirflags: u32,
                  path_ptr: u32,
                  path_len: u32,
                  raw_oflags: u32,
                  fs_rights_base: u64,
                  fs_rights_inheriting: u64,
                  raw_fdflags: u32,
                  opened_fd_ptr: u32|
                  -> HostResult<i32> {
                finish_errno(path_open(
                    &mut caller,
                    &*get_ctx,
                    dir_fd,
                    dirflags,
                    path_ptr,
                    path_len,
                    raw_oflags,
                    fs_rights_base,
                    fs_rights_inheriting,
                    raw_fdflags,
                    opened_fd_ptr,
                ))
            },
        )?;
    }

    // 37. path_readlink
    {
        let get_ctx = Arc::clone(&get_ctx);
        linker.func_wrap(
            WASI_SNAPSHOT_PREVIEW1,
            "path_readlink",
            move |mut caller: Caller<'_, T>,
                  fd: u32,
                  path_ptr: u32,
                  path_len: u32,
                  buf_ptr: u32,
                  buf_len: u32,
                  bufused_ptr: u32|
                  -> HostResult<i32> {
                finish_errno(path_readlink(
                    &mut caller,
                    &*get_ctx,
                    fd,
                    path_ptr,
                    path_len,
                    buf_ptr,
                    buf_len,
                    bufused_ptr,
                ))
            },
        )?;
    }

    // 38. path_remove_directory
    {
        let get_ctx = Arc::clone(&get_ctx);
        linker.func_wrap(
            WASI_SNAPSHOT_PREVIEW1,
            "path_remove_directory",
            move |mut caller: Caller<'_, T>,
                  fd: u32,
                  path_ptr: u32,
                  path_len: u32|
                  -> HostResult<i32> {
                finish_errno(path_remove_directory(
                    &mut caller,
                    &*get_ctx,
                    fd,
                    path_ptr,
                    path_len,
                ))
            },
        )?;
    }

    // 39. path_rename
    {
        let get_ctx = Arc::clone(&get_ctx);
        linker.func_wrap(
            WASI_SNAPSHOT_PREVIEW1,
            "path_rename",
            move |mut caller: Caller<'_, T>,
                  old_fd: u32,
                  old_ptr: u32,
                  old_len: u32,
                  new_fd: u32,
                  new_ptr: u32,
                  new_len: u32|
                  -> HostResult<i32> {
                finish_errno(path_rename(
                    &mut caller,
                    &*get_ctx,
                    old_fd,
                    old_ptr,
                    old_len,
                    new_fd,
                    new_ptr,
                    new_len,
                ))
            },
        )?;
    }

    // 40. path_symlink
    {
        let get_ctx = Arc::clone(&get_ctx);
        linker.func_wrap(
            WASI_SNAPSHOT_PREVIEW1,
            "path_symlink",
            move |mut caller: Caller<'_, T>,
                  old_ptr: u32,
                  old_len: u32,
                  fd: u32,
                  new_ptr: u32,
                  new_len: u32|
                  -> HostResult<i32> {
                finish_errno(path_symlink(
                    &mut caller,
                    &*get_ctx,
                    old_ptr,
                    old_len,
                    fd,
                    new_ptr,
                    new_len,
                ))
            },
        )?;
    }

    // 41. path_unlink_file
    {
        let get_ctx = Arc::clone(&get_ctx);
        linker.func_wrap(
            WASI_SNAPSHOT_PREVIEW1,
            "path_unlink_file",
            move |mut caller: Caller<'_, T>,
                  fd: u32,
                  path_ptr: u32,
                  path_len: u32|
                  -> HostResult<i32> {
                finish_errno(path_unlink_file(
                    &mut caller,
                    &*get_ctx,
                    fd,
                    path_ptr,
                    path_len,
                ))
            },
        )?;
    }

    // 42. poll_oneoff
    {
        let get_ctx = Arc::clone(&get_ctx);
        linker.func_wrap(
            WASI_SNAPSHOT_PREVIEW1,
            "poll_oneoff",
            move |mut caller: Caller<'_, T>,
                  in_ptr: u32,
                  out_ptr: u32,
                  nsubscriptions: u32,
                  nevents_ptr: u32|
                  -> HostResult<i32> {
                finish_errno(poll_oneoff(
                    &mut caller,
                    &*get_ctx,
                    in_ptr,
                    out_ptr,
                    nsubscriptions,
                    nevents_ptr,
                ))
            },
        )?;
    }

    // 43. sock_accept
    linker.func_wrap(
        WASI_SNAPSHOT_PREVIEW1,
        "sock_accept",
        move |_caller: Caller<'_, T>, _fd: u32, _flags: u32, _out_fd: u32| -> i32 {
            Errno::NoSys.as_i32()
        },
    )?;

    // 44. sock_recv
    linker.func_wrap(
        WASI_SNAPSHOT_PREVIEW1,
        "sock_recv",
        move |_caller: Caller<'_, T>,
              _fd: u32,
              _ri_data: u32,
              _ri_data_len: u32,
              _ri_flags: u32,
              _ro_datalen: u32,
              _ro_flags: u32|
              -> i32 { Errno::NoSys.as_i32() },
    )?;

    // 45. sock_send
    linker.func_wrap(
        WASI_SNAPSHOT_PREVIEW1,
        "sock_send",
        move |_caller: Caller<'_, T>,
              _fd: u32,
              _si_data: u32,
              _si_data_len: u32,
              _si_flags: u32,
              _so_datalen: u32|
              -> i32 { Errno::NoSys.as_i32() },
    )?;

    // 46. sock_shutdown
    linker.func_wrap(
        WASI_SNAPSHOT_PREVIEW1,
        "sock_shutdown",
        move |_caller: Caller<'_, T>, _fd: u32, _how: u32| -> i32 { Errno::NoSys.as_i32() },
    )?;

    Ok(())
}

// =========================================================================
// Arguments & environment
// =========================================================================

fn write_string_table_sizes<T>(
    caller: &mut Caller<'_, T>,
    mem: &GuestMemory,
    items: &[Vec<u8>],
    count_ptr: u32,
    buf_size_ptr: u32,
) -> WasiResult<()> {
    let count = u32::try_from(items.len()).map_err(|_| Errno::Overflow)?;
    let mut total = 0u32;
    for item in items {
        let len_with_nul = u32::try_from(item.len())
            .ok()
            .and_then(|n| n.checked_add(1))
            .ok_or(Errno::Overflow)?;
        total = total.checked_add(len_with_nul).ok_or(Errno::Overflow)?;
    }
    write_u32(caller, mem, count_ptr, count)?;
    write_u32(caller, mem, buf_size_ptr, total)
}

fn write_string_table<T>(
    caller: &mut Caller<'_, T>,
    mem: &GuestMemory,
    items: &[Vec<u8>],
    ptrs_base: u32,
    buf_base: u32,
) -> WasiResult<()> {
    let mut ptr_cursor = ptrs_base;
    let mut buf_cursor = buf_base;
    for item in items {
        write_u32(caller, mem, ptr_cursor, buf_cursor)?;
        write_mem(caller, mem, buf_cursor, item)?;
        let nul_pos = u32::try_from(item.len())
            .ok()
            .and_then(|n| buf_cursor.checked_add(n))
            .ok_or(Errno::Fault)?;
        write_mem(caller, mem, nul_pos, &[0u8])?;
        ptr_cursor = ptr_cursor.checked_add(4).ok_or(Errno::Fault)?;
        buf_cursor = nul_pos.checked_add(1).ok_or(Errno::Fault)?;
    }
    Ok(())
}

fn args_sizes_get<T>(
    caller: &mut Caller<'_, T>,
    get_ctx: &dyn Fn(&mut T) -> &mut WasiHostCtx,
    argc_ptr: u32,
    buf_size_ptr: u32,
) -> WasiResult<()> {
    let mem = &resolve_memory(caller, get_ctx)?;
    let items = get_ctx(caller.data_mut()).state.args.clone();
    write_string_table_sizes(caller, mem, &items, argc_ptr, buf_size_ptr)
}

fn args_get<T>(
    caller: &mut Caller<'_, T>,
    get_ctx: &dyn Fn(&mut T) -> &mut WasiHostCtx,
    argv_ptr: u32,
    argv_buf_ptr: u32,
) -> WasiResult<()> {
    let mem = &resolve_memory(caller, get_ctx)?;
    let items = get_ctx(caller.data_mut()).state.args.clone();
    write_string_table(caller, mem, &items, argv_ptr, argv_buf_ptr)
}

fn environ_sizes_get<T>(
    caller: &mut Caller<'_, T>,
    get_ctx: &dyn Fn(&mut T) -> &mut WasiHostCtx,
    count_ptr: u32,
    buf_size_ptr: u32,
) -> WasiResult<()> {
    let mem = &resolve_memory(caller, get_ctx)?;
    let items = get_ctx(caller.data_mut()).state.envs.clone();
    write_string_table_sizes(caller, mem, &items, count_ptr, buf_size_ptr)
}

fn environ_get<T>(
    caller: &mut Caller<'_, T>,
    get_ctx: &dyn Fn(&mut T) -> &mut WasiHostCtx,
    env_ptr: u32,
    env_buf_ptr: u32,
) -> WasiResult<()> {
    let mem = &resolve_memory(caller, get_ctx)?;
    let items = get_ctx(caller.data_mut()).state.envs.clone();
    write_string_table(caller, mem, &items, env_ptr, env_buf_ptr)
}

// =========================================================================
// Clocks & randomness
// =========================================================================

fn clock_res_get<T>(
    caller: &mut Caller<'_, T>,
    get_ctx: &dyn Fn(&mut T) -> &mut WasiHostCtx,
    clock_id_raw: u32,
    out_ptr: u32,
) -> WasiResult<()> {
    let clock_id = ClockId::from_raw(clock_id_raw).ok_or(Errno::Inval)?;
    let mem = &resolve_memory(caller, get_ctx)?;
    let res = get_ctx(caller.data_mut())
        .state
        .clock
        .resolution_ns(clock_id);
    write_u64(caller, mem, out_ptr, res)
}

fn clock_time_get<T>(
    caller: &mut Caller<'_, T>,
    get_ctx: &dyn Fn(&mut T) -> &mut WasiHostCtx,
    clock_id_raw: u32,
    _precision: u64,
    out_ptr: u32,
) -> WasiResult<()> {
    let clock_id = ClockId::from_raw(clock_id_raw).ok_or(Errno::Inval)?;
    let mem = &resolve_memory(caller, get_ctx)?;
    let now = get_ctx(caller.data_mut()).state.clock.now_ns(clock_id);
    write_u64(caller, mem, out_ptr, now)
}

fn random_get<T>(
    caller: &mut Caller<'_, T>,
    get_ctx: &dyn Fn(&mut T) -> &mut WasiHostCtx,
    buf_ptr: u32,
    buf_len: u32,
) -> WasiResult<()> {
    let mem = &resolve_memory(caller, get_ctx)?;
    check_mem_range(caller, mem, buf_ptr, buf_len)?;
    if buf_len == 0 {
        return Ok(());
    }
    let mut remaining = buf_len as usize;
    let mut offset = buf_ptr;
    let mut chunk = vec![0u8; remaining.min(IO_CHUNK_BYTES)];
    while remaining > 0 {
        let step = remaining.min(chunk.len());
        get_ctx(caller.data_mut())
            .state
            .random
            .fill_bytes(&mut chunk[..step])?;
        write_mem(caller, mem, offset, &chunk[..step])?;
        offset = offset.wrapping_add(step as u32);
        remaining -= step;
    }
    Ok(())
}

// =========================================================================
// File descriptor I/O & metadata
// =========================================================================

fn fd_read<T>(
    caller: &mut Caller<'_, T>,
    get_ctx: &dyn Fn(&mut T) -> &mut WasiHostCtx,
    fd: u32,
    iovs_ptr: u32,
    iovs_len: u32,
    nread_ptr: u32,
) -> WasiResult<()> {
    let mem = &resolve_memory(caller, get_ctx)?;
    let iovs = read_iovecs(caller, mem, iovs_ptr, iovs_len)?;
    for &(ptr, len) in &iovs {
        check_mem_range(caller, mem, ptr, len)?;
    }

    // Validate fd & rights before looping.
    {
        let state = &get_ctx(caller.data_mut()).state;
        let entry = state.fds.get(&fd).ok_or(Errno::Badf)?;
        entry.require_right(rights::FD_READ)?;
        match entry {
            FdEntry::Dir(_) => return Err(Errno::IsDir.into()),
            FdEntry::Stdout { .. } => return Err(Errno::NotCapable.into()),
            FdEntry::Stdin { .. } | FdEntry::File(_) => {}
        }
    }

    let mut total_read = 0u32;
    let mut buf = Vec::new();
    'iov: for (ptr, len) in iovs {
        let mut remaining = len as usize;
        let mut cursor = ptr;
        while remaining > 0 {
            let step = remaining.min(IO_CHUNK_BYTES);
            buf.resize(step, 0);
            let n = {
                let state = &mut get_ctx(caller.data_mut()).state;
                let entry = state.fds.get_mut(&fd).ok_or(Errno::Badf)?;
                match entry {
                    FdEntry::Stdin { stream, .. } => stream.read_bytes(&mut buf[..step])?,
                    FdEntry::File(f) => f.os_file.read(&mut buf[..step])?,
                    FdEntry::Dir(_) => return Err(Errno::IsDir.into()),
                    FdEntry::Stdout { .. } => return Err(Errno::NotCapable.into()),
                }
            };
            if n > 0 {
                write_mem(caller, mem, cursor, &buf[..n])?;
                total_read = total_read.saturating_add(n as u32);
                cursor = cursor.wrapping_add(n as u32);
                remaining -= n;
            }
            if n < step {
                break 'iov;
            }
        }
    }

    write_u32(caller, mem, nread_ptr, total_read)
}

fn fd_write<T>(
    caller: &mut Caller<'_, T>,
    get_ctx: &dyn Fn(&mut T) -> &mut WasiHostCtx,
    fd: u32,
    iovs_ptr: u32,
    iovs_len: u32,
    nwritten_ptr: u32,
) -> WasiResult<()> {
    let mem = &resolve_memory(caller, get_ctx)?;
    let iovs = read_iovecs(caller, mem, iovs_ptr, iovs_len)?;
    for &(ptr, len) in &iovs {
        check_mem_range(caller, mem, ptr, len)?;
    }

    let (is_append_file, sync_flags) = {
        let state = &get_ctx(caller.data_mut()).state;
        let entry = state.fds.get(&fd).ok_or(Errno::Badf)?;
        entry.require_right(rights::FD_WRITE)?;
        match entry {
            FdEntry::Dir(_) => return Err(Errno::IsDir.into()),
            FdEntry::Stdin { .. } => return Err(Errno::NotCapable.into()),
            FdEntry::Stdout { .. } => (false, 0u16),
            FdEntry::File(f) => ((f.flags & fdflags::APPEND) != 0, f.flags),
        }
    };

    let mut total_written = 0u32;
    if is_append_file {
        // Coalesce multi-iovec writes up to `IO_CHUNK_BYTES` into single atomic `O_APPEND` writes.
        let mut pending = Vec::new();
        'iov: for (ptr, len) in iovs {
            let mut remaining = len as usize;
            let mut cursor = ptr;
            while remaining > 0 {
                if pending.len() >= IO_CHUNK_BYTES {
                    let n = {
                        let state = &mut get_ctx(caller.data_mut()).state;
                        let Some(FdEntry::File(f)) = state.fds.get_mut(&fd) else {
                            return Err(Errno::Badf.into());
                        };
                        f.os_file.write(&pending)?
                    };
                    total_written = total_written.saturating_add(n as u32);
                    let short = n < pending.len();
                    pending.clear();
                    if short {
                        break 'iov;
                    }
                }
                let step = remaining.min(IO_CHUNK_BYTES - pending.len());
                let old_len = pending.len();
                pending.resize(old_len + step, 0);
                read_mem_into(caller, mem, cursor, &mut pending[old_len..])?;
                cursor = cursor.wrapping_add(step as u32);
                remaining -= step;
            }
        }
        if !pending.is_empty() {
            let n = {
                let state = &mut get_ctx(caller.data_mut()).state;
                let Some(FdEntry::File(f)) = state.fds.get_mut(&fd) else {
                    return Err(Errno::Badf.into());
                };
                f.os_file.write(&pending)?
            };
            total_written = total_written.saturating_add(n as u32);
        }
    } else {
        let mut buf = Vec::new();
        'iov: for (ptr, len) in iovs {
            let mut remaining = len as usize;
            let mut cursor = ptr;
            while remaining > 0 {
                let step = remaining.min(IO_CHUNK_BYTES);
                buf.resize(step, 0);
                read_mem_into(caller, mem, cursor, &mut buf[..step])?;
                let n = {
                    let state = &mut get_ctx(caller.data_mut()).state;
                    let entry = state.fds.get_mut(&fd).ok_or(Errno::Badf)?;
                    match entry {
                        FdEntry::Stdout { stream, .. } => stream.write_bytes(&buf[..step])?,
                        FdEntry::File(f) => f.os_file.write(&buf[..step])?,
                        FdEntry::Dir(_) => return Err(Errno::IsDir.into()),
                        FdEntry::Stdin { .. } => return Err(Errno::NotCapable.into()),
                    }
                };
                total_written = total_written.saturating_add(n as u32);
                cursor = cursor.wrapping_add(n as u32);
                remaining -= n;
                if n < step {
                    break 'iov;
                }
            }
        }
    }

    if (sync_flags & (fdflags::SYNC | fdflags::DSYNC)) != 0 {
        let state = &get_ctx(caller.data_mut()).state;
        if let Some(FdEntry::File(f)) = state.fds.get(&fd) {
            if (sync_flags & fdflags::SYNC) != 0 {
                f.os_file.sync_all()?;
            } else {
                f.os_file.sync_data()?;
            }
        }
    }

    write_u32(caller, mem, nwritten_ptr, total_written)
}

fn fd_pread<T>(
    caller: &mut Caller<'_, T>,
    get_ctx: &dyn Fn(&mut T) -> &mut WasiHostCtx,
    fd: u32,
    iovs_ptr: u32,
    iovs_len: u32,
    mut file_offset: u64,
    nread_ptr: u32,
) -> WasiResult<()> {
    let mem = &resolve_memory(caller, get_ctx)?;
    let iovs = read_iovecs(caller, mem, iovs_ptr, iovs_len)?;
    for &(ptr, len) in &iovs {
        check_mem_range(caller, mem, ptr, len)?;
    }

    {
        let state = &get_ctx(caller.data_mut()).state;
        let entry = state.fds.get(&fd).ok_or(Errno::Badf)?;
        match entry {
            FdEntry::File(f) => {
                if (f.rights_base & (rights::FD_READ | rights::FD_SEEK))
                    != (rights::FD_READ | rights::FD_SEEK)
                {
                    return Err(Errno::NotCapable.into());
                }
            }
            FdEntry::Stdin { .. } | FdEntry::Stdout { .. } => return Err(Errno::SPipe.into()),
            FdEntry::Dir(_) => return Err(Errno::IsDir.into()),
        }
    }

    let mut total_read = 0u32;
    let mut buf = Vec::new();
    'iov: for (ptr, len) in iovs {
        let mut remaining = len as usize;
        let mut cursor = ptr;
        while remaining > 0 {
            let step = remaining.min(IO_CHUNK_BYTES);
            buf.resize(step, 0);
            let n = {
                let state = &mut get_ctx(caller.data_mut()).state;
                let Some(FdEntry::File(f)) = state.fds.get_mut(&fd) else {
                    return Err(Errno::Badf.into());
                };
                f.os_file.pread(&mut buf[..step], file_offset)?
            };
            if n > 0 {
                write_mem(caller, mem, cursor, &buf[..n])?;
                total_read = total_read.saturating_add(n as u32);
                cursor = cursor.wrapping_add(n as u32);
                file_offset = file_offset.checked_add(n as u64).ok_or(Errno::Overflow)?;
                remaining -= n;
            }
            if n < step {
                break 'iov;
            }
        }
    }

    write_u32(caller, mem, nread_ptr, total_read)
}

fn fd_pwrite<T>(
    caller: &mut Caller<'_, T>,
    get_ctx: &dyn Fn(&mut T) -> &mut WasiHostCtx,
    fd: u32,
    iovs_ptr: u32,
    iovs_len: u32,
    mut file_offset: u64,
    nwritten_ptr: u32,
) -> WasiResult<()> {
    let mem = &resolve_memory(caller, get_ctx)?;
    let iovs = read_iovecs(caller, mem, iovs_ptr, iovs_len)?;
    for &(ptr, len) in &iovs {
        check_mem_range(caller, mem, ptr, len)?;
    }

    let append_active = {
        let state = &get_ctx(caller.data_mut()).state;
        let entry = state.fds.get(&fd).ok_or(Errno::Badf)?;
        match entry {
            FdEntry::File(f) => {
                if (f.rights_base & (rights::FD_WRITE | rights::FD_SEEK))
                    != (rights::FD_WRITE | rights::FD_SEEK)
                {
                    return Err(Errno::NotCapable.into());
                }
                (f.flags & fdflags::APPEND) != 0
            }
            FdEntry::Stdin { .. } | FdEntry::Stdout { .. } => return Err(Errno::SPipe.into()),
            FdEntry::Dir(_) => return Err(Errno::IsDir.into()),
        }
    };

    let mut total_written = 0u32;
    let mut buf = Vec::new();
    'iov: for (ptr, len) in iovs {
        let mut remaining = len as usize;
        let mut cursor = ptr;
        while remaining > 0 {
            let step = remaining.min(IO_CHUNK_BYTES);
            buf.resize(step, 0);
            read_mem_into(caller, mem, cursor, &mut buf[..step])?;
            let n = {
                let state = &mut get_ctx(caller.data_mut()).state;
                let Some(FdEntry::File(f)) = state.fds.get_mut(&fd) else {
                    return Err(Errno::Badf.into());
                };
                f.os_file.pwrite(&buf[..step], file_offset, append_active)?
            };
            total_written = total_written.saturating_add(n as u32);
            cursor = cursor.wrapping_add(n as u32);
            file_offset = file_offset.checked_add(n as u64).ok_or(Errno::Overflow)?;
            remaining -= n;
            if n < step {
                break 'iov;
            }
        }
    }

    write_u32(caller, mem, nwritten_ptr, total_written)
}

fn fd_seek<T>(
    caller: &mut Caller<'_, T>,
    get_ctx: &dyn Fn(&mut T) -> &mut WasiHostCtx,
    fd: u32,
    offset: i64,
    whence_raw: u32,
    newoffset_ptr: u32,
) -> WasiResult<()> {
    let seek_from = match u8::try_from(whence_raw) {
        Ok(whence::SET) => {
            if offset < 0 {
                return Err(Errno::Inval.into());
            }
            SeekFrom::Start(offset as u64)
        }
        Ok(whence::CUR) => SeekFrom::Current(offset),
        Ok(whence::END) => SeekFrom::End(offset),
        _ => return Err(Errno::Inval.into()),
    };

    let mem = &resolve_memory(caller, get_ctx)?;
    let new_pos = {
        let state = &mut get_ctx(caller.data_mut()).state;
        let entry = state.fds.get_mut(&fd).ok_or(Errno::Badf)?;
        match entry {
            FdEntry::File(f) => {
                if (f.rights_base & rights::FD_SEEK) == 0 {
                    return Err(Errno::NotCapable.into());
                }
                f.os_file.seek(seek_from)?
            }
            FdEntry::Stdin { .. } | FdEntry::Stdout { .. } => return Err(Errno::SPipe.into()),
            FdEntry::Dir(_) => return Err(Errno::NotCapable.into()),
        }
    };
    write_u64(caller, mem, newoffset_ptr, new_pos)
}

fn fd_tell<T>(
    caller: &mut Caller<'_, T>,
    get_ctx: &dyn Fn(&mut T) -> &mut WasiHostCtx,
    fd: u32,
    offset_ptr: u32,
) -> WasiResult<()> {
    let mem = &resolve_memory(caller, get_ctx)?;
    let pos = {
        let state = &mut get_ctx(caller.data_mut()).state;
        let entry = state.fds.get_mut(&fd).ok_or(Errno::Badf)?;
        match entry {
            FdEntry::File(f) => {
                if (f.rights_base & rights::FD_TELL) == 0 {
                    return Err(Errno::NotCapable.into());
                }
                f.os_file.stream_position()?
            }
            FdEntry::Stdin { .. } | FdEntry::Stdout { .. } => return Err(Errno::SPipe.into()),
            FdEntry::Dir(_) => return Err(Errno::NotCapable.into()),
        }
    };
    write_u64(caller, mem, offset_ptr, pos)
}

fn fd_close<T>(
    caller: &mut Caller<'_, T>,
    get_ctx: &dyn Fn(&mut T) -> &mut WasiHostCtx,
    fd: u32,
) -> WasiResult<()> {
    get_ctx(caller.data_mut())
        .state
        .fds
        .remove(&fd)
        .ok_or(Errno::Badf)?;
    Ok(())
}

fn fd_fdstat_get<T>(
    caller: &mut Caller<'_, T>,
    get_ctx: &dyn Fn(&mut T) -> &mut WasiHostCtx,
    fd: u32,
    stat_ptr: u32,
) -> WasiResult<()> {
    let mem = &resolve_memory(caller, get_ctx)?;
    let buf = {
        let state = &get_ctx(caller.data_mut()).state;
        let entry = state.fds.get(&fd).ok_or(Errno::Badf)?;
        let mut b = [0u8; 24];
        b[0] = entry.filetype() as u8;
        b[2..4].copy_from_slice(&entry.flags().to_le_bytes());
        b[8..16].copy_from_slice(&entry.rights_base().to_le_bytes());
        b[16..24].copy_from_slice(&entry.rights_inheriting().to_le_bytes());
        b
    };
    write_mem(caller, mem, stat_ptr, &buf)
}

fn fd_fdstat_set_flags<T>(
    caller: &mut Caller<'_, T>,
    get_ctx: &dyn Fn(&mut T) -> &mut WasiHostCtx,
    fd: u32,
    raw_flags: u32,
) -> WasiResult<()> {
    let flags = u16::try_from(raw_flags).map_err(|_| Errno::Inval)?;
    if (flags & !fdflags::ALL) != 0 {
        return Err(Errno::Inval.into());
    }
    let state = &mut get_ctx(caller.data_mut()).state;
    let entry = state.fds.get_mut(&fd).ok_or(Errno::Badf)?;
    if matches!(entry, FdEntry::Dir(_)) {
        return Err(Errno::IsDir.into());
    }
    entry.require_right(rights::FD_FDSTAT_SET_FLAGS)?;
    if let FdEntry::File(f) = entry {
        f.os_file.set_fdflags(flags)?;
    }
    entry.set_flags(flags);
    Ok(())
}

fn fd_fdstat_set_rights<T>(
    caller: &mut Caller<'_, T>,
    get_ctx: &dyn Fn(&mut T) -> &mut WasiHostCtx,
    fd: u32,
    new_base: u64,
    new_inh: u64,
) -> WasiResult<()> {
    let state = &mut get_ctx(caller.data_mut()).state;
    let entry = state.fds.get_mut(&fd).ok_or(Errno::Badf)?;
    entry.narrow_rights(new_base, new_inh)?;
    Ok(())
}

fn fd_filestat_get<T>(
    caller: &mut Caller<'_, T>,
    get_ctx: &dyn Fn(&mut T) -> &mut WasiHostCtx,
    fd: u32,
    buf_ptr: u32,
) -> WasiResult<()> {
    let mem = &resolve_memory(caller, get_ctx)?;
    let stat = {
        let state = &get_ctx(caller.data_mut()).state;
        let entry = state.fds.get(&fd).ok_or(Errno::Badf)?;
        entry.require_right(rights::FD_FILESTAT_GET)?;
        match entry {
            FdEntry::Stdin { .. } | FdEntry::Stdout { .. } => FileStat {
                filetype: FileType::CharacterDevice as u8,
                nlink: 1,
                ..FileStat::default()
            },
            FdEntry::Dir(d) => d.os_dir.stat_self()?,
            FdEntry::File(f) => f.os_file.stat()?,
        }
    };
    write_mem(caller, mem, buf_ptr, &stat.to_le_bytes())
}

fn fd_filestat_set_size<T>(
    caller: &mut Caller<'_, T>,
    get_ctx: &dyn Fn(&mut T) -> &mut WasiHostCtx,
    fd: u32,
    size: u64,
) -> WasiResult<()> {
    let state = &get_ctx(caller.data_mut()).state;
    let entry = state.fds.get(&fd).ok_or(Errno::Badf)?;
    entry.require_right(rights::FD_FILESTAT_SET_SIZE)?;
    match entry {
        FdEntry::File(f) => {
            f.os_file.set_len(size)?;
            Ok(())
        }
        FdEntry::Dir(_) => Err(Errno::IsDir.into()),
        FdEntry::Stdin { .. } | FdEntry::Stdout { .. } => Err(Errno::Inval.into()),
    }
}

fn fd_filestat_set_times<T>(
    caller: &mut Caller<'_, T>,
    get_ctx: &dyn Fn(&mut T) -> &mut WasiHostCtx,
    fd: u32,
    atim: u64,
    mtim: u64,
    raw_flags: u32,
) -> WasiResult<()> {
    let flags = u16::try_from(raw_flags).map_err(|_| Errno::Inval)?;
    let state = &get_ctx(caller.data_mut()).state;
    let det_now = state.deterministic_now_ns();
    let entry = state.fds.get(&fd).ok_or(Errno::Badf)?;
    entry.require_right(rights::FD_FILESTAT_SET_TIMES)?;
    match entry {
        FdEntry::File(f) => {
            f.os_file.set_times(atim, mtim, flags, det_now)?;
            Ok(())
        }
        FdEntry::Dir(d) => {
            d.os_dir.set_times_self(atim, mtim, flags, det_now)?;
            Ok(())
        }
        FdEntry::Stdin { .. } | FdEntry::Stdout { .. } => Err(Errno::Inval.into()),
    }
}

fn fd_prestat_get<T>(
    caller: &mut Caller<'_, T>,
    get_ctx: &dyn Fn(&mut T) -> &mut WasiHostCtx,
    fd: u32,
    buf_ptr: u32,
) -> WasiResult<()> {
    let mem = &resolve_memory(caller, get_ctx)?;
    let name_len = {
        let state = &get_ctx(caller.data_mut()).state;
        match state.fds.get(&fd) {
            Some(FdEntry::Dir(DirEntry {
                preopen_name: Some(name),
                ..
            })) => u32::try_from(name.len()).map_err(|_| Errno::Overflow)?,
            _ => return Err(Errno::Badf.into()),
        }
    };
    let mut buf = [0u8; 8];
    buf[0] = 0; // PREOPENTYPE_DIR
    buf[4..8].copy_from_slice(&name_len.to_le_bytes());
    write_mem(caller, mem, buf_ptr, &buf)
}

fn fd_prestat_dir_name<T>(
    caller: &mut Caller<'_, T>,
    get_ctx: &dyn Fn(&mut T) -> &mut WasiHostCtx,
    fd: u32,
    path_ptr: u32,
    path_len: u32,
) -> WasiResult<()> {
    let mem = &resolve_memory(caller, get_ctx)?;
    let name = {
        let state = &get_ctx(caller.data_mut()).state;
        match state.fds.get(&fd) {
            Some(FdEntry::Dir(DirEntry {
                preopen_name: Some(name),
                ..
            })) => name.clone(),
            _ => return Err(Errno::Badf.into()),
        }
    };
    if (path_len as usize) < name.len() {
        return Err(Errno::NameTooLong.into());
    }
    write_mem(caller, mem, path_ptr, name.as_bytes())
}

fn fd_readdir<T>(
    caller: &mut Caller<'_, T>,
    get_ctx: &dyn Fn(&mut T) -> &mut WasiHostCtx,
    fd: u32,
    buf_ptr: u32,
    buf_len: u32,
    cookie: u64,
    bufused_ptr: u32,
) -> WasiResult<()> {
    let mem = &resolve_memory(caller, get_ctx)?;
    check_mem_range(caller, mem, buf_ptr, buf_len)?;

    let cap = buf_len as usize;
    let out = {
        let state = &mut get_ctx(caller.data_mut()).state;
        let entry = state.fds.get_mut(&fd).ok_or(Errno::Badf)?;
        let FdEntry::Dir(d) = entry else {
            return Err(Errno::NotDir.into());
        };
        if (d.rights_base & rights::FD_READDIR) == 0 {
            return Err(Errno::NotCapable.into());
        }
        if cap == 0 {
            // Fast path: empty output buffer requires no OS directory enumeration.
            Vec::new()
        } else {
            let mut out = Vec::with_capacity(cap.min(4096));
            let mut cur_cookie = cookie;

            if cur_cookie == 0 {
                // Cookie 0 restarts enumeration from the beginning of the directory.
                d.readdir_cache = None;
            }

            // Synthesize "." (cookie 0 -> d_next 1) and ".." (cookie 1 -> d_next 2) first.
            if cur_cookie < 2 {
                let dir_ino = d.os_dir.stat_self()?.ino;
                for (idx, name) in [(0u64, b"." as &[u8]), (1u64, b".." as &[u8])] {
                    if cur_cookie > idx {
                        continue;
                    }
                    if out.len() >= cap {
                        break;
                    }
                    let d_next = idx + 1;
                    let mut header = [0u8; 24];
                    header[0..8].copy_from_slice(&d_next.to_le_bytes());
                    header[8..16].copy_from_slice(&dir_ino.to_le_bytes());
                    header[16..20].copy_from_slice(&(name.len() as u32).to_le_bytes());
                    header[20] = FileType::Directory as u8;

                    let total = 24usize + name.len();
                    if out.len().saturating_add(total) <= cap {
                        out.extend_from_slice(&header);
                        out.extend_from_slice(name);
                        cur_cookie = d_next;
                    } else {
                        let take_hdr = (cap - out.len()).min(header.len());
                        out.extend_from_slice(&header[..take_hdr]);
                        if out.len() < cap {
                            let take_name = (cap - out.len()).min(name.len());
                            out.extend_from_slice(&name[..take_name]);
                        }
                        break;
                    }
                }
            }

            if out.len() < cap && cur_cookie >= 2 {
                let needs_reset = match d.readdir_cache.as_ref() {
                    None => true,
                    Some(cache) => cur_cookie < cache.next_cookie,
                };
                if needs_reset {
                    let cursor = d.os_dir.open_cursor()?;
                    d.readdir_cache = Some(ReaddirStreamCache {
                        cursor,
                        next_cookie: 2,
                        buffered: std::collections::VecDeque::new(),
                        eof: false,
                    });
                }
                let cache = d.readdir_cache.as_mut().unwrap();

                // Advance forward in bounded batches if caller jumped ahead of `cache.next_cookie`.
                while cache.next_cookie < cur_cookie {
                    if !cache.buffered.is_empty() {
                        let drop_n = (cur_cookie - cache.next_cookie)
                            .min(cache.buffered.len() as u64)
                            as usize;
                        for _ in 0..drop_n {
                            let _ = cache.buffered.pop_front();
                        }
                        cache.next_cookie = cache.next_cookie.saturating_add(drop_n as u64);
                        continue;
                    }
                    if cache.eof {
                        break;
                    }
                    let want_skip = (cur_cookie - cache.next_cookie).min(256) as usize;
                    let (batch, eof) = cache.cursor.read_dirent_batch(want_skip, 64 * 1024)?;
                    cache.eof = eof;
                    if batch.is_empty() && eof {
                        break;
                    }
                    let skip_now =
                        (cur_cookie - cache.next_cookie).min(batch.len() as u64) as usize;
                    cache.next_cookie = cache.next_cookie.saturating_add(skip_now as u64);
                    if skip_now < batch.len() {
                        cache.buffered.extend(batch.into_iter().skip(skip_now));
                    }
                }

                // Stream entries directly into `out` up to `cap`.
                while out.len() < cap && cache.next_cookie == cur_cookie {
                    if cache.buffered.is_empty() && !cache.eof {
                        let rem = cap - out.len();
                        let max_entries = (rem / 24).clamp(1, 256);
                        let max_bytes = rem.clamp(64, 64 * 1024);
                        let (batch, eof) =
                            cache.cursor.read_dirent_batch(max_entries, max_bytes)?;
                        cache.buffered.extend(batch);
                        cache.eof = eof;
                    }
                    let Some(item) = cache.buffered.front() else {
                        break;
                    };
                    let d_next = cur_cookie.saturating_add(1);
                    let namlen = u32::try_from(item.name.len()).map_err(|_| Errno::Overflow)?;
                    let mut header = [0u8; 24];
                    header[0..8].copy_from_slice(&d_next.to_le_bytes());
                    header[8..16].copy_from_slice(&item.ino.to_le_bytes());
                    header[16..20].copy_from_slice(&namlen.to_le_bytes());
                    header[20] = item.filetype as u8;

                    let entry_len = 24usize.saturating_add(item.name.len());
                    if out.len().saturating_add(entry_len) <= cap {
                        out.extend_from_slice(&header);
                        out.extend_from_slice(&item.name);
                        let _ = cache.buffered.pop_front();
                        cur_cookie = d_next;
                        cache.next_cookie = cur_cookie;
                    } else {
                        // Entry does not fit completely: emit partial bytes (`bufused == buf_len`)
                        // while retaining `item` at the front of `buffered` so the caller's next
                        // paginated call resumes from `cur_cookie` in O(1) without rewinding.
                        let take_hdr = (cap - out.len()).min(header.len());
                        out.extend_from_slice(&header[..take_hdr]);
                        if out.len() < cap {
                            let take_name = (cap - out.len()).min(item.name.len());
                            out.extend_from_slice(&item.name[..take_name]);
                        }
                        break;
                    }
                }
            }

            out
        }
    };

    let used = u32::try_from(out.len()).map_err(|_| Errno::Overflow)?;
    if !out.is_empty() {
        write_mem(caller, mem, buf_ptr, &out)?;
    }
    write_u32(caller, mem, bufused_ptr, used)
}

fn fd_renumber<T>(
    caller: &mut Caller<'_, T>,
    get_ctx: &dyn Fn(&mut T) -> &mut WasiHostCtx,
    from: u32,
    to: u32,
) -> WasiResult<()> {
    let state = &mut get_ctx(caller.data_mut()).state;
    if !state.fds.contains_key(&from) {
        return Err(Errno::Badf.into());
    }
    if from == to {
        return Ok(());
    }
    if let Some(entry) = state.fds.remove(&from) {
        state.fds.insert(to, entry);
    }
    Ok(())
}

fn fd_sync<T>(
    caller: &mut Caller<'_, T>,
    get_ctx: &dyn Fn(&mut T) -> &mut WasiHostCtx,
    fd: u32,
) -> WasiResult<()> {
    let state = &get_ctx(caller.data_mut()).state;
    let entry = state.fds.get(&fd).ok_or(Errno::Badf)?;
    entry.require_right(rights::FD_SYNC)?;
    match entry {
        FdEntry::File(f) => f.os_file.sync_all()?,
        FdEntry::Dir(d) => d.os_dir.sync_all()?,
        FdEntry::Stdin { .. } | FdEntry::Stdout { .. } => return Err(Errno::Inval.into()),
    }
    Ok(())
}

fn fd_datasync<T>(
    caller: &mut Caller<'_, T>,
    get_ctx: &dyn Fn(&mut T) -> &mut WasiHostCtx,
    fd: u32,
) -> WasiResult<()> {
    let state = &get_ctx(caller.data_mut()).state;
    let entry = state.fds.get(&fd).ok_or(Errno::Badf)?;
    entry.require_right(rights::FD_DATASYNC)?;
    match entry {
        FdEntry::File(f) => f.os_file.sync_data()?,
        FdEntry::Dir(d) => d.os_dir.sync_all()?,
        FdEntry::Stdin { .. } | FdEntry::Stdout { .. } => return Err(Errno::Inval.into()),
    }
    Ok(())
}

fn fd_advise<T>(
    caller: &mut Caller<'_, T>,
    get_ctx: &dyn Fn(&mut T) -> &mut WasiHostCtx,
    fd: u32,
    _offset: u64,
    _len: u64,
    advice: u32,
) -> WasiResult<()> {
    if advice > 5 {
        return Err(Errno::Inval.into());
    }
    let state = &get_ctx(caller.data_mut()).state;
    let entry = state.fds.get(&fd).ok_or(Errno::Badf)?;
    entry.require_right(rights::FD_ADVISE)?;
    match entry {
        FdEntry::File(_) => Ok(()),
        FdEntry::Dir(_) => Err(Errno::Badf.into()),
        FdEntry::Stdin { .. } | FdEntry::Stdout { .. } => Err(Errno::SPipe.into()),
    }
}

fn fd_allocate<T>(
    caller: &mut Caller<'_, T>,
    get_ctx: &dyn Fn(&mut T) -> &mut WasiHostCtx,
    fd: u32,
    offset: u64,
    len: u64,
) -> WasiResult<()> {
    let state = &get_ctx(caller.data_mut()).state;
    let entry = state.fds.get(&fd).ok_or(Errno::Badf)?;
    entry.require_right(rights::FD_ALLOCATE)?;
    match entry {
        FdEntry::File(f) => {
            f.os_file.allocate(offset, len)?;
            Ok(())
        }
        FdEntry::Dir(_) => Err(Errno::IsDir.into()),
        FdEntry::Stdin { .. } | FdEntry::Stdout { .. } => Err(Errno::Inval.into()),
    }
}

// =========================================================================
// Handle-relative confined path operations
// =========================================================================

fn require_dir(
    state: &WasiState,
    fd: u32,
    required_right: u64,
    require_mutate: bool,
) -> Result<&DirEntry, Errno> {
    let entry = state.fds.get(&fd).ok_or(Errno::Badf)?;
    let FdEntry::Dir(dir) = entry else {
        return Err(Errno::NotDir);
    };
    if require_mutate && !dir.dir_perms.contains(DirPerms::MUTATE) {
        return Err(Errno::NotCapable);
    }
    if (dir.rights_base & required_right) != required_right {
        return Err(Errno::NotCapable);
    }
    Ok(dir)
}

#[allow(clippy::too_many_arguments)]
fn path_open<T>(
    caller: &mut Caller<'_, T>,
    get_ctx: &dyn Fn(&mut T) -> &mut WasiHostCtx,
    dir_fd: u32,
    dirflags: u32,
    path_ptr: u32,
    path_len: u32,
    raw_oflags: u32,
    fs_rights_base: u64,
    fs_rights_inheriting: u64,
    raw_fdflags: u32,
    opened_fd_ptr: u32,
) -> WasiResult<()> {
    let oflags = u16::try_from(raw_oflags).map_err(|_| Errno::Inval)?;
    let fdflags = u16::try_from(raw_fdflags).map_err(|_| Errno::Inval)?;
    if (fdflags & !fdflags::ALL) != 0 {
        return Err(Errno::Inval.into());
    }

    let mem = &resolve_memory(caller, get_ctx)?;
    let guest_path = read_guest_path(caller, mem, path_ptr, path_len)?;

    let want_creat = (oflags & oflags::CREAT) != 0;
    let want_dir = (oflags & oflags::DIRECTORY) != 0;
    let want_excl = (oflags & oflags::EXCL) != 0;
    let want_trunc = (oflags & oflags::TRUNC) != 0;
    let follow_symlinks = (dirflags & lookupflags::SYMLINK_FOLLOW) != 0;

    let write_rights_mask = rights::FD_WRITE
        | rights::FD_ALLOCATE
        | rights::FD_FILESTAT_SET_SIZE
        | rights::FD_FILESTAT_SET_TIMES
        | rights::FD_DATASYNC
        | rights::FD_SYNC;
    let want_write = (fs_rights_base & write_rights_mask) != 0;
    let want_read = (fs_rights_base & rights::FD_READ) != 0;

    if want_dir && (want_creat || want_trunc || want_excl) {
        return Err(Errno::Inval.into());
    }

    let open_write = want_write || want_creat || want_trunc;
    let open_read = want_read || !open_write;

    let new_fd = {
        let state = &mut get_ctx(caller.data_mut()).state;
        let dir = require_dir(state, dir_fd, rights::PATH_OPEN, false)?;
        if want_creat
            && (!dir.dir_perms.contains(DirPerms::MUTATE)
                || (dir.rights_base & rights::PATH_CREATE_FILE) == 0)
        {
            return Err(Errno::NotCapable.into());
        }
        if want_trunc
            && (!dir.dir_perms.contains(DirPerms::MUTATE)
                || !dir.file_perms.contains(FilePerms::WRITE)
                || (dir.rights_base & rights::PATH_FILESTAT_SET_SIZE) == 0)
        {
            return Err(Errno::NotCapable.into());
        }
        if want_write && !want_dir && !dir.file_perms.contains(FilePerms::WRITE) {
            return Err(Errno::NotCapable.into());
        }
        if want_read && !want_dir && !dir.file_perms.contains(FilePerms::READ) {
            return Err(Errno::NotCapable.into());
        }

        let dir_perms = dir.dir_perms;
        let file_perms = dir.file_perms;
        let dir_inheriting = dir.rights_inheriting;

        let opened = dir.os_dir.open_path(
            &guest_path,
            OpenPathOptions {
                follow_symlinks,
                want_dir,
                open_read,
                open_write,
                want_creat,
                want_excl,
                want_trunc,
                fdflags,
            },
        )?;

        match opened {
            OpenedPath::Dir(os_dir) => {
                let eff_base = fs_rights_base & dir_inheriting & rights::dir_base_rights(dir_perms);
                let eff_inh = fs_rights_inheriting & dir_inheriting;
                state.allocate_fd(FdEntry::Dir(DirEntry {
                    os_dir,
                    preopen_name: None,
                    dir_perms,
                    file_perms,
                    rights_base: eff_base,
                    rights_inheriting: eff_inh,
                    flags: fdflags,
                    readdir_cache: None,
                }))?
            }
            OpenedPath::File(os_file) => {
                let eff_base =
                    fs_rights_base & dir_inheriting & rights::file_base_rights(file_perms);
                let eff_inh = fs_rights_inheriting & dir_inheriting;
                state.allocate_fd(FdEntry::File(FileEntry {
                    os_file,
                    rights_base: eff_base,
                    rights_inheriting: eff_inh,
                    flags: fdflags,
                }))?
            }
        }
    };

    write_u32(caller, mem, opened_fd_ptr, new_fd)
}

fn path_filestat_get<T>(
    caller: &mut Caller<'_, T>,
    get_ctx: &dyn Fn(&mut T) -> &mut WasiHostCtx,
    fd: u32,
    flags: u32,
    path_ptr: u32,
    path_len: u32,
    buf_ptr: u32,
) -> WasiResult<()> {
    let mem = &resolve_memory(caller, get_ctx)?;
    let guest_path = read_guest_path(caller, mem, path_ptr, path_len)?;
    let follow = (flags & lookupflags::SYMLINK_FOLLOW) != 0;

    let stat = {
        let state = &get_ctx(caller.data_mut()).state;
        let dir = require_dir(state, fd, rights::PATH_FILESTAT_GET, false)?;
        dir.os_dir.stat_path(&guest_path, follow)?
    };
    write_mem(caller, mem, buf_ptr, &stat.to_le_bytes())
}

#[allow(clippy::too_many_arguments)]
fn path_filestat_set_times<T>(
    caller: &mut Caller<'_, T>,
    get_ctx: &dyn Fn(&mut T) -> &mut WasiHostCtx,
    fd: u32,
    lookup_flags: u32,
    path_ptr: u32,
    path_len: u32,
    atim: u64,
    mtim: u64,
    raw_fst_flags: u32,
) -> WasiResult<()> {
    let fst_flags = u16::try_from(raw_fst_flags).map_err(|_| Errno::Inval)?;
    let mem = &resolve_memory(caller, get_ctx)?;
    let guest_path = read_guest_path(caller, mem, path_ptr, path_len)?;
    let follow = (lookup_flags & lookupflags::SYMLINK_FOLLOW) != 0;

    let state = &get_ctx(caller.data_mut()).state;
    let det_now = state.deterministic_now_ns();
    let dir = require_dir(state, fd, rights::PATH_FILESTAT_SET_TIMES, true)?;
    dir.os_dir
        .set_times_path(&guest_path, follow, atim, mtim, fst_flags, det_now)?;
    Ok(())
}

fn path_create_directory<T>(
    caller: &mut Caller<'_, T>,
    get_ctx: &dyn Fn(&mut T) -> &mut WasiHostCtx,
    fd: u32,
    path_ptr: u32,
    path_len: u32,
) -> WasiResult<()> {
    let mem = &resolve_memory(caller, get_ctx)?;
    let guest_path = read_guest_path(caller, mem, path_ptr, path_len)?;
    let state = &get_ctx(caller.data_mut()).state;
    let dir = require_dir(state, fd, rights::PATH_CREATE_DIRECTORY, true)?;
    dir.os_dir.create_dir(&guest_path)?;
    Ok(())
}

fn path_remove_directory<T>(
    caller: &mut Caller<'_, T>,
    get_ctx: &dyn Fn(&mut T) -> &mut WasiHostCtx,
    fd: u32,
    path_ptr: u32,
    path_len: u32,
) -> WasiResult<()> {
    let mem = &resolve_memory(caller, get_ctx)?;
    let guest_path = read_guest_path(caller, mem, path_ptr, path_len)?;
    let state = &get_ctx(caller.data_mut()).state;
    let dir = require_dir(state, fd, rights::PATH_REMOVE_DIRECTORY, true)?;
    dir.os_dir.remove_dir(&guest_path)?;
    Ok(())
}

fn path_unlink_file<T>(
    caller: &mut Caller<'_, T>,
    get_ctx: &dyn Fn(&mut T) -> &mut WasiHostCtx,
    fd: u32,
    path_ptr: u32,
    path_len: u32,
) -> WasiResult<()> {
    let mem = &resolve_memory(caller, get_ctx)?;
    let guest_path = read_guest_path(caller, mem, path_ptr, path_len)?;
    let state = &get_ctx(caller.data_mut()).state;
    let dir = require_dir(state, fd, rights::PATH_UNLINK_FILE, true)?;
    dir.os_dir.unlink_file(&guest_path)?;
    Ok(())
}

#[allow(clippy::too_many_arguments)]
fn path_rename<T>(
    caller: &mut Caller<'_, T>,
    get_ctx: &dyn Fn(&mut T) -> &mut WasiHostCtx,
    old_fd: u32,
    old_ptr: u32,
    old_len: u32,
    new_fd: u32,
    new_ptr: u32,
    new_len: u32,
) -> WasiResult<()> {
    let mem = &resolve_memory(caller, get_ctx)?;
    let old_path = read_guest_path(caller, mem, old_ptr, old_len)?;
    let new_path = read_guest_path(caller, mem, new_ptr, new_len)?;
    let state = &get_ctx(caller.data_mut()).state;
    let old_dir = require_dir(state, old_fd, rights::PATH_RENAME_SOURCE, true)?;
    let new_dir = require_dir(state, new_fd, rights::PATH_RENAME_TARGET, true)?;
    old_dir
        .os_dir
        .rename_to(&old_path, &new_dir.os_dir, &new_path)?;
    Ok(())
}

#[allow(clippy::too_many_arguments)]
fn path_link<T>(
    caller: &mut Caller<'_, T>,
    get_ctx: &dyn Fn(&mut T) -> &mut WasiHostCtx,
    old_fd: u32,
    old_flags: u32,
    old_ptr: u32,
    old_len: u32,
    new_fd: u32,
    new_ptr: u32,
    new_len: u32,
) -> WasiResult<()> {
    let mem = &resolve_memory(caller, get_ctx)?;
    let old_path = read_guest_path(caller, mem, old_ptr, old_len)?;
    let new_path = read_guest_path(caller, mem, new_ptr, new_len)?;
    let follow = (old_flags & lookupflags::SYMLINK_FOLLOW) != 0;
    let state = &get_ctx(caller.data_mut()).state;
    let old_dir = require_dir(state, old_fd, rights::PATH_LINK_SOURCE, true)?;
    let new_dir = require_dir(state, new_fd, rights::PATH_LINK_TARGET, true)?;
    old_dir
        .os_dir
        .link_to(&old_path, follow, &new_dir.os_dir, &new_path)?;
    Ok(())
}

#[allow(clippy::too_many_arguments)]
fn path_readlink<T>(
    caller: &mut Caller<'_, T>,
    get_ctx: &dyn Fn(&mut T) -> &mut WasiHostCtx,
    fd: u32,
    path_ptr: u32,
    path_len: u32,
    buf_ptr: u32,
    buf_len: u32,
    bufused_ptr: u32,
) -> WasiResult<()> {
    let mem = &resolve_memory(caller, get_ctx)?;
    check_mem_range(caller, mem, buf_ptr, buf_len)?;
    let guest_path = read_guest_path(caller, mem, path_ptr, path_len)?;

    let target = {
        let state = &get_ctx(caller.data_mut()).state;
        let dir = require_dir(state, fd, rights::PATH_READLINK, false)?;
        dir.os_dir.readlink(&guest_path)?
    };
    let copy_len = target.len().min(buf_len as usize);
    write_mem(caller, mem, buf_ptr, &target[..copy_len])?;
    write_u32(caller, mem, bufused_ptr, copy_len as u32)
}

#[allow(clippy::too_many_arguments)]
fn path_symlink<T>(
    caller: &mut Caller<'_, T>,
    get_ctx: &dyn Fn(&mut T) -> &mut WasiHostCtx,
    old_ptr: u32,
    old_len: u32,
    fd: u32,
    new_ptr: u32,
    new_len: u32,
) -> WasiResult<()> {
    let mem = &resolve_memory(caller, get_ctx)?;
    let old_path = read_guest_path(caller, mem, old_ptr, old_len)?;
    let new_path = read_guest_path(caller, mem, new_ptr, new_len)?;
    let state = &get_ctx(caller.data_mut()).state;
    let dir = require_dir(state, fd, rights::PATH_SYMLINK, true)?;
    dir.os_dir.symlink(&old_path, &new_path)?;
    Ok(())
}

// =========================================================================
// poll_oneoff with real Unix poll(2) + exact pipe/clock polling
// =========================================================================

#[derive(Clone, Copy)]
struct ClockSub {
    userdata: u64,
    wait_ns: u64,
}

#[derive(Clone, Copy)]
struct PollEvent {
    userdata: u64,
    error: Errno,
    event_type: u8,
    nbytes: u64,
    flags: u16,
}

impl PollEvent {
    fn to_le_bytes(self) -> [u8; 32] {
        let mut buf = [0u8; 32];
        buf[0..8].copy_from_slice(&self.userdata.to_le_bytes());
        buf[8..10].copy_from_slice(&self.error.raw().to_le_bytes());
        buf[10] = self.event_type;
        buf[16..24].copy_from_slice(&self.nbytes.to_le_bytes());
        buf[24..26].copy_from_slice(&self.flags.to_le_bytes());
        buf
    }
}

#[cfg(unix)]
#[derive(Clone, Copy)]
struct OsPollItem {
    userdata: u64,
    event_type: u8,
    raw_fd: libc::c_int,
    regular_remaining: Option<u64>,
}

#[cfg(unix)]
fn poll_unix_fds_raw(
    items: &[OsPollItem],
    timeout_ns: Option<u64>,
) -> Result<Vec<PollEvent>, Errno> {
    if items.is_empty() {
        return Ok(Vec::new());
    }
    let mut pfds: Vec<libc::pollfd> = items
        .iter()
        .map(|it| libc::pollfd {
            fd: it.raw_fd,
            events: if it.event_type == poll::EVENTTYPE_FD_READ {
                libc::POLLIN
            } else {
                libc::POLLOUT
            },
            revents: 0,
        })
        .collect();

    let deadline = timeout_ns.map(|ns| Instant::now() + Duration::from_nanos(ns));
    let rc = loop {
        let timeout_ms: libc::c_int = match (timeout_ns, deadline) {
            (Some(0), _) => 0,
            (Some(_), Some(dl)) => {
                let now = Instant::now();
                if now >= dl {
                    0
                } else {
                    let rem_ns = dl.saturating_duration_since(now).as_nanos();
                    let rem_ms = rem_ns.div_ceil(1_000_000).min(i32::MAX as u128);
                    rem_ms as libc::c_int
                }
            }
            _ => -1,
        };
        // SAFETY: `pfds` is a valid mutable slice of `pollfd` structs of length `pfds.len()`.
        let r = unsafe { libc::poll(pfds.as_mut_ptr(), pfds.len() as libc::nfds_t, timeout_ms) };
        if r >= 0 {
            break r;
        }
        let err = std::io::Error::last_os_error()
            .raw_os_error()
            .unwrap_or(libc::EIO);
        if err == libc::EINTR {
            if let Some(dl) = deadline
                && Instant::now() >= dl
            {
                break 0;
            }
            continue;
        }
        return Err(Errno::Io);
    };

    let mut out = Vec::new();
    if rc == 0 {
        return Ok(out);
    }

    for (item, pfd) in items.iter().zip(pfds.iter()) {
        let rev = pfd.revents;
        if rev == 0 {
            continue;
        }
        if (rev & libc::POLLNVAL) != 0 {
            out.push(PollEvent {
                userdata: item.userdata,
                error: Errno::Badf,
                event_type: item.event_type,
                nbytes: 0,
                flags: 0,
            });
            continue;
        }
        if (rev & libc::POLLERR) != 0 && (rev & (libc::POLLIN | libc::POLLOUT | libc::POLLHUP)) == 0
        {
            out.push(PollEvent {
                userdata: item.userdata,
                error: Errno::Io,
                event_type: item.event_type,
                nbytes: 0,
                flags: 0,
            });
            continue;
        }

        if item.event_type == poll::EVENTTYPE_FD_READ {
            let (nbytes, hangup) = if let Some(rem) = item.regular_remaining {
                (rem, rem == 0)
            } else if let Some(avail) = crate::os_fs::fionread(item.raw_fd) {
                let hup = (rev & libc::POLLHUP) != 0 || (avail == 0 && (rev & libc::POLLIN) != 0);
                (avail, hup)
            } else {
                let nb = u64::from((rev & libc::POLLIN) != 0);
                (nb, (rev & libc::POLLHUP) != 0)
            };
            out.push(PollEvent {
                userdata: item.userdata,
                error: Errno::Success,
                event_type: poll::EVENTTYPE_FD_READ,
                nbytes,
                flags: if hangup {
                    poll::EVENTRWFLAGS_FD_READWRITE_HANGUP
                } else {
                    0
                },
            });
        } else {
            let hup = (rev & libc::POLLHUP) != 0;
            let write_budget = if crate::os_fs::is_pipe_or_socket(item.raw_fd) {
                4096u64
            } else {
                IO_CHUNK_BYTES as u64
            };
            out.push(PollEvent {
                userdata: item.userdata,
                error: Errno::Success,
                event_type: poll::EVENTTYPE_FD_WRITE,
                nbytes: write_budget,
                flags: if hup {
                    poll::EVENTRWFLAGS_FD_READWRITE_HANGUP
                } else {
                    0
                },
            });
        }
    }

    Ok(out)
}

fn poll_oneoff<T>(
    caller: &mut Caller<'_, T>,
    get_ctx: &dyn Fn(&mut T) -> &mut WasiHostCtx,
    in_ptr: u32,
    out_ptr: u32,
    nsubscriptions: u32,
    nevents_ptr: u32,
) -> WasiResult<()> {
    if nsubscriptions == 0 {
        return Err(Errno::Inval.into());
    }

    let mem = &resolve_memory(caller, get_ctx)?;
    let in_bytes_len = nsubscriptions.checked_mul(48).ok_or(Errno::Fault)?;
    let out_bytes_len = nsubscriptions.checked_mul(32).ok_or(Errno::Fault)?;
    check_mem_range(caller, mem, in_ptr, in_bytes_len)?;
    check_mem_range(caller, mem, out_ptr, out_bytes_len)?;

    let raw_subs = read_mem(caller, mem, in_ptr, in_bytes_len as usize)?;
    let mut ready_events: Vec<PollEvent> = Vec::new();
    let mut pending_clocks: Vec<ClockSub> = Vec::new();
    #[cfg(unix)]
    let mut os_poll_items: Vec<OsPollItem> = Vec::new();
    #[cfg(windows)]
    let mut win_poll_items: Vec<crate::os_fs_windows::WinPollItem> = Vec::new();

    let clock_clone = {
        let state = &mut get_ctx(caller.data_mut()).state;
        let (subs, _) = raw_subs.as_chunks::<48>();
        for sub in subs {
            let userdata = u64::from_le_bytes(sub[0..8].try_into().unwrap());
            let tag = sub[8];
            match tag {
                poll::EVENTTYPE_CLOCK => {
                    let clock_id_raw = u32::from_le_bytes(sub[16..20].try_into().unwrap());
                    let timeout = u64::from_le_bytes(sub[24..32].try_into().unwrap());
                    let _precision = u64::from_le_bytes(sub[32..40].try_into().unwrap());
                    let flags = u16::from_le_bytes(sub[40..42].try_into().unwrap());
                    let Some(clock_id) = ClockId::from_raw(clock_id_raw) else {
                        ready_events.push(PollEvent {
                            userdata,
                            error: Errno::Inval,
                            event_type: poll::EVENTTYPE_CLOCK,
                            nbytes: 0,
                            flags: 0,
                        });
                        continue;
                    };
                    let wait_ns = if (flags & poll::SUBCLOCKFLAGS_ABSTIME) != 0 {
                        let now = state.clock.peek_ns(clock_id);
                        timeout.saturating_sub(now)
                    } else {
                        timeout
                    };
                    if wait_ns == 0 {
                        ready_events.push(PollEvent {
                            userdata,
                            error: Errno::Success,
                            event_type: poll::EVENTTYPE_CLOCK,
                            nbytes: 0,
                            flags: 0,
                        });
                    } else {
                        pending_clocks.push(ClockSub { userdata, wait_ns });
                    }
                }
                poll::EVENTTYPE_FD_READ => {
                    let fd = u32::from_le_bytes(sub[16..20].try_into().unwrap());
                    match state.fds.get_mut(&fd) {
                        None => ready_events.push(PollEvent {
                            userdata,
                            error: Errno::Badf,
                            event_type: poll::EVENTTYPE_FD_READ,
                            nbytes: 0,
                            flags: 0,
                        }),
                        Some(entry) => {
                            if (entry.rights_base() & rights::POLL_FD_READWRITE) == 0
                                || (entry.rights_base() & rights::FD_READ) == 0
                            {
                                ready_events.push(PollEvent {
                                    userdata,
                                    error: Errno::NotCapable,
                                    event_type: poll::EVENTTYPE_FD_READ,
                                    nbytes: 0,
                                    flags: 0,
                                });
                            } else {
                                match entry {
                                    FdEntry::Stdin { stream, .. } => match stream {
                                        StdinStream::Null => ready_events.push(PollEvent {
                                            userdata,
                                            error: Errno::Success,
                                            event_type: poll::EVENTTYPE_FD_READ,
                                            nbytes: 0,
                                            flags: poll::EVENTRWFLAGS_FD_READWRITE_HANGUP,
                                        }),
                                        StdinStream::Pipe(pipe) => {
                                            let rem = pipe.remaining();
                                            ready_events.push(PollEvent {
                                                userdata,
                                                error: Errno::Success,
                                                event_type: poll::EVENTTYPE_FD_READ,
                                                nbytes: rem as u64,
                                                flags: if rem == 0 {
                                                    poll::EVENTRWFLAGS_FD_READWRITE_HANGUP
                                                } else {
                                                    0
                                                },
                                            });
                                        }
                                        StdinStream::Inherit => {
                                            #[cfg(unix)]
                                            os_poll_items.push(OsPollItem {
                                                userdata,
                                                event_type: poll::EVENTTYPE_FD_READ,
                                                raw_fd: libc::STDIN_FILENO,
                                                regular_remaining: None,
                                            });
                                            #[cfg(windows)]
                                            win_poll_items
                                                .push(crate::os_fs_windows::WinPollItem {
                                                userdata,
                                                event_type: poll::EVENTTYPE_FD_READ,
                                                kind: crate::os_fs_windows::WinStdHandleKind::Stdin,
                                            });
                                            #[cfg(not(any(unix, windows)))]
                                            ready_events.push(PollEvent {
                                                userdata,
                                                error: Errno::NoSys,
                                                event_type: poll::EVENTTYPE_FD_READ,
                                                nbytes: 0,
                                                flags: 0,
                                            });
                                        }
                                    },
                                    FdEntry::File(f) => {
                                        let pos = f.os_file.stream_position().unwrap_or(0);
                                        let len = f.os_file.stat().map(|s| s.size).unwrap_or(pos);
                                        let rem = len.saturating_sub(pos);
                                        #[cfg(unix)]
                                        os_poll_items.push(OsPollItem {
                                            userdata,
                                            event_type: poll::EVENTTYPE_FD_READ,
                                            raw_fd: f.os_file.as_raw_fd(),
                                            regular_remaining: Some(rem),
                                        });
                                        #[cfg(not(unix))]
                                        ready_events.push(PollEvent {
                                            userdata,
                                            error: Errno::Success,
                                            event_type: poll::EVENTTYPE_FD_READ,
                                            nbytes: rem,
                                            flags: if rem == 0 {
                                                poll::EVENTRWFLAGS_FD_READWRITE_HANGUP
                                            } else {
                                                0
                                            },
                                        });
                                    }
                                    FdEntry::Dir(_) => ready_events.push(PollEvent {
                                        userdata,
                                        error: Errno::IsDir,
                                        event_type: poll::EVENTTYPE_FD_READ,
                                        nbytes: 0,
                                        flags: 0,
                                    }),
                                    FdEntry::Stdout { .. } => ready_events.push(PollEvent {
                                        userdata,
                                        error: Errno::NotCapable,
                                        event_type: poll::EVENTTYPE_FD_READ,
                                        nbytes: 0,
                                        flags: 0,
                                    }),
                                }
                            }
                        }
                    }
                }
                poll::EVENTTYPE_FD_WRITE => {
                    let fd = u32::from_le_bytes(sub[16..20].try_into().unwrap());
                    match state.fds.get(&fd) {
                        None => ready_events.push(PollEvent {
                            userdata,
                            error: Errno::Badf,
                            event_type: poll::EVENTTYPE_FD_WRITE,
                            nbytes: 0,
                            flags: 0,
                        }),
                        Some(entry) => {
                            if (entry.rights_base() & rights::POLL_FD_READWRITE) == 0
                                || (entry.rights_base() & rights::FD_WRITE) == 0
                            {
                                ready_events.push(PollEvent {
                                    userdata,
                                    error: Errno::NotCapable,
                                    event_type: poll::EVENTTYPE_FD_WRITE,
                                    nbytes: 0,
                                    flags: 0,
                                });
                            } else {
                                match entry {
                                    FdEntry::Stdout { stream, .. } => {
                                        match stream {
                                            StdoutStream::Null => ready_events.push(PollEvent {
                                                userdata,
                                                error: Errno::Success,
                                                event_type: poll::EVENTTYPE_FD_WRITE,
                                                nbytes: IO_CHUNK_BYTES as u64,
                                                flags: 0,
                                            }),
                                            StdoutStream::Pipe(pipe) => {
                                                let cap =
                                                    pipe.writable_capacity().min(IO_CHUNK_BYTES);
                                                ready_events.push(PollEvent {
                                                    userdata,
                                                    error: Errno::Success,
                                                    event_type: poll::EVENTTYPE_FD_WRITE,
                                                    nbytes: cap as u64,
                                                    flags: 0,
                                                });
                                            }
                                            StdoutStream::InheritStdout => {
                                                #[cfg(unix)]
                                                os_poll_items.push(OsPollItem {
                                                    userdata,
                                                    event_type: poll::EVENTTYPE_FD_WRITE,
                                                    raw_fd: libc::STDOUT_FILENO,
                                                    regular_remaining: None,
                                                });
                                                #[cfg(windows)]
                                            win_poll_items.push(crate::os_fs_windows::WinPollItem {
                                                userdata,
                                                event_type: poll::EVENTTYPE_FD_WRITE,
                                                kind: crate::os_fs_windows::WinStdHandleKind::Stdout,
                                            });
                                                #[cfg(not(any(unix, windows)))]
                                                ready_events.push(PollEvent {
                                                    userdata,
                                                    error: Errno::Success,
                                                    event_type: poll::EVENTTYPE_FD_WRITE,
                                                    nbytes: IO_CHUNK_BYTES as u64,
                                                    flags: 0,
                                                });
                                            }
                                            StdoutStream::InheritStderr => {
                                                #[cfg(unix)]
                                                os_poll_items.push(OsPollItem {
                                                    userdata,
                                                    event_type: poll::EVENTTYPE_FD_WRITE,
                                                    raw_fd: libc::STDERR_FILENO,
                                                    regular_remaining: None,
                                                });
                                                #[cfg(windows)]
                                            win_poll_items.push(crate::os_fs_windows::WinPollItem {
                                                userdata,
                                                event_type: poll::EVENTTYPE_FD_WRITE,
                                                kind: crate::os_fs_windows::WinStdHandleKind::Stderr,
                                            });
                                                #[cfg(not(any(unix, windows)))]
                                                ready_events.push(PollEvent {
                                                    userdata,
                                                    error: Errno::Success,
                                                    event_type: poll::EVENTTYPE_FD_WRITE,
                                                    nbytes: IO_CHUNK_BYTES as u64,
                                                    flags: 0,
                                                });
                                            }
                                        }
                                    }
                                    FdEntry::File(f) => {
                                        #[cfg(unix)]
                                        os_poll_items.push(OsPollItem {
                                            userdata,
                                            event_type: poll::EVENTTYPE_FD_WRITE,
                                            raw_fd: f.os_file.as_raw_fd(),
                                            regular_remaining: None,
                                        });
                                        #[cfg(not(unix))]
                                        {
                                            let _ = f;
                                            ready_events.push(PollEvent {
                                                userdata,
                                                error: Errno::Success,
                                                event_type: poll::EVENTTYPE_FD_WRITE,
                                                nbytes: IO_CHUNK_BYTES as u64,
                                                flags: 0,
                                            });
                                        }
                                    }
                                    FdEntry::Dir(_) => ready_events.push(PollEvent {
                                        userdata,
                                        error: Errno::IsDir,
                                        event_type: poll::EVENTTYPE_FD_WRITE,
                                        nbytes: 0,
                                        flags: 0,
                                    }),
                                    FdEntry::Stdin { .. } => ready_events.push(PollEvent {
                                        userdata,
                                        error: Errno::NotCapable,
                                        event_type: poll::EVENTTYPE_FD_WRITE,
                                        nbytes: 0,
                                        flags: 0,
                                    }),
                                }
                            }
                        }
                    }
                }
                _ => return Err(Errno::Inval.into()),
            }
        }
        state.clock.clone()
    };

    #[cfg(unix)]
    if !os_poll_items.is_empty() {
        if !ready_events.is_empty() {
            // Non-blocking poll so already-ready OS FDs are reported alongside immediate events.
            ready_events.extend(poll_unix_fds_raw(&os_poll_items, Some(0))?);
        } else if !pending_clocks.is_empty() {
            let min_wait = pending_clocks.iter().map(|c| c.wait_ns).min().unwrap_or(0);
            match &clock_clone {
                WasiClock::Deterministic(det) => {
                    let os_ready = poll_unix_fds_raw(&os_poll_items, Some(0))?;
                    if !os_ready.is_empty() {
                        ready_events.extend(os_ready);
                    } else {
                        det.advance_ns(min_wait);
                        push_expired_clocks(&mut ready_events, &pending_clocks, min_wait);
                    }
                }
                WasiClock::System { .. } => {
                    let os_ready = poll_unix_fds_raw(&os_poll_items, Some(min_wait))?;
                    if !os_ready.is_empty() {
                        ready_events.extend(os_ready);
                    } else {
                        push_expired_clocks(&mut ready_events, &pending_clocks, min_wait);
                    }
                }
            }
        } else {
            ready_events.extend(poll_unix_fds_raw(&os_poll_items, None)?);
        }
    }

    #[cfg(windows)]
    if !win_poll_items.is_empty() {
        let to_event = |ev: crate::os_fs_windows::WinPollReady| PollEvent {
            userdata: ev.userdata,
            error: ev.error,
            event_type: ev.event_type,
            nbytes: ev.nbytes,
            flags: ev.flags,
        };
        if !ready_events.is_empty() {
            ready_events.extend(
                crate::os_fs_windows::poll_windows_handles(&win_poll_items, Some(0))
                    .into_iter()
                    .map(to_event),
            );
        } else if !pending_clocks.is_empty() {
            let min_wait = pending_clocks.iter().map(|c| c.wait_ns).min().unwrap_or(0);
            match &clock_clone {
                WasiClock::Deterministic(det) => {
                    let os_ready =
                        crate::os_fs_windows::poll_windows_handles(&win_poll_items, Some(0));
                    if !os_ready.is_empty() {
                        ready_events.extend(os_ready.into_iter().map(to_event));
                    } else {
                        det.advance_ns(min_wait);
                        push_expired_clocks(&mut ready_events, &pending_clocks, min_wait);
                    }
                }
                WasiClock::System { .. } => {
                    let os_ready =
                        crate::os_fs_windows::poll_windows_handles(&win_poll_items, Some(min_wait));
                    if !os_ready.is_empty() {
                        ready_events.extend(os_ready.into_iter().map(to_event));
                    } else {
                        push_expired_clocks(&mut ready_events, &pending_clocks, min_wait);
                    }
                }
            }
        } else {
            ready_events.extend(
                crate::os_fs_windows::poll_windows_handles(&win_poll_items, None)
                    .into_iter()
                    .map(to_event),
            );
        }
    }

    if ready_events.is_empty() && !pending_clocks.is_empty() {
        let min_wait = pending_clocks.iter().map(|c| c.wait_ns).min().unwrap_or(0);
        match clock_clone {
            WasiClock::Deterministic(det) => det.advance_ns(min_wait),
            WasiClock::System { .. } => {
                #[cfg(windows)]
                crate::os_fs_windows::windows_sleep_ns(min_wait);
                #[cfg(not(windows))]
                thread::sleep(Duration::from_nanos(min_wait));
            }
        }
        push_expired_clocks(&mut ready_events, &pending_clocks, min_wait);
    }

    let mut out_buf = Vec::with_capacity(ready_events.len() * 32);
    for event in &ready_events {
        out_buf.extend_from_slice(&event.to_le_bytes());
    }
    write_mem(caller, mem, out_ptr, &out_buf)?;
    write_u32(caller, mem, nevents_ptr, ready_events.len() as u32)
}

fn push_expired_clocks(
    ready_events: &mut Vec<PollEvent>,
    pending_clocks: &[ClockSub],
    min_wait: u64,
) {
    for c in pending_clocks {
        if c.wait_ns <= min_wait {
            ready_events.push(PollEvent {
                userdata: c.userdata,
                error: Errno::Success,
                event_type: poll::EVENTTYPE_CLOCK,
                nbytes: 0,
                flags: 0,
            });
        }
    }
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;

    #[test]
    fn poll_unix_fds_detects_pipe_readiness_and_eof() {
        let mut fds = [0 as libc::c_int; 2];
        assert_eq!(unsafe { libc::pipe(fds.as_mut_ptr()) }, 0);
        let read_fd = fds[0];
        let write_fd = fds[1];

        let item = OsPollItem {
            userdata: 0xAA,
            event_type: poll::EVENTTYPE_FD_READ,
            raw_fd: read_fd,
            regular_remaining: None,
        };

        // Empty pipe with open writer must NOT report ready on non-blocking poll.
        let empty = poll_unix_fds_raw(&[item], Some(0)).unwrap();
        assert!(empty.is_empty());

        // Write 5 bytes -> immediately ready with nbytes == 5 and hangup == 0.
        let msg = b"hello";
        assert_eq!(
            unsafe { libc::write(write_fd, msg.as_ptr().cast(), msg.len()) },
            5
        );
        let ready = poll_unix_fds_raw(&[item], Some(0)).unwrap();
        assert_eq!(ready.len(), 1);
        assert_eq!(ready[0].userdata, 0xAA);
        assert_eq!(ready[0].error, Errno::Success);
        assert_eq!(ready[0].nbytes, 5);
        assert_eq!(ready[0].flags, 0);

        // Drain pipe and close writer -> hangup/EOF reported.
        let mut drain = [0u8; 5];
        assert_eq!(
            unsafe { libc::read(read_fd, drain.as_mut_ptr().cast(), drain.len()) },
            5
        );
        unsafe {
            libc::close(write_fd);
        }
        let hup = poll_unix_fds_raw(&[item], Some(0)).unwrap();
        assert_eq!(hup.len(), 1);
        assert_eq!(hup[0].error, Errno::Success);
        assert_eq!(hup[0].flags & poll::EVENTRWFLAGS_FD_READWRITE_HANGUP, 1);

        unsafe {
            libc::close(read_fd);
        }
    }
}
