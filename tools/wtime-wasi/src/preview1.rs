//! Implementation and registration of `wasi_snapshot_preview1` host functions.

use std::fs::{self, OpenOptions};
use std::io::{Read, Seek, SeekFrom, Write};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use wtime_runtime::{Caller, Error, ErrorKind, External, Linker, Memory, Store, TrapCode, Value};
use wtime_types::{FuncType, ValType};

use crate::WasiCtx;
use crate::clock::WasiClock;
use crate::fs_sandbox::{
    FileStat, apply_file_times, apply_no_follow, collect_dir_entries, file_pread, file_pwrite,
    io_err_to_errno, metadata_to_filestat, open_append_handle, open_sandboxed_file,
    resolve_sandboxed_path, symlink_escapes_root, verify_opened_file_within_root,
};
use crate::state::{DirEntry, FdEntry, FileEntry, PROC_EXIT_TRAP_PREFIX, WasiState};
use crate::stdio::PollStatus;
use crate::types::{
    ClockId, DirPerms, Errno, FilePerms, FileType, WASI_SNAPSHOT_PREVIEW1, fdflags, lookupflags,
    oflags, poll, rights, whence,
};

/// Bounded per-chunk host buffer size to prevent DoS from oversized guest I/O lengths.
const IO_CHUNK_BYTES: usize = 64 * 1024;

/// Maximum guest path byte length accepted by `path_*` calls.
const MAX_GUEST_PATH_BYTES: usize = 64 * 1024;

/// Maximum `poll_oneoff` sleep slice before re-checking the store cancellation token.
const POLL_CANCEL_SLICE: Duration = Duration::from_millis(20);

enum WasiError {
    Errno(Errno),
    Runtime(Error),
}

impl From<Errno> for WasiError {
    fn from(value: Errno) -> Self {
        Self::Errno(value)
    }
}

type WasiResult<T> = Result<T, WasiError>;

#[inline]
fn arg_u32(args: &[Value], index: usize) -> Result<u32, WasiError> {
    match args.get(index) {
        Some(Value::I32(v)) => Ok(*v as u32),
        _ => Err(WasiError::Runtime(Error::new(
            ErrorKind::Host,
            "unexpected WASI i32 argument",
        ))),
    }
}

#[inline]
fn arg_u64(args: &[Value], index: usize) -> Result<u64, WasiError> {
    match args.get(index) {
        Some(Value::I64(v)) => Ok(*v as u64),
        _ => Err(WasiError::Runtime(Error::new(
            ErrorKind::Host,
            "unexpected WASI i64 argument",
        ))),
    }
}

#[inline]
fn arg_i64(args: &[Value], index: usize) -> Result<i64, WasiError> {
    match args.get(index) {
        Some(Value::I64(v)) => Ok(*v),
        _ => Err(WasiError::Runtime(Error::new(
            ErrorKind::Host,
            "unexpected WASI i64 argument",
        ))),
    }
}

fn lock_state(state: &Mutex<WasiState>) -> Result<std::sync::MutexGuard<'_, WasiState>, WasiError> {
    state
        .lock()
        .map_err(|_| WasiError::Runtime(Error::new(ErrorKind::Host, "WASI context lock poisoned")))
}

fn get_memory(state: &Mutex<WasiState>) -> WasiResult<Memory> {
    let guard = lock_state(state)?;
    guard.memory.ok_or_else(|| {
        WasiError::Runtime(Error::new(
            ErrorKind::Host,
            "WASI guest memory not attached; call WasiCtx::attach_instance or WasiCtx::set_memory",
        ))
    })
}

fn map_mem_err(err: Error) -> WasiError {
    if err.kind == ErrorKind::Trap && err.trap_code == Some(TrapCode::MemoryOutOfBounds) {
        WasiError::Errno(Errno::Fault)
    } else {
        WasiError::Runtime(err)
    }
}

fn check_mem_range(store: &Store, mem: Memory, ptr: u32, len: u32) -> WasiResult<()> {
    let start = u64::from(ptr);
    if len == 0 {
        store.read_memory(mem, start, 0).map_err(map_mem_err)?;
        return Ok(());
    }
    let end = start
        .checked_add(u64::from(len))
        .ok_or(WasiError::Errno(Errno::Fault))?;
    store.read_memory(mem, end - 1, 1).map_err(map_mem_err)?;
    Ok(())
}

fn read_mem(store: &Store, mem: Memory, ptr: u32, len: usize) -> WasiResult<Vec<u8>> {
    store
        .read_memory(mem, u64::from(ptr), len)
        .map_err(map_mem_err)
}

fn write_mem(store: &mut Store, mem: Memory, ptr: u32, bytes: &[u8]) -> WasiResult<()> {
    store
        .write_memory(mem, u64::from(ptr), bytes)
        .map_err(map_mem_err)
}

fn write_u32(store: &mut Store, mem: Memory, ptr: u32, value: u32) -> WasiResult<()> {
    write_mem(store, mem, ptr, &value.to_le_bytes())
}

fn write_u64(store: &mut Store, mem: Memory, ptr: u32, value: u64) -> WasiResult<()> {
    write_mem(store, mem, ptr, &value.to_le_bytes())
}

fn read_iovecs(
    store: &Store,
    mem: Memory,
    iovs_ptr: u32,
    iovs_len: u32,
) -> WasiResult<Vec<(u32, u32)>> {
    let byte_len = iovs_len
        .checked_mul(8)
        .ok_or(WasiError::Errno(Errno::Fault))?;
    check_mem_range(store, mem, iovs_ptr, byte_len)?;
    let raw = read_mem(store, mem, iovs_ptr, byte_len as usize)?;
    let mut out = Vec::with_capacity(iovs_len as usize);
    let (chunks, _) = raw.as_chunks::<8>();
    for chunk in chunks {
        let ptr = u32::from_le_bytes([chunk[0], chunk[1], chunk[2], chunk[3]]);
        let len = u32::from_le_bytes([chunk[4], chunk[5], chunk[6], chunk[7]]);
        out.push((ptr, len));
    }
    Ok(out)
}

fn read_guest_path(store: &Store, mem: Memory, ptr: u32, len: u32) -> WasiResult<String> {
    if (len as usize) > MAX_GUEST_PATH_BYTES {
        return Err(WasiError::Errno(Errno::NameTooLong));
    }
    let raw = read_mem(store, mem, ptr, len as usize)?;
    String::from_utf8(raw).map_err(|_| WasiError::Errno(Errno::Ilseq))
}

fn finish_errno(result: WasiResult<()>) -> Result<Vec<Value>, Error> {
    match result {
        Ok(()) => Ok(vec![Value::I32(Errno::Success.as_i32())]),
        Err(WasiError::Errno(e)) => Ok(vec![Value::I32(e.as_i32())]),
        Err(WasiError::Runtime(err)) => Err(err),
    }
}

fn register_errno_fn<F>(
    store: &mut Store,
    linker: &mut Linker,
    state: &Arc<Mutex<WasiState>>,
    name: &str,
    params: Vec<ValType>,
    handler: F,
) -> Result<(), Error>
where
    F: Fn(&mut Caller<'_>, &Mutex<WasiState>, &[Value]) -> WasiResult<()> + Send + Sync + 'static,
{
    let state = Arc::clone(state);
    let func = store.create_host_func_with_caller(
        FuncType::new(params, vec![ValType::I32]),
        move |caller, args| finish_errno(handler(caller, &state, args)),
    )?;
    linker.define(WASI_SNAPSHOT_PREVIEW1, name, External::Func(func))
}

/// Registers all `wasi_snapshot_preview1` host functions on `linker` backed by `ctx`.
pub fn register_all(store: &mut Store, linker: &mut Linker, ctx: &WasiCtx) -> Result<(), Error> {
    let state = ctx.shared_state();
    use ValType::{I32, I64};

    // Process arguments & environment
    register_errno_fn(store, linker, state, "args_get", vec![I32, I32], args_get)?;
    register_errno_fn(
        store,
        linker,
        state,
        "args_sizes_get",
        vec![I32, I32],
        args_sizes_get,
    )?;
    register_errno_fn(
        store,
        linker,
        state,
        "environ_get",
        vec![I32, I32],
        environ_get,
    )?;
    register_errno_fn(
        store,
        linker,
        state,
        "environ_sizes_get",
        vec![I32, I32],
        environ_sizes_get,
    )?;

    // Clocks & randomness
    register_errno_fn(
        store,
        linker,
        state,
        "clock_res_get",
        vec![I32, I32],
        clock_res_get,
    )?;
    register_errno_fn(
        store,
        linker,
        state,
        "clock_time_get",
        vec![I32, I64, I32],
        clock_time_get,
    )?;
    register_errno_fn(
        store,
        linker,
        state,
        "random_get",
        vec![I32, I32],
        random_get,
    )?;

    // Process lifecycle & scheduling
    {
        let exit_state = Arc::clone(state);
        let proc_exit_func = store.create_host_func_with_caller(
            FuncType::new(vec![I32], vec![]),
            move |_caller, args| {
                let code = match args.first() {
                    Some(Value::I32(v)) => *v,
                    _ => {
                        return Err(Error::new(
                            ErrorKind::Host,
                            "unexpected WASI proc_exit argument",
                        ));
                    }
                };
                if let Ok(mut guard) = exit_state.lock() {
                    guard.exit_code = Some(code);
                }
                Err(Error::trap(
                    TrapCode::Other,
                    format!("{PROC_EXIT_TRAP_PREFIX}{code}"),
                ))
            },
        )?;
        linker.define(
            WASI_SNAPSHOT_PREVIEW1,
            "proc_exit",
            External::Func(proc_exit_func),
        )?;
    }
    register_errno_fn(
        store,
        linker,
        state,
        "proc_raise",
        vec![I32],
        |_c, _s, _| Err(Errno::NoSys.into()),
    )?;
    register_errno_fn(store, linker, state, "sched_yield", vec![], sched_yield)?;

    // File descriptor operations
    register_errno_fn(
        store,
        linker,
        state,
        "fd_advise",
        vec![I32, I64, I64, I32],
        fd_advise,
    )?;
    register_errno_fn(
        store,
        linker,
        state,
        "fd_allocate",
        vec![I32, I64, I64],
        fd_allocate,
    )?;
    register_errno_fn(store, linker, state, "fd_close", vec![I32], fd_close)?;
    register_errno_fn(store, linker, state, "fd_datasync", vec![I32], fd_datasync)?;
    register_errno_fn(
        store,
        linker,
        state,
        "fd_fdstat_get",
        vec![I32, I32],
        fd_fdstat_get,
    )?;
    register_errno_fn(
        store,
        linker,
        state,
        "fd_fdstat_set_flags",
        vec![I32, I32],
        fd_fdstat_set_flags,
    )?;
    register_errno_fn(
        store,
        linker,
        state,
        "fd_fdstat_set_rights",
        vec![I32, I64, I64],
        fd_fdstat_set_rights,
    )?;
    register_errno_fn(
        store,
        linker,
        state,
        "fd_filestat_get",
        vec![I32, I32],
        fd_filestat_get,
    )?;
    register_errno_fn(
        store,
        linker,
        state,
        "fd_filestat_set_size",
        vec![I32, I64],
        fd_filestat_set_size,
    )?;
    register_errno_fn(
        store,
        linker,
        state,
        "fd_filestat_set_times",
        vec![I32, I64, I64, I32],
        fd_filestat_set_times,
    )?;
    register_errno_fn(
        store,
        linker,
        state,
        "fd_pread",
        vec![I32, I32, I32, I64, I32],
        fd_pread,
    )?;
    register_errno_fn(
        store,
        linker,
        state,
        "fd_prestat_get",
        vec![I32, I32],
        fd_prestat_get,
    )?;
    register_errno_fn(
        store,
        linker,
        state,
        "fd_prestat_dir_name",
        vec![I32, I32, I32],
        fd_prestat_dir_name,
    )?;
    register_errno_fn(
        store,
        linker,
        state,
        "fd_pwrite",
        vec![I32, I32, I32, I64, I32],
        fd_pwrite,
    )?;
    register_errno_fn(
        store,
        linker,
        state,
        "fd_read",
        vec![I32, I32, I32, I32],
        fd_read,
    )?;
    register_errno_fn(
        store,
        linker,
        state,
        "fd_readdir",
        vec![I32, I32, I32, I64, I32],
        fd_readdir,
    )?;
    register_errno_fn(
        store,
        linker,
        state,
        "fd_renumber",
        vec![I32, I32],
        fd_renumber,
    )?;
    register_errno_fn(
        store,
        linker,
        state,
        "fd_seek",
        vec![I32, I64, I32, I32],
        fd_seek,
    )?;
    register_errno_fn(store, linker, state, "fd_sync", vec![I32], fd_sync)?;
    register_errno_fn(store, linker, state, "fd_tell", vec![I32, I32], fd_tell)?;
    register_errno_fn(
        store,
        linker,
        state,
        "fd_write",
        vec![I32, I32, I32, I32],
        fd_write,
    )?;

    // Path / filesystem operations
    register_errno_fn(
        store,
        linker,
        state,
        "path_create_directory",
        vec![I32, I32, I32],
        path_create_directory,
    )?;
    register_errno_fn(
        store,
        linker,
        state,
        "path_filestat_get",
        vec![I32, I32, I32, I32, I32],
        path_filestat_get,
    )?;
    register_errno_fn(
        store,
        linker,
        state,
        "path_filestat_set_times",
        vec![I32, I32, I32, I32, I64, I64, I32],
        path_filestat_set_times,
    )?;
    register_errno_fn(
        store,
        linker,
        state,
        "path_link",
        vec![I32, I32, I32, I32, I32, I32, I32],
        path_link,
    )?;
    register_errno_fn(
        store,
        linker,
        state,
        "path_open",
        vec![I32, I32, I32, I32, I32, I64, I64, I32, I32],
        path_open,
    )?;
    register_errno_fn(
        store,
        linker,
        state,
        "path_readlink",
        vec![I32, I32, I32, I32, I32, I32],
        path_readlink,
    )?;
    register_errno_fn(
        store,
        linker,
        state,
        "path_remove_directory",
        vec![I32, I32, I32],
        path_remove_directory,
    )?;
    register_errno_fn(
        store,
        linker,
        state,
        "path_rename",
        vec![I32, I32, I32, I32, I32, I32],
        path_rename,
    )?;
    register_errno_fn(
        store,
        linker,
        state,
        "path_symlink",
        vec![I32, I32, I32, I32, I32],
        path_symlink,
    )?;
    register_errno_fn(
        store,
        linker,
        state,
        "path_unlink_file",
        vec![I32, I32, I32],
        path_unlink_file,
    )?;

    // Event polling
    register_errno_fn(
        store,
        linker,
        state,
        "poll_oneoff",
        vec![I32, I32, I32, I32],
        poll_oneoff,
    )?;

    // Sockets (intentionally disabled in sandboxed host -> ENOSYS)
    register_errno_fn(
        store,
        linker,
        state,
        "sock_accept",
        vec![I32, I32, I32],
        |_c, _s, _| Err(Errno::NoSys.into()),
    )?;
    register_errno_fn(
        store,
        linker,
        state,
        "sock_recv",
        vec![I32, I32, I32, I32, I32, I32],
        |_c, _s, _| Err(Errno::NoSys.into()),
    )?;
    register_errno_fn(
        store,
        linker,
        state,
        "sock_send",
        vec![I32, I32, I32, I32, I32],
        |_c, _s, _| Err(Errno::NoSys.into()),
    )?;
    register_errno_fn(
        store,
        linker,
        state,
        "sock_shutdown",
        vec![I32, I32],
        |_c, _s, _| Err(Errno::NoSys.into()),
    )?;

    Ok(())
}

// -----------------------------------------------------------------------------
// Arguments & environment
// -----------------------------------------------------------------------------

fn write_string_table_sizes(
    store: &mut Store,
    mem: Memory,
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
    write_u32(store, mem, count_ptr, count)?;
    write_u32(store, mem, buf_size_ptr, total)?;
    Ok(())
}

fn write_string_table(
    store: &mut Store,
    mem: Memory,
    items: &[Vec<u8>],
    ptrs_base: u32,
    buf_base: u32,
) -> WasiResult<()> {
    let mut ptr_cursor = ptrs_base;
    let mut buf_cursor = buf_base;
    for item in items {
        write_u32(store, mem, ptr_cursor, buf_cursor)?;
        write_mem(store, mem, buf_cursor, item)?;
        let nul_pos = u32::try_from(item.len())
            .ok()
            .and_then(|n| buf_cursor.checked_add(n))
            .ok_or(Errno::Fault)?;
        write_mem(store, mem, nul_pos, &[0u8])?;
        ptr_cursor = ptr_cursor.checked_add(4).ok_or(Errno::Fault)?;
        buf_cursor = nul_pos.checked_add(1).ok_or(Errno::Fault)?;
    }
    Ok(())
}

fn args_sizes_get(
    caller: &mut Caller<'_>,
    state: &Mutex<WasiState>,
    args: &[Value],
) -> WasiResult<()> {
    let argc_ptr = arg_u32(args, 0)?;
    let buf_size_ptr = arg_u32(args, 1)?;
    let mem = get_memory(state)?;
    let items = lock_state(state)?.args.clone();
    write_string_table_sizes(caller.store(), mem, &items, argc_ptr, buf_size_ptr)
}

fn args_get(caller: &mut Caller<'_>, state: &Mutex<WasiState>, args: &[Value]) -> WasiResult<()> {
    let argv_ptr = arg_u32(args, 0)?;
    let argv_buf_ptr = arg_u32(args, 1)?;
    let mem = get_memory(state)?;
    let items = lock_state(state)?.args.clone();
    write_string_table(caller.store(), mem, &items, argv_ptr, argv_buf_ptr)
}

fn environ_sizes_get(
    caller: &mut Caller<'_>,
    state: &Mutex<WasiState>,
    args: &[Value],
) -> WasiResult<()> {
    let count_ptr = arg_u32(args, 0)?;
    let buf_size_ptr = arg_u32(args, 1)?;
    let mem = get_memory(state)?;
    let items = lock_state(state)?.envs.clone();
    write_string_table_sizes(caller.store(), mem, &items, count_ptr, buf_size_ptr)
}

fn environ_get(
    caller: &mut Caller<'_>,
    state: &Mutex<WasiState>,
    args: &[Value],
) -> WasiResult<()> {
    let env_ptr = arg_u32(args, 0)?;
    let env_buf_ptr = arg_u32(args, 1)?;
    let mem = get_memory(state)?;
    let items = lock_state(state)?.envs.clone();
    write_string_table(caller.store(), mem, &items, env_ptr, env_buf_ptr)
}

// -----------------------------------------------------------------------------
// Clocks, randomness & scheduling
// -----------------------------------------------------------------------------

fn clock_res_get(
    caller: &mut Caller<'_>,
    state: &Mutex<WasiState>,
    args: &[Value],
) -> WasiResult<()> {
    let clock_id = ClockId::from_raw(arg_u32(args, 0)?).ok_or(Errno::Inval)?;
    let out_ptr = arg_u32(args, 1)?;
    let mem = get_memory(state)?;
    let res = lock_state(state)?.clock.resolution_ns(clock_id);
    write_u64(caller.store(), mem, out_ptr, res)
}

fn clock_time_get(
    caller: &mut Caller<'_>,
    state: &Mutex<WasiState>,
    args: &[Value],
) -> WasiResult<()> {
    let clock_id = ClockId::from_raw(arg_u32(args, 0)?).ok_or(Errno::Inval)?;
    let _precision = arg_u64(args, 1)?;
    let out_ptr = arg_u32(args, 2)?;
    let mem = get_memory(state)?;
    let now = lock_state(state)?.clock.now_ns(clock_id);
    write_u64(caller.store(), mem, out_ptr, now)
}

fn random_get(caller: &mut Caller<'_>, state: &Mutex<WasiState>, args: &[Value]) -> WasiResult<()> {
    let buf_ptr = arg_u32(args, 0)?;
    let buf_len = arg_u32(args, 1)?;
    let mem = get_memory(state)?;
    check_mem_range(caller.store(), mem, buf_ptr, buf_len)?;
    if buf_len == 0 {
        return Ok(());
    }

    let mut remaining = buf_len as usize;
    let mut offset = buf_ptr;
    let mut chunk = vec![0u8; remaining.min(IO_CHUNK_BYTES)];
    while remaining > 0 {
        let step = remaining.min(chunk.len());
        {
            let mut guard = lock_state(state)?;
            guard.random.fill_bytes(&mut chunk[..step])?;
        }
        write_mem(caller.store(), mem, offset, &chunk[..step])?;
        offset = offset.wrapping_add(step as u32);
        remaining -= step;
    }
    Ok(())
}

fn sched_yield(
    caller: &mut Caller<'_>,
    _state: &Mutex<WasiState>,
    _args: &[Value],
) -> WasiResult<()> {
    if caller.store().cancellation_token().is_cancelled() {
        return Err(WasiError::Runtime(Error::new(
            ErrorKind::ResourceLimit,
            "execution cancelled",
        )));
    }
    thread::yield_now();
    Ok(())
}

// -----------------------------------------------------------------------------
// File descriptor I/O & metadata
// -----------------------------------------------------------------------------

fn fd_read(caller: &mut Caller<'_>, state: &Mutex<WasiState>, args: &[Value]) -> WasiResult<()> {
    let fd = arg_u32(args, 0)?;
    let iovs_ptr = arg_u32(args, 1)?;
    let iovs_len = arg_u32(args, 2)?;
    let nread_ptr = arg_u32(args, 3)?;

    let mem = get_memory(state)?;
    let iovs = read_iovecs(caller.store(), mem, iovs_ptr, iovs_len)?;
    for &(ptr, len) in &iovs {
        check_mem_range(caller.store(), mem, ptr, len)?;
    }

    let mut total_read = 0u32;
    let mut guard = lock_state(state)?;
    let entry = guard.fds.get_mut(&fd).ok_or(Errno::Badf)?;
    entry.require_right(rights::FD_READ)?;

    'iov: for (ptr, len) in iovs {
        let mut remaining = len as usize;
        let mut cursor = ptr;
        while remaining > 0 {
            let step = remaining.min(IO_CHUNK_BYTES);
            let mut buf = vec![0u8; step];
            let n = match entry {
                FdEntry::Stdin { stream, .. } => stream.read_bytes(&mut buf)?,
                FdEntry::File(f) => f.file.read(&mut buf).map_err(io_err_to_errno)?,
                FdEntry::Dir(_) => return Err(Errno::IsDir.into()),
                FdEntry::Stdout { .. } => return Err(Errno::NotCapable.into()),
            };
            if n > 0 {
                write_mem(caller.store(), mem, cursor, &buf[..n])?;
                total_read = total_read.saturating_add(n as u32);
                cursor = cursor.wrapping_add(n as u32);
                remaining -= n;
            }
            if n < step {
                break 'iov;
            }
        }
    }
    drop(guard);
    write_u32(caller.store(), mem, nread_ptr, total_read)
}

fn fd_write(caller: &mut Caller<'_>, state: &Mutex<WasiState>, args: &[Value]) -> WasiResult<()> {
    let fd = arg_u32(args, 0)?;
    let iovs_ptr = arg_u32(args, 1)?;
    let iovs_len = arg_u32(args, 2)?;
    let nwritten_ptr = arg_u32(args, 3)?;

    let mem = get_memory(state)?;
    let iovs = read_iovecs(caller.store(), mem, iovs_ptr, iovs_len)?;
    for &(ptr, len) in &iovs {
        check_mem_range(caller.store(), mem, ptr, len)?;
    }

    let mut total_written = 0u32;
    let mut guard = lock_state(state)?;
    let entry = guard.fds.get_mut(&fd).ok_or(Errno::Badf)?;
    entry.require_right(rights::FD_WRITE)?;

    if let FdEntry::File(f) = entry
        && (f.flags & fdflags::APPEND) != 0
    {
        if f.append_file.is_none() {
            f.append_file = Some(open_append_handle(&f.path, &f.root_canonical, &f.file)?);
        }
        let append_file = f.append_file.as_mut().expect("append handle initialized");
        let mut wrote_any = false;
        let mut pending = Vec::new();

        'iov: for (ptr, len) in iovs {
            let mut remaining = len as usize;
            let mut cursor = ptr;
            while remaining > 0 {
                if pending.len() >= IO_CHUNK_BYTES {
                    let n = append_file.write(&pending).map_err(io_err_to_errno)?;
                    wrote_any |= n > 0;
                    total_written = total_written.saturating_add(n as u32);
                    if n < pending.len() {
                        pending.clear();
                        break 'iov;
                    }
                    pending.clear();
                }
                let step = remaining.min(IO_CHUNK_BYTES - pending.len());
                let data = read_mem(caller.store(), mem, cursor, step)?;
                pending.extend_from_slice(&data);
                cursor = cursor.wrapping_add(step as u32);
                remaining -= step;
            }
        }
        if !pending.is_empty() {
            let n = append_file.write(&pending).map_err(io_err_to_errno)?;
            wrote_any |= n > 0;
            total_written = total_written.saturating_add(n as u32);
        }
        if wrote_any && let Ok(pos) = append_file.stream_position() {
            let _ = f.file.seek(SeekFrom::Start(pos));
        }
        if (f.flags & fdflags::SYNC) != 0 {
            append_file.sync_all().map_err(io_err_to_errno)?;
        } else if (f.flags & fdflags::DSYNC) != 0 {
            append_file.sync_data().map_err(io_err_to_errno)?;
        }
    } else {
        'iov: for (ptr, len) in iovs {
            let mut remaining = len as usize;
            let mut cursor = ptr;
            while remaining > 0 {
                let step = remaining.min(IO_CHUNK_BYTES);
                let data = read_mem(caller.store(), mem, cursor, step)?;
                let n = match entry {
                    FdEntry::Stdout { stream, .. } => stream.write_bytes(&data)?,
                    FdEntry::File(f) => f.file.write(&data).map_err(io_err_to_errno)?,
                    FdEntry::Dir(_) => return Err(Errno::IsDir.into()),
                    FdEntry::Stdin { .. } => return Err(Errno::NotCapable.into()),
                };
                total_written = total_written.saturating_add(n as u32);
                cursor = cursor.wrapping_add(n as u32);
                remaining -= n;
                if n < step {
                    break 'iov;
                }
            }
        }

        if let FdEntry::File(f) = entry {
            if (f.flags & fdflags::SYNC) != 0 {
                f.file.sync_all().map_err(io_err_to_errno)?;
            } else if (f.flags & fdflags::DSYNC) != 0 {
                f.file.sync_data().map_err(io_err_to_errno)?;
            }
        }
    }

    drop(guard);
    write_u32(caller.store(), mem, nwritten_ptr, total_written)
}

fn fd_pread(caller: &mut Caller<'_>, state: &Mutex<WasiState>, args: &[Value]) -> WasiResult<()> {
    let fd = arg_u32(args, 0)?;
    let iovs_ptr = arg_u32(args, 1)?;
    let iovs_len = arg_u32(args, 2)?;
    let mut file_offset = arg_u64(args, 3)?;
    let nread_ptr = arg_u32(args, 4)?;

    let mem = get_memory(state)?;
    let iovs = read_iovecs(caller.store(), mem, iovs_ptr, iovs_len)?;
    for &(ptr, len) in &iovs {
        check_mem_range(caller.store(), mem, ptr, len)?;
    }

    let mut total_read = 0u32;
    let mut guard = lock_state(state)?;
    let entry = guard.fds.get_mut(&fd).ok_or(Errno::Badf)?;
    let f = match entry {
        FdEntry::File(f) => {
            if (f.rights_base & (rights::FD_READ | rights::FD_SEEK))
                != (rights::FD_READ | rights::FD_SEEK)
            {
                return Err(Errno::NotCapable.into());
            }
            f
        }
        FdEntry::Stdin { .. } | FdEntry::Stdout { .. } => return Err(Errno::SPipe.into()),
        FdEntry::Dir(_) => return Err(Errno::IsDir.into()),
    };

    'iov: for (ptr, len) in iovs {
        let mut remaining = len as usize;
        let mut cursor = ptr;
        while remaining > 0 {
            let step = remaining.min(IO_CHUNK_BYTES);
            let mut buf = vec![0u8; step];
            let n = file_pread(&mut f.file, &mut buf, file_offset)?;
            if n > 0 {
                write_mem(caller.store(), mem, cursor, &buf[..n])?;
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

    drop(guard);
    write_u32(caller.store(), mem, nread_ptr, total_read)
}

fn fd_pwrite(caller: &mut Caller<'_>, state: &Mutex<WasiState>, args: &[Value]) -> WasiResult<()> {
    let fd = arg_u32(args, 0)?;
    let iovs_ptr = arg_u32(args, 1)?;
    let iovs_len = arg_u32(args, 2)?;
    let mut file_offset = arg_u64(args, 3)?;
    let nwritten_ptr = arg_u32(args, 4)?;

    let mem = get_memory(state)?;
    let iovs = read_iovecs(caller.store(), mem, iovs_ptr, iovs_len)?;
    for &(ptr, len) in &iovs {
        check_mem_range(caller.store(), mem, ptr, len)?;
    }

    let mut total_written = 0u32;
    let mut guard = lock_state(state)?;
    let entry = guard.fds.get_mut(&fd).ok_or(Errno::Badf)?;
    let f = match entry {
        FdEntry::File(f) => {
            if (f.rights_base & (rights::FD_WRITE | rights::FD_SEEK))
                != (rights::FD_WRITE | rights::FD_SEEK)
            {
                return Err(Errno::NotCapable.into());
            }
            f
        }
        FdEntry::Stdin { .. } | FdEntry::Stdout { .. } => return Err(Errno::SPipe.into()),
        FdEntry::Dir(_) => return Err(Errno::IsDir.into()),
    };

    'iov: for (ptr, len) in iovs {
        let mut remaining = len as usize;
        let mut cursor = ptr;
        while remaining > 0 {
            let step = remaining.min(IO_CHUNK_BYTES);
            let data = read_mem(caller.store(), mem, cursor, step)?;
            let n = file_pwrite(&mut f.file, &data, file_offset)?;
            total_written = total_written.saturating_add(n as u32);
            cursor = cursor.wrapping_add(n as u32);
            file_offset = file_offset.checked_add(n as u64).ok_or(Errno::Overflow)?;
            remaining -= n;
            if n < step {
                break 'iov;
            }
        }
    }

    drop(guard);
    write_u32(caller.store(), mem, nwritten_ptr, total_written)
}

fn fd_seek(caller: &mut Caller<'_>, state: &Mutex<WasiState>, args: &[Value]) -> WasiResult<()> {
    let fd = arg_u32(args, 0)?;
    let offset = arg_i64(args, 1)?;
    let whence_raw = arg_u32(args, 2)?;
    let newoffset_ptr = arg_u32(args, 3)?;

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

    let mem = get_memory(state)?;
    let new_pos = {
        let mut guard = lock_state(state)?;
        let entry = guard.fds.get_mut(&fd).ok_or(Errno::Badf)?;
        match entry {
            FdEntry::File(f) => {
                if (f.rights_base & rights::FD_SEEK) == 0 {
                    return Err(Errno::NotCapable.into());
                }
                f.file.seek(seek_from).map_err(io_err_to_errno)?
            }
            FdEntry::Stdin { .. } | FdEntry::Stdout { .. } => return Err(Errno::SPipe.into()),
            FdEntry::Dir(_) => return Err(Errno::NotCapable.into()),
        }
    };
    write_u64(caller.store(), mem, newoffset_ptr, new_pos)
}

fn fd_tell(caller: &mut Caller<'_>, state: &Mutex<WasiState>, args: &[Value]) -> WasiResult<()> {
    let fd = arg_u32(args, 0)?;
    let offset_ptr = arg_u32(args, 1)?;
    let mem = get_memory(state)?;
    let pos = {
        let mut guard = lock_state(state)?;
        let entry = guard.fds.get_mut(&fd).ok_or(Errno::Badf)?;
        match entry {
            FdEntry::File(f) => {
                if (f.rights_base & rights::FD_TELL) == 0 {
                    return Err(Errno::NotCapable.into());
                }
                f.file.stream_position().map_err(io_err_to_errno)?
            }
            FdEntry::Stdin { .. } | FdEntry::Stdout { .. } => return Err(Errno::SPipe.into()),
            FdEntry::Dir(_) => return Err(Errno::NotCapable.into()),
        }
    };
    write_u64(caller.store(), mem, offset_ptr, pos)
}

fn fd_close(_caller: &mut Caller<'_>, state: &Mutex<WasiState>, args: &[Value]) -> WasiResult<()> {
    let fd = arg_u32(args, 0)?;
    let mut guard = lock_state(state)?;
    guard.fds.remove(&fd).ok_or(Errno::Badf)?;
    Ok(())
}

fn fd_fdstat_get(
    caller: &mut Caller<'_>,
    state: &Mutex<WasiState>,
    args: &[Value],
) -> WasiResult<()> {
    let fd = arg_u32(args, 0)?;
    let stat_ptr = arg_u32(args, 1)?;
    let mem = get_memory(state)?;
    let buf = {
        let guard = lock_state(state)?;
        let entry = guard.fds.get(&fd).ok_or(Errno::Badf)?;
        let mut b = [0u8; 24];
        b[0] = entry.filetype() as u8;
        b[2..4].copy_from_slice(&entry.flags().to_le_bytes());
        b[8..16].copy_from_slice(&entry.rights_base().to_le_bytes());
        b[16..24].copy_from_slice(&entry.rights_inheriting().to_le_bytes());
        b
    };
    write_mem(caller.store(), mem, stat_ptr, &buf)
}

fn fd_fdstat_set_flags(
    _caller: &mut Caller<'_>,
    state: &Mutex<WasiState>,
    args: &[Value],
) -> WasiResult<()> {
    let fd = arg_u32(args, 0)?;
    let raw_flags = arg_u32(args, 1)?;
    let flags = u16::try_from(raw_flags).map_err(|_| Errno::Inval)?;
    if (flags & !fdflags::ALL) != 0 {
        return Err(Errno::Inval.into());
    }
    let mut guard = lock_state(state)?;
    let entry = guard.fds.get_mut(&fd).ok_or(Errno::Badf)?;
    if matches!(entry, FdEntry::Dir(_)) {
        return Err(Errno::IsDir.into());
    }
    entry.require_right(rights::FD_FDSTAT_SET_FLAGS)?;
    if let FdEntry::File(f) = entry
        && (flags & fdflags::APPEND) != 0
        && (f.rights_base & rights::FD_WRITE) != 0
        && f.append_file.is_none()
    {
        f.append_file = Some(open_append_handle(&f.path, &f.root_canonical, &f.file)?);
    }
    entry.set_flags(flags);
    Ok(())
}

fn fd_fdstat_set_rights(
    _caller: &mut Caller<'_>,
    state: &Mutex<WasiState>,
    args: &[Value],
) -> WasiResult<()> {
    let fd = arg_u32(args, 0)?;
    let new_base = arg_u64(args, 1)?;
    let new_inh = arg_u64(args, 2)?;
    let mut guard = lock_state(state)?;
    let entry = guard.fds.get_mut(&fd).ok_or(Errno::Badf)?;
    entry.narrow_rights(new_base, new_inh)?;
    Ok(())
}

fn fd_filestat_get(
    caller: &mut Caller<'_>,
    state: &Mutex<WasiState>,
    args: &[Value],
) -> WasiResult<()> {
    let fd = arg_u32(args, 0)?;
    let buf_ptr = arg_u32(args, 1)?;
    let mem = get_memory(state)?;
    let stat = {
        let guard = lock_state(state)?;
        let entry = guard.fds.get(&fd).ok_or(Errno::Badf)?;
        entry.require_right(rights::FD_FILESTAT_GET)?;
        match entry {
            FdEntry::Stdin { .. } | FdEntry::Stdout { .. } => FileStat {
                filetype: FileType::CharacterDevice as u8,
                nlink: 1,
                ..FileStat::default()
            },
            FdEntry::Dir(d) => {
                let meta = fs::metadata(&d.path).map_err(io_err_to_errno)?;
                metadata_to_filestat(&meta, Some(&d.path))
            }
            FdEntry::File(f) => {
                let meta = f.file.metadata().map_err(io_err_to_errno)?;
                metadata_to_filestat(&meta, Some(&f.path))
            }
        }
    };
    write_mem(caller.store(), mem, buf_ptr, &stat.to_le_bytes())
}

fn fd_filestat_set_size(
    _caller: &mut Caller<'_>,
    state: &Mutex<WasiState>,
    args: &[Value],
) -> WasiResult<()> {
    let fd = arg_u32(args, 0)?;
    let size = arg_u64(args, 1)?;
    let mut guard = lock_state(state)?;
    let entry = guard.fds.get_mut(&fd).ok_or(Errno::Badf)?;
    entry.require_right(rights::FD_FILESTAT_SET_SIZE)?;
    match entry {
        FdEntry::File(f) => {
            f.file.set_len(size).map_err(io_err_to_errno)?;
            Ok(())
        }
        FdEntry::Dir(_) => Err(Errno::IsDir.into()),
        FdEntry::Stdin { .. } | FdEntry::Stdout { .. } => Err(Errno::Inval.into()),
    }
}

fn fd_filestat_set_times(
    _caller: &mut Caller<'_>,
    state: &Mutex<WasiState>,
    args: &[Value],
) -> WasiResult<()> {
    let fd = arg_u32(args, 0)?;
    let atim = arg_u64(args, 1)?;
    let mtim = arg_u64(args, 2)?;
    let raw_flags = arg_u32(args, 3)?;
    let flags = u16::try_from(raw_flags).map_err(|_| Errno::Inval)?;
    let guard = lock_state(state)?;
    let now_ns = guard.clock.peek_ns(ClockId::Realtime);
    let entry = guard.fds.get(&fd).ok_or(Errno::Badf)?;
    entry.require_right(rights::FD_FILESTAT_SET_TIMES)?;
    match entry {
        FdEntry::File(f) => {
            apply_file_times(&f.file, atim, mtim, flags, now_ns)?;
            Ok(())
        }
        FdEntry::Dir(_) => Err(Errno::NotSup.into()),
        FdEntry::Stdin { .. } | FdEntry::Stdout { .. } => Err(Errno::Inval.into()),
    }
}

fn fd_prestat_get(
    caller: &mut Caller<'_>,
    state: &Mutex<WasiState>,
    args: &[Value],
) -> WasiResult<()> {
    let fd = arg_u32(args, 0)?;
    let buf_ptr = arg_u32(args, 1)?;
    let mem = get_memory(state)?;
    let name_len = {
        let guard = lock_state(state)?;
        match guard.fds.get(&fd) {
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
    write_mem(caller.store(), mem, buf_ptr, &buf)
}

fn fd_prestat_dir_name(
    caller: &mut Caller<'_>,
    state: &Mutex<WasiState>,
    args: &[Value],
) -> WasiResult<()> {
    let fd = arg_u32(args, 0)?;
    let path_ptr = arg_u32(args, 1)?;
    let path_len = arg_u32(args, 2)?;
    let mem = get_memory(state)?;
    let name = {
        let guard = lock_state(state)?;
        match guard.fds.get(&fd) {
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
    write_mem(caller.store(), mem, path_ptr, name.as_bytes())
}

fn fd_readdir(caller: &mut Caller<'_>, state: &Mutex<WasiState>, args: &[Value]) -> WasiResult<()> {
    let fd = arg_u32(args, 0)?;
    let buf_ptr = arg_u32(args, 1)?;
    let buf_len = arg_u32(args, 2)?;
    let cookie = arg_u64(args, 3)?;
    let bufused_ptr = arg_u32(args, 4)?;

    let mem = get_memory(state)?;
    check_mem_range(caller.store(), mem, buf_ptr, buf_len)?;

    let dir_path = {
        let guard = lock_state(state)?;
        let entry = guard.fds.get(&fd).ok_or(Errno::Badf)?;
        match entry {
            FdEntry::Dir(d) => {
                if (d.rights_base & rights::FD_READDIR) == 0 {
                    return Err(Errno::NotCapable.into());
                }
                d.path.clone()
            }
            _ => return Err(Errno::NotDir.into()),
        }
    };

    let entries = collect_dir_entries(&dir_path)?;
    let cap = buf_len as usize;
    let mut out = Vec::new();
    let start_idx = usize::try_from(cookie).unwrap_or(usize::MAX);

    for (idx, item) in entries.iter().enumerate().skip(start_idx) {
        if out.len() >= cap {
            break;
        }
        let d_next = (idx as u64).saturating_add(1);
        let namlen = u32::try_from(item.name.len()).map_err(|_| Errno::Overflow)?;
        let mut header = [0u8; 24];
        header[0..8].copy_from_slice(&d_next.to_le_bytes());
        header[8..16].copy_from_slice(&item.ino.to_le_bytes());
        header[16..20].copy_from_slice(&namlen.to_le_bytes());
        header[20] = item.filetype as u8;

        let rem_hdr = cap - out.len();
        let take_hdr = rem_hdr.min(header.len());
        out.extend_from_slice(&header[..take_hdr]);
        if out.len() >= cap {
            break;
        }
        let rem_name = cap - out.len();
        let take_name = rem_name.min(item.name.len());
        out.extend_from_slice(&item.name[..take_name]);
    }

    let used = u32::try_from(out.len()).map_err(|_| Errno::Overflow)?;
    write_mem(caller.store(), mem, buf_ptr, &out)?;
    write_u32(caller.store(), mem, bufused_ptr, used)
}

fn fd_renumber(
    _caller: &mut Caller<'_>,
    state: &Mutex<WasiState>,
    args: &[Value],
) -> WasiResult<()> {
    let from = arg_u32(args, 0)?;
    let to = arg_u32(args, 1)?;
    let mut guard = lock_state(state)?;
    if !guard.fds.contains_key(&from) {
        return Err(Errno::Badf.into());
    }
    if from == to {
        return Ok(());
    }
    if let Some(entry) = guard.fds.remove(&from) {
        guard.fds.insert(to, entry);
    }
    Ok(())
}

fn fd_sync(_caller: &mut Caller<'_>, state: &Mutex<WasiState>, args: &[Value]) -> WasiResult<()> {
    let fd = arg_u32(args, 0)?;
    let guard = lock_state(state)?;
    let entry = guard.fds.get(&fd).ok_or(Errno::Badf)?;
    entry.require_right(rights::FD_SYNC)?;
    match entry {
        FdEntry::File(f) => f.file.sync_all().map_err(io_err_to_errno)?,
        FdEntry::Dir(_) => {}
        FdEntry::Stdin { .. } | FdEntry::Stdout { .. } => return Err(Errno::Inval.into()),
    }
    Ok(())
}

fn fd_datasync(
    _caller: &mut Caller<'_>,
    state: &Mutex<WasiState>,
    args: &[Value],
) -> WasiResult<()> {
    let fd = arg_u32(args, 0)?;
    let guard = lock_state(state)?;
    let entry = guard.fds.get(&fd).ok_or(Errno::Badf)?;
    entry.require_right(rights::FD_DATASYNC)?;
    match entry {
        FdEntry::File(f) => f.file.sync_data().map_err(io_err_to_errno)?,
        FdEntry::Dir(_) => {}
        FdEntry::Stdin { .. } | FdEntry::Stdout { .. } => return Err(Errno::Inval.into()),
    }
    Ok(())
}

fn fd_advise(_caller: &mut Caller<'_>, state: &Mutex<WasiState>, args: &[Value]) -> WasiResult<()> {
    let fd = arg_u32(args, 0)?;
    let _offset = arg_u64(args, 1)?;
    let _len = arg_u64(args, 2)?;
    let advice = arg_u32(args, 3)?;
    if advice > 5 {
        return Err(Errno::Inval.into());
    }
    let guard = lock_state(state)?;
    let entry = guard.fds.get(&fd).ok_or(Errno::Badf)?;
    entry.require_right(rights::FD_ADVISE)?;
    match entry {
        FdEntry::File(_) => Ok(()),
        FdEntry::Dir(_) => Err(Errno::Badf.into()),
        FdEntry::Stdin { .. } | FdEntry::Stdout { .. } => Err(Errno::SPipe.into()),
    }
}

fn fd_allocate(
    _caller: &mut Caller<'_>,
    state: &Mutex<WasiState>,
    args: &[Value],
) -> WasiResult<()> {
    let fd = arg_u32(args, 0)?;
    let offset = arg_u64(args, 1)?;
    let len = arg_u64(args, 2)?;
    let end = offset.checked_add(len).ok_or(Errno::FBig)?;
    let guard = lock_state(state)?;
    let entry = guard.fds.get(&fd).ok_or(Errno::Badf)?;
    entry.require_right(rights::FD_ALLOCATE)?;
    match entry {
        FdEntry::File(f) => {
            let cur = f.file.metadata().map_err(io_err_to_errno)?.len();
            if end > cur {
                f.file.set_len(end).map_err(io_err_to_errno)?;
            }
            Ok(())
        }
        FdEntry::Dir(_) => Err(Errno::IsDir.into()),
        FdEntry::Stdin { .. } | FdEntry::Stdout { .. } => Err(Errno::Inval.into()),
    }
}

// -----------------------------------------------------------------------------
// Sandboxed path operations
// -----------------------------------------------------------------------------

fn get_dir_snapshot(
    state: &WasiState,
    fd: u32,
    required_right: u64,
    require_mutate: bool,
) -> Result<
    (
        std::path::PathBuf,
        std::path::PathBuf,
        DirPerms,
        FilePerms,
        u64,
    ),
    Errno,
> {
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
    Ok((
        dir.root_canonical.clone(),
        dir.path.clone(),
        dir.dir_perms,
        dir.file_perms,
        dir.rights_inheriting,
    ))
}

fn path_open(caller: &mut Caller<'_>, state: &Mutex<WasiState>, args: &[Value]) -> WasiResult<()> {
    let dir_fd = arg_u32(args, 0)?;
    let dirflags = arg_u32(args, 1)?;
    let path_ptr = arg_u32(args, 2)?;
    let path_len = arg_u32(args, 3)?;
    let raw_oflags = arg_u32(args, 4)?;
    let fs_rights_base = arg_u64(args, 5)?;
    let fs_rights_inheriting = arg_u64(args, 6)?;
    let raw_fdflags = arg_u32(args, 7)?;
    let opened_fd_ptr = arg_u32(args, 8)?;

    let oflags = u16::try_from(raw_oflags).map_err(|_| Errno::Inval)?;
    let fdflags = u16::try_from(raw_fdflags).map_err(|_| Errno::Inval)?;
    if (fdflags & !fdflags::ALL) != 0 {
        return Err(Errno::Inval.into());
    }

    let mem = get_memory(state)?;
    let guest_path = read_guest_path(caller.store(), mem, path_ptr, path_len)?;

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

    let (root_canon, base_canon, dir_perms, file_perms, dir_inheriting) = {
        let guard = lock_state(state)?;
        let snapshot = get_dir_snapshot(&guard, dir_fd, rights::PATH_OPEN, false)?;
        let Some(FdEntry::Dir(dir)) = guard.fds.get(&dir_fd) else {
            return Err(Errno::NotDir.into());
        };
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
        snapshot
    };

    let resolved = resolve_sandboxed_path(
        &root_canon,
        &base_canon,
        &guest_path,
        follow_symlinks,
        want_creat,
    )?;

    if resolved.is_existing_symlink {
        if symlink_escapes_root(&root_canon, &resolved.path) {
            return Err(Errno::NotCapable.into());
        }
        if want_creat && want_excl {
            return Err(Errno::Exist.into());
        }
        return Err(Errno::Loop.into());
    }

    let existing_meta = fs::symlink_metadata(&resolved.path).ok();
    if let Some(meta) = &existing_meta
        && meta.file_type().is_symlink()
    {
        if symlink_escapes_root(&root_canon, &resolved.path) {
            return Err(Errno::NotCapable.into());
        }
        return Err(Errno::Loop.into());
    }
    if let Some(meta) = &existing_meta
        && meta.is_dir()
    {
        if want_creat && want_excl {
            return Err(Errno::Exist.into());
        }
        if want_trunc || (want_write && !want_dir) {
            return Err(Errno::IsDir.into());
        }
        let canon = fs::canonicalize(&resolved.path).map_err(io_err_to_errno)?;
        if !canon.starts_with(&root_canon) {
            return Err(Errno::NotCapable.into());
        }
        let eff_base = fs_rights_base & dir_inheriting & rights::dir_base_rights(dir_perms);
        let eff_inh = fs_rights_inheriting & dir_inheriting;
        let new_fd = lock_state(state)?.allocate_fd(FdEntry::Dir(DirEntry {
            root_canonical: canon.clone(),
            path: canon,
            preopen_name: None,
            dir_perms,
            file_perms,
            rights_base: eff_base,
            rights_inheriting: eff_inh,
            flags: fdflags,
        }))?;
        return write_u32(caller.store(), mem, opened_fd_ptr, new_fd);
    }

    if want_dir {
        return Err(if existing_meta.is_some() {
            Errno::NotDir
        } else {
            Errno::NoEnt
        }
        .into());
    }

    let open_write = want_write || want_creat || want_trunc;
    let open_read = want_read || !open_write;

    let (file, canon) = open_sandboxed_file(
        &resolved.path,
        &root_canon,
        open_read,
        open_write,
        want_creat,
        want_excl,
        want_trunc,
    )?;

    let eff_base = fs_rights_base & dir_inheriting & rights::file_base_rights(file_perms);
    let eff_inh = fs_rights_inheriting & dir_inheriting;
    let append_file = if (fdflags & fdflags::APPEND) != 0 && (eff_base & rights::FD_WRITE) != 0 {
        Some(open_append_handle(&canon, &root_canon, &file)?)
    } else {
        None
    };

    let new_fd = lock_state(state)?.allocate_fd(FdEntry::File(FileEntry {
        file,
        append_file,
        root_canonical: root_canon,
        path: canon,
        rights_base: eff_base,
        rights_inheriting: eff_inh,
        flags: fdflags,
    }))?;
    write_u32(caller.store(), mem, opened_fd_ptr, new_fd)
}

fn path_filestat_get(
    caller: &mut Caller<'_>,
    state: &Mutex<WasiState>,
    args: &[Value],
) -> WasiResult<()> {
    let fd = arg_u32(args, 0)?;
    let flags = arg_u32(args, 1)?;
    let path_ptr = arg_u32(args, 2)?;
    let path_len = arg_u32(args, 3)?;
    let buf_ptr = arg_u32(args, 4)?;

    let mem = get_memory(state)?;
    let guest_path = read_guest_path(caller.store(), mem, path_ptr, path_len)?;
    let follow = (flags & lookupflags::SYMLINK_FOLLOW) != 0;

    let (root_canon, base_canon, _, _, _) = {
        let guard = lock_state(state)?;
        get_dir_snapshot(&guard, fd, rights::PATH_FILESTAT_GET, false)?
    };
    let resolved = resolve_sandboxed_path(&root_canon, &base_canon, &guest_path, follow, false)?;
    let meta = if follow {
        fs::metadata(&resolved.path)
    } else {
        fs::symlink_metadata(&resolved.path)
    }
    .map_err(io_err_to_errno)?;
    let stat = metadata_to_filestat(&meta, Some(&resolved.path));
    write_mem(caller.store(), mem, buf_ptr, &stat.to_le_bytes())
}

fn path_filestat_set_times(
    caller: &mut Caller<'_>,
    state: &Mutex<WasiState>,
    args: &[Value],
) -> WasiResult<()> {
    let fd = arg_u32(args, 0)?;
    let lookup_flags = arg_u32(args, 1)?;
    let path_ptr = arg_u32(args, 2)?;
    let path_len = arg_u32(args, 3)?;
    let atim = arg_u64(args, 4)?;
    let mtim = arg_u64(args, 5)?;
    let raw_fst_flags = arg_u32(args, 6)?;
    let fst_flags = u16::try_from(raw_fst_flags).map_err(|_| Errno::Inval)?;

    let mem = get_memory(state)?;
    let guest_path = read_guest_path(caller.store(), mem, path_ptr, path_len)?;
    let follow = (lookup_flags & lookupflags::SYMLINK_FOLLOW) != 0;

    let (root_canon, base_canon, now_ns) = {
        let guard = lock_state(state)?;
        let (r, b, _, _, _) = get_dir_snapshot(&guard, fd, rights::PATH_FILESTAT_SET_TIMES, true)?;
        (r, b, guard.clock.peek_ns(ClockId::Realtime))
    };
    let resolved = resolve_sandboxed_path(&root_canon, &base_canon, &guest_path, follow, false)?;
    if resolved.is_existing_symlink {
        return Err(Errno::NotSup.into());
    }
    let meta = fs::symlink_metadata(&resolved.path).map_err(io_err_to_errno)?;
    if meta.file_type().is_symlink() {
        return Err(if follow { Errno::Loop } else { Errno::NotSup }.into());
    }
    if meta.is_dir() {
        return Err(Errno::NotSup.into());
    }

    let mut opts = OpenOptions::new();
    opts.write(true);
    apply_no_follow(&mut opts);
    let file = opts.open(&resolved.path).map_err(io_err_to_errno)?;
    verify_opened_file_within_root(&file, &resolved.path, &root_canon)?;
    apply_file_times(&file, atim, mtim, fst_flags, now_ns)?;
    Ok(())
}

fn path_create_directory(
    caller: &mut Caller<'_>,
    state: &Mutex<WasiState>,
    args: &[Value],
) -> WasiResult<()> {
    let fd = arg_u32(args, 0)?;
    let path_ptr = arg_u32(args, 1)?;
    let path_len = arg_u32(args, 2)?;

    let mem = get_memory(state)?;
    let guest_path = read_guest_path(caller.store(), mem, path_ptr, path_len)?;
    let (root_canon, base_canon, _, _, _) = {
        let guard = lock_state(state)?;
        get_dir_snapshot(&guard, fd, rights::PATH_CREATE_DIRECTORY, true)?
    };
    let resolved = resolve_sandboxed_path(&root_canon, &base_canon, &guest_path, false, true)?;
    if resolved.path == root_canon || resolved.is_existing_symlink {
        return Err(Errno::Exist.into());
    }
    fs::create_dir(&resolved.path).map_err(io_err_to_errno)?;
    Ok(())
}

fn path_remove_directory(
    caller: &mut Caller<'_>,
    state: &Mutex<WasiState>,
    args: &[Value],
) -> WasiResult<()> {
    let fd = arg_u32(args, 0)?;
    let path_ptr = arg_u32(args, 1)?;
    let path_len = arg_u32(args, 2)?;

    let mem = get_memory(state)?;
    let guest_path = read_guest_path(caller.store(), mem, path_ptr, path_len)?;
    let (root_canon, base_canon, _, _, _) = {
        let guard = lock_state(state)?;
        get_dir_snapshot(&guard, fd, rights::PATH_REMOVE_DIRECTORY, true)?
    };
    let resolved = resolve_sandboxed_path(&root_canon, &base_canon, &guest_path, false, false)?;
    if resolved.path == root_canon {
        return Err(Errno::Busy.into());
    }
    let meta = fs::symlink_metadata(&resolved.path).map_err(io_err_to_errno)?;
    if !meta.is_dir() {
        return Err(Errno::NotDir.into());
    }
    fs::remove_dir(&resolved.path).map_err(io_err_to_errno)?;
    Ok(())
}

fn path_unlink_file(
    caller: &mut Caller<'_>,
    state: &Mutex<WasiState>,
    args: &[Value],
) -> WasiResult<()> {
    let fd = arg_u32(args, 0)?;
    let path_ptr = arg_u32(args, 1)?;
    let path_len = arg_u32(args, 2)?;

    let mem = get_memory(state)?;
    let guest_path = read_guest_path(caller.store(), mem, path_ptr, path_len)?;
    let (root_canon, base_canon, _, _, _) = {
        let guard = lock_state(state)?;
        get_dir_snapshot(&guard, fd, rights::PATH_UNLINK_FILE, true)?
    };
    let resolved = resolve_sandboxed_path(&root_canon, &base_canon, &guest_path, false, false)?;
    if resolved.path == root_canon {
        return Err(Errno::IsDir.into());
    }
    let meta = fs::symlink_metadata(&resolved.path).map_err(io_err_to_errno)?;
    if meta.is_dir() {
        return Err(Errno::IsDir.into());
    }
    fs::remove_file(&resolved.path).map_err(io_err_to_errno)?;
    Ok(())
}

fn path_rename(
    caller: &mut Caller<'_>,
    state: &Mutex<WasiState>,
    args: &[Value],
) -> WasiResult<()> {
    let old_fd = arg_u32(args, 0)?;
    let old_ptr = arg_u32(args, 1)?;
    let old_len = arg_u32(args, 2)?;
    let new_fd = arg_u32(args, 3)?;
    let new_ptr = arg_u32(args, 4)?;
    let new_len = arg_u32(args, 5)?;

    let mem = get_memory(state)?;
    let old_path = read_guest_path(caller.store(), mem, old_ptr, old_len)?;
    let new_path = read_guest_path(caller.store(), mem, new_ptr, new_len)?;

    let ((old_root, old_base, _, _, _), (new_root, new_base, _, _, _)) = {
        let guard = lock_state(state)?;
        (
            get_dir_snapshot(&guard, old_fd, rights::PATH_RENAME_SOURCE, true)?,
            get_dir_snapshot(&guard, new_fd, rights::PATH_RENAME_TARGET, true)?,
        )
    };

    let old_resolved = resolve_sandboxed_path(&old_root, &old_base, &old_path, false, false)?;
    let new_resolved = resolve_sandboxed_path(&new_root, &new_base, &new_path, false, true)?;
    if old_resolved.path == old_root || new_resolved.path == new_root {
        return Err(Errno::Busy.into());
    }
    fs::rename(&old_resolved.path, &new_resolved.path).map_err(io_err_to_errno)?;
    Ok(())
}

fn path_link(caller: &mut Caller<'_>, state: &Mutex<WasiState>, args: &[Value]) -> WasiResult<()> {
    let old_fd = arg_u32(args, 0)?;
    let old_flags = arg_u32(args, 1)?;
    let old_ptr = arg_u32(args, 2)?;
    let old_len = arg_u32(args, 3)?;
    let new_fd = arg_u32(args, 4)?;
    let new_ptr = arg_u32(args, 5)?;
    let new_len = arg_u32(args, 6)?;

    let mem = get_memory(state)?;
    let old_path = read_guest_path(caller.store(), mem, old_ptr, old_len)?;
    let new_path = read_guest_path(caller.store(), mem, new_ptr, new_len)?;
    let follow = (old_flags & lookupflags::SYMLINK_FOLLOW) != 0;

    let ((old_root, old_base, _, _, _), (new_root, new_base, _, _, _)) = {
        let guard = lock_state(state)?;
        (
            get_dir_snapshot(&guard, old_fd, rights::PATH_LINK_SOURCE, true)?,
            get_dir_snapshot(&guard, new_fd, rights::PATH_LINK_TARGET, true)?,
        )
    };

    let old_resolved = resolve_sandboxed_path(&old_root, &old_base, &old_path, follow, false)?;
    let new_resolved = resolve_sandboxed_path(&new_root, &new_base, &new_path, false, true)?;
    fs::hard_link(&old_resolved.path, &new_resolved.path).map_err(io_err_to_errno)?;
    Ok(())
}

fn path_readlink(
    caller: &mut Caller<'_>,
    state: &Mutex<WasiState>,
    args: &[Value],
) -> WasiResult<()> {
    let fd = arg_u32(args, 0)?;
    let path_ptr = arg_u32(args, 1)?;
    let path_len = arg_u32(args, 2)?;
    let buf_ptr = arg_u32(args, 3)?;
    let buf_len = arg_u32(args, 4)?;
    let bufused_ptr = arg_u32(args, 5)?;

    let mem = get_memory(state)?;
    check_mem_range(caller.store(), mem, buf_ptr, buf_len)?;
    let guest_path = read_guest_path(caller.store(), mem, path_ptr, path_len)?;

    let (root_canon, base_canon, _, _, _) = {
        let guard = lock_state(state)?;
        get_dir_snapshot(&guard, fd, rights::PATH_READLINK, false)?
    };
    let resolved = resolve_sandboxed_path(&root_canon, &base_canon, &guest_path, false, false)?;
    if !resolved.is_existing_symlink {
        return Err(Errno::Inval.into());
    }
    let target = fs::read_link(&resolved.path).map_err(io_err_to_errno)?;
    if target.is_absolute() {
        // Never leak host absolute paths outside the sandbox.
        return Err(Errno::NotCapable.into());
    }
    let target_str = target.to_string_lossy();
    let bytes = target_str.as_bytes();
    let copy_len = bytes.len().min(buf_len as usize);
    write_mem(caller.store(), mem, buf_ptr, &bytes[..copy_len])?;
    write_u32(caller.store(), mem, bufused_ptr, copy_len as u32)
}

fn path_symlink(
    caller: &mut Caller<'_>,
    state: &Mutex<WasiState>,
    args: &[Value],
) -> WasiResult<()> {
    let old_ptr = arg_u32(args, 0)?;
    let old_len = arg_u32(args, 1)?;
    let fd = arg_u32(args, 2)?;
    let new_ptr = arg_u32(args, 3)?;
    let new_len = arg_u32(args, 4)?;

    let mem = get_memory(state)?;
    let old_path = read_guest_path(caller.store(), mem, old_ptr, old_len)?;
    let new_path = read_guest_path(caller.store(), mem, new_ptr, new_len)?;
    if old_path.is_empty() || old_path.starts_with('/') || old_path.starts_with('\\') {
        return Err(Errno::NotCapable.into());
    }

    let (root_canon, base_canon, _, _, _) = {
        let guard = lock_state(state)?;
        get_dir_snapshot(&guard, fd, rights::PATH_SYMLINK, true)?
    };
    let resolved = resolve_sandboxed_path(&root_canon, &base_canon, &new_path, false, true)?;
    if resolved.path == root_canon {
        return Err(Errno::Exist.into());
    }

    #[cfg(unix)]
    {
        std::os::unix::fs::symlink(&old_path, &resolved.path).map_err(io_err_to_errno)?;
        Ok(())
    }
    #[cfg(not(unix))]
    {
        let _ = resolved;
        Err(Errno::NotSup.into())
    }
}

// -----------------------------------------------------------------------------
// poll_oneoff
// -----------------------------------------------------------------------------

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

fn poll_oneoff(
    caller: &mut Caller<'_>,
    state: &Mutex<WasiState>,
    args: &[Value],
) -> WasiResult<()> {
    let in_ptr = arg_u32(args, 0)?;
    let out_ptr = arg_u32(args, 1)?;
    let nsubscriptions = arg_u32(args, 2)?;
    let nevents_ptr = arg_u32(args, 3)?;

    if nsubscriptions == 0 {
        return Err(Errno::Inval.into());
    }

    let mem = get_memory(state)?;
    let in_bytes_len = nsubscriptions.checked_mul(48).ok_or(Errno::Fault)?;
    let out_bytes_len = nsubscriptions.checked_mul(32).ok_or(Errno::Fault)?;
    check_mem_range(caller.store(), mem, in_ptr, in_bytes_len)?;
    check_mem_range(caller.store(), mem, out_ptr, out_bytes_len)?;

    let raw_subs = read_mem(caller.store(), mem, in_ptr, in_bytes_len as usize)?;
    let mut ready_events: Vec<PollEvent> = Vec::new();
    let mut pending_clocks: Vec<ClockSub> = Vec::new();

    let clock_clone = {
        let mut guard = lock_state(state)?;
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
                        let now = guard.clock.peek_ns(clock_id);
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
                    let event = match guard.fds.get_mut(&fd) {
                        None => PollEvent {
                            userdata,
                            error: Errno::Badf,
                            event_type: poll::EVENTTYPE_FD_READ,
                            nbytes: 0,
                            flags: 0,
                        },
                        Some(entry) => {
                            if (entry.rights_base() & rights::POLL_FD_READWRITE) == 0
                                || (entry.rights_base() & rights::FD_READ) == 0
                            {
                                PollEvent {
                                    userdata,
                                    error: Errno::NotCapable,
                                    event_type: poll::EVENTTYPE_FD_READ,
                                    nbytes: 0,
                                    flags: 0,
                                }
                            } else {
                                match entry {
                                    FdEntry::Stdin { stream, .. } => {
                                        match stream.poll_read_ready() {
                                            PollStatus::Ready { nbytes, hangup } => PollEvent {
                                                userdata,
                                                error: Errno::Success,
                                                event_type: poll::EVENTTYPE_FD_READ,
                                                nbytes,
                                                flags: if hangup {
                                                    poll::EVENTRWFLAGS_FD_READWRITE_HANGUP
                                                } else {
                                                    0
                                                },
                                            },
                                            PollStatus::Unsupported => PollEvent {
                                                userdata,
                                                error: Errno::NoSys,
                                                event_type: poll::EVENTTYPE_FD_READ,
                                                nbytes: 0,
                                                flags: 0,
                                            },
                                        }
                                    }
                                    FdEntry::File(f) => {
                                        let pos = f.file.stream_position().unwrap_or(0);
                                        let len = f.file.metadata().map(|m| m.len()).unwrap_or(pos);
                                        let rem = len.saturating_sub(pos);
                                        PollEvent {
                                            userdata,
                                            error: Errno::Success,
                                            event_type: poll::EVENTTYPE_FD_READ,
                                            nbytes: rem,
                                            flags: if rem == 0 {
                                                poll::EVENTRWFLAGS_FD_READWRITE_HANGUP
                                            } else {
                                                0
                                            },
                                        }
                                    }
                                    FdEntry::Dir(_) => PollEvent {
                                        userdata,
                                        error: Errno::IsDir,
                                        event_type: poll::EVENTTYPE_FD_READ,
                                        nbytes: 0,
                                        flags: 0,
                                    },
                                    FdEntry::Stdout { .. } => PollEvent {
                                        userdata,
                                        error: Errno::NotCapable,
                                        event_type: poll::EVENTTYPE_FD_READ,
                                        nbytes: 0,
                                        flags: 0,
                                    },
                                }
                            }
                        }
                    };
                    ready_events.push(event);
                }
                poll::EVENTTYPE_FD_WRITE => {
                    let fd = u32::from_le_bytes(sub[16..20].try_into().unwrap());
                    let event = match guard.fds.get(&fd) {
                        None => PollEvent {
                            userdata,
                            error: Errno::Badf,
                            event_type: poll::EVENTTYPE_FD_WRITE,
                            nbytes: 0,
                            flags: 0,
                        },
                        Some(entry) => {
                            if (entry.rights_base() & rights::POLL_FD_READWRITE) == 0
                                || (entry.rights_base() & rights::FD_WRITE) == 0
                            {
                                PollEvent {
                                    userdata,
                                    error: Errno::NotCapable,
                                    event_type: poll::EVENTTYPE_FD_WRITE,
                                    nbytes: 0,
                                    flags: 0,
                                }
                            } else {
                                PollEvent {
                                    userdata,
                                    error: Errno::Success,
                                    event_type: poll::EVENTTYPE_FD_WRITE,
                                    nbytes: IO_CHUNK_BYTES as u64,
                                    flags: 0,
                                }
                            }
                        }
                    };
                    ready_events.push(event);
                }
                _ => return Err(Errno::Inval.into()),
            }
        }
        guard.clock.clone()
    };

    if ready_events.is_empty() && !pending_clocks.is_empty() {
        let min_wait = pending_clocks.iter().map(|c| c.wait_ns).min().unwrap_or(0);
        match clock_clone {
            WasiClock::Deterministic(det) => {
                det.advance_ns(min_wait);
            }
            WasiClock::System { .. } => {
                let deadline = Instant::now() + Duration::from_nanos(min_wait);
                let token = caller.store().cancellation_token();
                loop {
                    if token.is_cancelled() {
                        return Err(WasiError::Runtime(Error::new(
                            ErrorKind::ResourceLimit,
                            "execution cancelled during poll_oneoff",
                        )));
                    }
                    let now = Instant::now();
                    if now >= deadline {
                        break;
                    }
                    let slice = (deadline - now).min(POLL_CANCEL_SLICE);
                    thread::sleep(slice);
                }
            }
        }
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

    let mut out_buf = Vec::with_capacity(ready_events.len() * 32);
    for event in &ready_events {
        out_buf.extend_from_slice(&event.to_le_bytes());
    }
    write_mem(caller.store(), mem, out_ptr, &out_buf)?;
    write_u32(caller.store(), mem, nevents_ptr, ready_events.len() as u32)
}
