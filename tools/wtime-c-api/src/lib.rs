#![warn(missing_docs)]
#![allow(non_camel_case_types)]
//! Standalone C99 embedding API (`cdylib` / `staticlib` / `rlib`) for `wtime-aot-host`,
//! `wtime-wasi-host`, and `wtime-component-host`.
//!
//! All `extern "C"` entry points validate input pointers for `NULL`, check UTF-8 strings and
//! buffer lengths, catch panics across the FFI boundary via [`std::panic::catch_unwind`], and
//! return structured [`wtime_error_t`] diagnostics on failure.

use std::ffi::{CStr, CString, c_char, c_void};
use std::net::TcpListener;
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::path::PathBuf;
use std::ptr;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::Duration;

use wtime_aot_host::{
    Config, Engine, EqRef, Error as HostError, FuncType, Instance, InstanceAllocationStrategy,
    Linker, Module, OwnedRooted, PoolingAllocationConfig, PrecompiledBundle, Store, StoreSnapshot,
    Val, ValType as HostValType,
};
use wtime_component_host::linker::semver_interfaces_compatible;
use wtime_component_host::{
    AsyncComponentRuntime, ComponentError, DecodedSection, HttpServerConfig, NativeComponent,
    NativeComponentLinker, ShutdownSignal, Sort, WASI_HTTP_INCOMING_HANDLER, WASI_P3_HTTP_HANDLER,
    WasiNetPolicy, WasiP2Config, add_wasi_p2_with_config_to_linker,
    add_wasi_p3_with_config_to_linker, component_err, run_wasi_p2_command,
    run_wasi_p3_command_async, serve_wasi_http_fallible, serve_wasi_p3_http_fallible,
};
use wtime_wasi_host::{
    DirPerms, FilePerms, WasiHostCtx, WasiHostCtxBuilder, add_to_linker as add_wasi_p1_to_linker,
    run_wasi_start,
};

static VERSION_CSTR: &[u8] = concat!(env!("CARGO_PKG_VERSION"), "\0").as_bytes();
static EMPTY_CSTR: &[u8] = b"\0";

/// Opaque engine configuration builder handle.
pub struct wtime_config_t {
    inner: Config,
}

/// Opaque compiled-code engine handle.
pub struct wtime_engine_t {
    inner: Engine,
}

/// Opaque core WebAssembly execution store handle.
pub struct wtime_store_t {
    inner: Store<()>,
}

/// Opaque core WebAssembly linker handle supporting C host function callbacks.
pub struct wtime_linker_t {
    engine: Engine,
    inner: Linker<()>,
}

/// Opaque compiled core WebAssembly module handle.
pub struct wtime_module_t {
    inner: Module,
}

/// Opaque instantiated core WebAssembly instance handle.
pub struct wtime_instance_t {
    inner: Instance,
}

/// Opaque compiled WebAssembly Component Model binary handle.
pub struct wtime_component_t {
    inner: NativeComponent,
}

/// Opaque portable binary [`StoreSnapshot`] handle capturing a store's GC heap, globals, linear
/// memories, tables, and weak/ephemeron entries.
pub struct wtime_snapshot_t {
    inner: StoreSnapshot,
}

/// Opaque error object returned by fallible `wtime_*` FFI functions.
pub struct wtime_error_t {
    message: CString,
}

#[derive(Clone, Debug, PartialEq, Eq)]
enum StdinMode {
    Null,
    Inherit,
    Bytes(Vec<u8>),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum OutputMode {
    Capture,
    Null,
    Inherit,
}

/// Reusable WASI sandbox configuration handle.
#[derive(Clone)]
pub struct wtime_wasi_config_t {
    args: Vec<String>,
    envs: Vec<(String, String)>,
    stdin: StdinMode,
    stdout: OutputMode,
    stderr: OutputMode,
    fuel: Option<u64>,
    epoch_deadline: Option<u64>,
    net_policy: WasiNetPolicy,
    preopens: Vec<(PathBuf, String, bool)>,
}

impl Default for wtime_wasi_config_t {
    fn default() -> Self {
        Self {
            args: Vec::new(),
            envs: Vec::new(),
            stdin: StdinMode::Null,
            stdout: OutputMode::Capture,
            stderr: OutputMode::Capture,
            fuel: None,
            epoch_deadline: None,
            net_policy: WasiNetPolicy::DenyAll,
            preopens: Vec::new(),
        }
    }
}

impl wtime_wasi_config_t {
    fn build_ctx(&self) -> Result<WasiHostCtx, String> {
        let mut builder = WasiHostCtxBuilder::new();
        builder.args(&self.args);
        for (k, v) in &self.envs {
            builder.env(k, v);
        }
        match &self.stdin {
            StdinMode::Null => {
                builder.null_stdin();
            }
            StdinMode::Inherit => {
                builder.inherit_stdin();
            }
            StdinMode::Bytes(bytes) => {
                builder.stdin_bytes(bytes.clone());
            }
        }
        match self.stdout {
            OutputMode::Capture => {}
            OutputMode::Null => {
                builder.null_stdout();
            }
            OutputMode::Inherit => {
                builder.inherit_stdout();
            }
        }
        match self.stderr {
            OutputMode::Capture => {}
            OutputMode::Null => {
                builder.null_stderr();
            }
            OutputMode::Inherit => {
                builder.inherit_stderr();
            }
        }
        for (host_path, guest_path, read_only) in &self.preopens {
            let (dperms, fperms) = if *read_only {
                (DirPerms::READ, FilePerms::READ)
            } else {
                (DirPerms::all(), FilePerms::all())
            };
            builder
                .preopened_dir(host_path, guest_path.clone(), dperms, fperms)
                .map_err(|err| format!("failed to preopen '{}': {err}", host_path.display()))?;
        }
        Ok(builder.build())
    }
}

/// Opaque HTTP server configuration handle for [`wtime_http_server_start`] and
/// [`wtime_serve_wasi_http`].
#[derive(Clone)]
pub struct wtime_http_config_t {
    bind_addr: String,
    workers: usize,
    max_fuel: Option<u64>,
    epoch_timeout: Option<Duration>,
    shutdown_timeout: Duration,
    enable_http2: bool,
    wasi: wtime_wasi_config_t,
}

impl Default for wtime_http_config_t {
    fn default() -> Self {
        Self {
            bind_addr: "127.0.0.1:8080".to_owned(),
            workers: 1,
            max_fuel: None,
            epoch_timeout: None,
            shutdown_timeout: Duration::from_millis(30_000),
            enable_http2: true,
            wasi: wtime_wasi_config_t::default(),
        }
    }
}

/// Opaque running WASI HTTP server handle backed by a background serving thread.
pub struct wtime_http_server_t {
    port: u16,
    shutdown: Arc<AtomicBool>,
    join_handle: Mutex<Option<JoinHandle<Result<(), String>>>>,
}

/// C host function callback signature registered via [`wtime_linker_define_func`].
pub type wtime_host_callback_t = Option<
    unsafe extern "C" fn(
        user_data: *mut c_void,
        params: *const wtime_val_t,
        num_params: usize,
        results: *mut wtime_val_t,
        num_results: usize,
    ) -> *mut wtime_error_t,
>;

/// Optional destructor invoked once when all references to `user_data` are released.
pub type wtime_finalizer_t = Option<unsafe extern "C" fn(user_data: *mut c_void)>;

struct HostUserData {
    ptr: usize,
    finalizer: wtime_finalizer_t,
    armed: AtomicBool,
}

impl HostUserData {
    fn new(ptr: *mut c_void, finalizer: wtime_finalizer_t) -> Self {
        Self {
            ptr: ptr as usize,
            finalizer,
            armed: AtomicBool::new(false),
        }
    }

    fn arm(&self) {
        self.armed.store(true, Ordering::Release);
    }

    fn as_ptr(&self) -> *mut c_void {
        self.ptr as *mut c_void
    }
}

impl Drop for HostUserData {
    fn drop(&mut self) {
        if self.armed.load(Ordering::Acquire)
            && let Some(fin) = self.finalizer
        {
            let ptr = self.as_ptr();
            let _ = catch_unwind(AssertUnwindSafe(|| {
                // SAFETY: Caller registered `finalizer` to reclaim `user_data` once all live
                // references (linker + instantiated stores) are dropped.
                unsafe { fin(ptr) };
            }));
        }
    }
}

fn c_kind_to_host_valtype(kind: u8) -> Result<HostValType, String> {
    match kind {
        WTIME_I32 => Ok(HostValType::I32),
        WTIME_I64 => Ok(HostValType::I64),
        WTIME_F32 => Ok(HostValType::F32),
        WTIME_F64 => Ok(HostValType::F64),
        other => Err(format!("unsupported wtime_val_kind_t {other}")),
    }
}

fn zero_c_val_for_kind(kind: u8) -> Result<wtime_val_t, String> {
    match kind {
        WTIME_I32 => Ok(wtime_val_t {
            kind: WTIME_I32,
            of: wtime_val_union_t { i32: 0 },
        }),
        WTIME_I64 => Ok(wtime_val_t {
            kind: WTIME_I64,
            of: wtime_val_union_t { i64: 0 },
        }),
        WTIME_F32 => Ok(wtime_val_t {
            kind: WTIME_F32,
            of: wtime_val_union_t { f32: 0.0 },
        }),
        WTIME_F64 => Ok(wtime_val_t {
            kind: WTIME_F64,
            of: wtime_val_union_t { f64: 0.0 },
        }),
        other => Err(format!("unsupported wtime_val_kind_t {other}")),
    }
}

/// Discriminant tag for [`wtime_val_t`] matching `wtime_val_kind_t` in `wtime.h`.
pub const WTIME_I32: u8 = 0;
/// 64-bit integer value kind for [`wtime_val_t`].
pub const WTIME_I64: u8 = 1;
/// 32-bit IEEE 754 float value kind for [`wtime_val_t`].
pub const WTIME_F32: u8 = 2;
/// 64-bit IEEE 754 float value kind for [`wtime_val_t`].
pub const WTIME_F64: u8 = 3;

/// Payload union for [`wtime_val_t`].
#[repr(C)]
#[derive(Clone, Copy)]
pub union wtime_val_union_t {
    /// 32-bit integer value (`WTIME_I32`).
    pub i32: i32,
    /// 64-bit integer value (`WTIME_I64`).
    pub i64: i64,
    /// 32-bit float value (`WTIME_F32`).
    pub f32: f32,
    /// 64-bit float value (`WTIME_F64`).
    pub f64: f64,
}

/// Tagged scalar WebAssembly value passed across the C99 FFI boundary.
#[repr(C)]
#[derive(Clone, Copy)]
pub struct wtime_val_t {
    /// One of [`WTIME_I32`], [`WTIME_I64`], [`WTIME_F32`], or [`WTIME_F64`].
    pub kind: u8,
    /// Active payload union member corresponding to `kind`.
    pub of: wtime_val_union_t,
}

/// Heap-allocated byte buffer returned across the C99 FFI boundary.
#[repr(C)]
#[derive(Clone, Copy)]
pub struct wtime_bytes_t {
    /// Pointer to `len` owned bytes, or `NULL` when `len == 0`.
    pub data: *mut u8,
    /// Byte length of the allocation.
    pub len: usize,
}

/// Execution output from [`wtime_run_wasi_p1`], [`wtime_run_wasi_p2_command`], and
/// [`wtime_run_wasi_p3_command`].
#[repr(C)]
#[derive(Clone, Copy)]
pub struct wtime_wasi_result_t {
    /// Guest exit code (`0` on normal completion or the value passed to exit).
    pub exit_code: i32,
    /// Captured `stdout` bytes (empty if capture was disabled or stdio was inherited).
    pub stdout_bytes: wtime_bytes_t,
    /// Captured `stderr` bytes (empty if capture was disabled or stdio was inherited).
    pub stderr_bytes: wtime_bytes_t,
}

// -----------------------------------------------------------------------------
// Internal FFI boundary helpers
// -----------------------------------------------------------------------------

fn make_error(msg: impl Into<String>) -> *mut wtime_error_t {
    let raw = msg.into().replace('\0', "\\0");
    let cstr = CString::new(raw).unwrap_or_else(|_| CString::new("wtime error").unwrap());
    Box::into_raw(Box::new(wtime_error_t { message: cstr }))
}

fn write_error_out(err_out: *mut *mut wtime_error_t, err: *mut wtime_error_t) {
    if !err_out.is_null() {
        // SAFETY: Caller passed a valid writable `wtime_error_t**` out-parameter.
        unsafe { ptr::write(err_out, err) };
    } else if !err.is_null() {
        // Caller ignored the error; free it immediately to prevent leaks.
        // SAFETY: `err` was allocated by `make_error` via `Box::into_raw`.
        let _ = unsafe { Box::from_raw(err) };
    }
}

fn clear_error_out(err_out: *mut *mut wtime_error_t) {
    if !err_out.is_null() {
        // SAFETY: Caller passed a valid writable `wtime_error_t**` out-parameter.
        unsafe { ptr::write(err_out, ptr::null_mut()) };
    }
}

fn vec_to_wtime_bytes(mut bytes: Vec<u8>) -> wtime_bytes_t {
    if bytes.is_empty() {
        return wtime_bytes_t {
            data: ptr::null_mut(),
            len: 0,
        };
    }
    bytes.shrink_to_fit();
    let mut boxed = bytes.into_boxed_slice();
    let data = boxed.as_mut_ptr();
    let len = boxed.len();
    std::mem::forget(boxed);
    wtime_bytes_t { data, len }
}

fn panic_payload_to_string(payload: Box<dyn std::any::Any + Send>) -> String {
    if let Some(s) = payload.downcast_ref::<&str>() {
        format!("internal wtime panic: {s}")
    } else if let Some(s) = payload.downcast_ref::<String>() {
        format!("internal wtime panic: {s}")
    } else {
        "internal wtime panic".to_owned()
    }
}

fn ffi_err_boundary<F>(f: F) -> *mut wtime_error_t
where
    F: FnOnce() -> Result<(), String>,
{
    match catch_unwind(AssertUnwindSafe(f)) {
        Ok(Ok(())) => ptr::null_mut(),
        Ok(Err(msg)) => make_error(msg),
        Err(payload) => make_error(panic_payload_to_string(payload)),
    }
}

fn ffi_ptr_boundary<T, F>(err_out: *mut *mut wtime_error_t, f: F) -> *mut T
where
    F: FnOnce() -> Result<T, String>,
{
    clear_error_out(err_out);
    match catch_unwind(AssertUnwindSafe(f)) {
        Ok(Ok(val)) => Box::into_raw(Box::new(val)),
        Ok(Err(msg)) => {
            write_error_out(err_out, make_error(msg));
            ptr::null_mut()
        }
        Err(payload) => {
            write_error_out(err_out, make_error(panic_payload_to_string(payload)));
            ptr::null_mut()
        }
    }
}

unsafe fn read_utf8_cstr<'a>(ptr: *const c_char, name: &str) -> Result<&'a str, String> {
    if ptr.is_null() {
        return Err(format!("null pointer passed for '{name}'"));
    }
    // SAFETY: Caller guarantees `ptr` points to a valid NUL-terminated C string.
    let cstr = unsafe { CStr::from_ptr(ptr) };
    cstr.to_str()
        .map_err(|_| format!("invalid UTF-8 string passed for '{name}'"))
}

fn validate_slice_len<T>(len: usize, name: &str) -> Result<(), String> {
    let elem_size = std::mem::size_of::<T>();
    let max_len = (isize::MAX as usize)
        .checked_div(elem_size)
        .unwrap_or(isize::MAX as usize);
    if len > max_len {
        return Err(format!(
            "length {len} passed for '{name}' exceeds maximum supported count ({max_len})"
        ));
    }
    Ok(())
}

unsafe fn read_byte_slice<'a>(ptr: *const u8, len: usize, name: &str) -> Result<&'a [u8], String> {
    validate_slice_len::<u8>(len, name)?;
    if len == 0 {
        return Ok(&[]);
    }
    if ptr.is_null() {
        return Err(format!("null buffer passed for '{name}' with len={len}"));
    }
    // SAFETY: Caller guarantees `ptr` points to `len` readable bytes and `len <= isize::MAX`.
    Ok(unsafe { std::slice::from_raw_parts(ptr, len) })
}

fn c_val_to_wasm(val: wtime_val_t) -> Result<Val, String> {
    match val.kind {
        // SAFETY: Active union variant is validated by `val.kind`.
        WTIME_I32 => Ok(Val::I32(unsafe { val.of.i32 })),
        // SAFETY: Active union variant is validated by `val.kind`.
        WTIME_I64 => Ok(Val::I64(unsafe { val.of.i64 })),
        // SAFETY: Active union variant is validated by `val.kind`.
        WTIME_F32 => Ok(Val::F32(unsafe { val.of.f32 }.to_bits())),
        // SAFETY: Active union variant is validated by `val.kind`.
        WTIME_F64 => Ok(Val::F64(unsafe { val.of.f64 }.to_bits())),
        other => Err(format!("unsupported wtime_val_t kind {other}")),
    }
}

fn wasm_val_to_c(val: &Val) -> Result<wtime_val_t, String> {
    match *val {
        Val::I32(v) => Ok(wtime_val_t {
            kind: WTIME_I32,
            of: wtime_val_union_t { i32: v },
        }),
        Val::I64(v) => Ok(wtime_val_t {
            kind: WTIME_I64,
            of: wtime_val_union_t { i64: v },
        }),
        Val::F32(bits) => Ok(wtime_val_t {
            kind: WTIME_F32,
            of: wtime_val_union_t {
                f32: f32::from_bits(bits),
            },
        }),
        Val::F64(bits) => Ok(wtime_val_t {
            kind: WTIME_F64,
            of: wtime_val_union_t {
                f64: f64::from_bits(bits),
            },
        }),
        _ => Err("unsupported non-scalar WebAssembly return value in C API".to_owned()),
    }
}

// -----------------------------------------------------------------------------
// Lifecycle & error API
// -----------------------------------------------------------------------------

/// Returns a static NUL-terminated version string for `wtime-c-api`.
#[unsafe(no_mangle)]
pub extern "C" fn wtime_version() -> *const c_char {
    VERSION_CSTR.as_ptr().cast::<c_char>()
}

/// Allocates a new [`wtime_error_t`] carrying `message_utf8` (or `"host error"` if `NULL`).
///
/// # Safety
/// If non-null, `message_utf8` must point to a valid NUL-terminated C string.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn wtime_error_new(message_utf8: *const c_char) -> *mut wtime_error_t {
    match catch_unwind(AssertUnwindSafe(|| {
        if message_utf8.is_null() {
            return make_error("host error");
        }
        // SAFETY: Caller guarantees `message_utf8` is a valid NUL-terminated C string.
        let msg = unsafe { CStr::from_ptr(message_utf8) }
            .to_string_lossy()
            .into_owned();
        make_error(msg)
    })) {
        Ok(ptr) => ptr,
        Err(_) => make_error("host error"),
    }
}

/// Returns the NUL-terminated error message owned by `err` (or `""` if `err` is `NULL`).
///
/// # Safety
/// If non-null, `err` must be a live pointer returned by a `wtime_*` function.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn wtime_error_message(err: *const wtime_error_t) -> *const c_char {
    if err.is_null() {
        return EMPTY_CSTR.as_ptr().cast::<c_char>();
    }
    // SAFETY: Caller guarantees `err` is a live `wtime_error_t` pointer.
    unsafe { (*err).message.as_ptr() }
}

/// Frees a [`wtime_error_t`] handle. Safe to pass `NULL`.
///
/// # Safety
/// If non-null, `err` must be a live pointer returned by a `wtime_*` function and must not be
/// freed more than once.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn wtime_error_delete(err: *mut wtime_error_t) {
    if err.is_null() {
        return;
    }
    let _ = catch_unwind(AssertUnwindSafe(|| {
        // SAFETY: `err` was allocated via `Box::into_raw` in `make_error`.
        let _ = unsafe { Box::from_raw(err) };
    }));
}

/// Frees a [`wtime_bytes_t`] buffer returned by `wtime` and zeroes its fields. Safe to pass `NULL`.
///
/// # Safety
/// If non-null, `bytes` must point to a valid `wtime_bytes_t` populated by `wtime` (or zeroed).
#[unsafe(no_mangle)]
pub unsafe extern "C" fn wtime_bytes_delete(bytes: *mut wtime_bytes_t) {
    if bytes.is_null() {
        return;
    }
    let _ = catch_unwind(AssertUnwindSafe(|| {
        // SAFETY: Caller guarantees `bytes` is a valid mutable pointer.
        let b = unsafe { &mut *bytes };
        if !b.data.is_null() && b.len > 0 {
            // SAFETY: `b.data`/`b.len` were produced by `vec_to_wtime_bytes` via `Box<[u8]>`.
            let _ = unsafe { Box::from_raw(ptr::slice_from_raw_parts_mut(b.data, b.len)) };
        }
        b.data = ptr::null_mut();
        b.len = 0;
    }));
}

/// Frees both `stdout_bytes` and `stderr_bytes` inside `result`. Safe to pass `NULL`.
///
/// # Safety
/// If non-null, `result` must point to a valid [`wtime_wasi_result_t`].
#[unsafe(no_mangle)]
pub unsafe extern "C" fn wtime_wasi_result_delete(result: *mut wtime_wasi_result_t) {
    if result.is_null() {
        return;
    }
    // SAFETY: Caller guarantees `result` is a valid mutable pointer.
    let res = unsafe { &mut *result };
    // SAFETY: Field pointers are valid and owned by `res`.
    unsafe {
        wtime_bytes_delete(&mut res.stdout_bytes);
        wtime_bytes_delete(&mut res.stderr_bytes);
    }
}

// -----------------------------------------------------------------------------
// Config, Engine, and Store API
// -----------------------------------------------------------------------------

/// Creates a new default [`wtime_config_t`].
#[unsafe(no_mangle)]
pub extern "C" fn wtime_config_new() -> *mut wtime_config_t {
    match catch_unwind(|| {
        Box::into_raw(Box::new(wtime_config_t {
            inner: Config::new(),
        }))
    }) {
        Ok(ptr) => ptr,
        Err(_) => ptr::null_mut(),
    }
}

/// Frees a [`wtime_config_t`] handle. Safe to pass `NULL`.
///
/// # Safety
/// If non-null, `config` must be a live handle returned by [`wtime_config_new`].
#[unsafe(no_mangle)]
pub unsafe extern "C" fn wtime_config_delete(config: *mut wtime_config_t) {
    if config.is_null() {
        return;
    }
    let _ = catch_unwind(AssertUnwindSafe(|| {
        // SAFETY: `config` was allocated via `Box::into_raw` in `wtime_config_new`.
        let _ = unsafe { Box::from_raw(config) };
    }));
}

/// Enables or disables fuel metering on `config`. No-op if `config` is `NULL`.
///
/// # Safety
/// If non-null, `config` must be a live handle returned by [`wtime_config_new`].
#[unsafe(no_mangle)]
pub unsafe extern "C" fn wtime_config_consume_fuel(config: *mut wtime_config_t, enable: bool) {
    if config.is_null() {
        return;
    }
    let _ = catch_unwind(AssertUnwindSafe(|| {
        // SAFETY: Caller guarantees `config` is a valid mutable handle.
        unsafe { (*config).inner.consume_fuel(enable) };
    }));
}

/// Enables or disables epoch interruption on `config`. No-op if `config` is `NULL`.
///
/// # Safety
/// If non-null, `config` must be a live handle returned by [`wtime_config_new`].
#[unsafe(no_mangle)]
pub unsafe extern "C" fn wtime_config_epoch_interruption(
    config: *mut wtime_config_t,
    enable: bool,
) {
    if config.is_null() {
        return;
    }
    let _ = catch_unwind(AssertUnwindSafe(|| {
        // SAFETY: Caller guarantees `config` is a valid mutable handle.
        unsafe { (*config).inner.epoch_interruption(enable) };
    }));
}

/// Enables or disables the native AOT compiler on `config` (default `true`). No-op if `config` is
/// `NULL`.
///
/// Disabling the compiler creates a load-only engine suitable for deserializing precompiled
/// `.cwasm` modules and components via [`wtime_module_deserialize`] and
/// [`wtime_component_deserialize`].
///
/// # Safety
/// If non-null, `config` must be a live handle returned by [`wtime_config_new`].
#[unsafe(no_mangle)]
pub unsafe extern "C" fn wtime_config_enable_compiler(config: *mut wtime_config_t, enable: bool) {
    if config.is_null() {
        return;
    }
    let _ = catch_unwind(AssertUnwindSafe(|| {
        // SAFETY: Caller guarantees `config` is a valid mutable handle.
        unsafe { (*config).inner.enable_compiler(enable) };
    }));
}

/// Configures the virtual stack size in bytes for WebAssembly `stack-switching` continuation
/// fibers on `config`. No-op if `config` is `NULL`.
///
/// # Safety
/// If non-null, `config` must be a live handle returned by [`wtime_config_new`].
#[unsafe(no_mangle)]
pub unsafe extern "C" fn wtime_config_cont_stack_size(config: *mut wtime_config_t, bytes: usize) {
    if config.is_null() {
        return;
    }
    let _ = catch_unwind(AssertUnwindSafe(|| {
        // SAFETY: Caller guarantees `config` is a valid mutable handle.
        unsafe { (*config).inner.cont_stack_size(bytes) };
    }));
}

/// Configures the virtual stack size in bytes for managed async guest fibers on `config`. No-op
/// if `config` is `NULL`.
///
/// # Safety
/// If non-null, `config` must be a live handle returned by [`wtime_config_new`].
#[unsafe(no_mangle)]
pub unsafe extern "C" fn wtime_config_async_stack_size(config: *mut wtime_config_t, bytes: usize) {
    if config.is_null() {
        return;
    }
    let _ = catch_unwind(AssertUnwindSafe(|| {
        // SAFETY: Caller guarantees `config` is a valid mutable handle.
        unsafe { (*config).inner.async_stack_size(bytes) };
    }));
}

/// Enables or disables the warm virtual-memory pooling allocator on `config`. No-op if `config`
/// is `NULL`.
///
/// # Safety
/// If non-null, `config` must be a live handle returned by [`wtime_config_new`].
#[unsafe(no_mangle)]
pub unsafe extern "C" fn wtime_config_pooling(
    config: *mut wtime_config_t,
    enable: bool,
    max_instances: u32,
) {
    if config.is_null() {
        return;
    }
    let _ = catch_unwind(AssertUnwindSafe(|| {
        // SAFETY: Caller guarantees `config` is a valid mutable handle.
        let cfg = unsafe { &mut (*config).inner };
        if enable {
            let mut pool = PoolingAllocationConfig::new();
            pool.async_stack_keep_resident(64 * 1024);
            pool.linear_memory_keep_resident(256 * 1024);
            if max_instances > 0 {
                pool.total_core_instances(max_instances);
                pool.total_memories(max_instances);
                pool.total_tables(max_instances);
                pool.total_stacks(max_instances);
                pool.total_gc_heaps(max_instances);
                pool.max_unused_warm_slots(max_instances.min(100));
            }
            cfg.async_stack_size(2 * 1024 * 1024);
            cfg.allocation_strategy(InstanceAllocationStrategy::Pooling(pool));
        } else {
            cfg.allocation_strategy(InstanceAllocationStrategy::OnDemand);
        }
    }));
}

/// Sets the on-disk precompiled artifact cache directory on `config`.
///
/// # Safety
/// `config` must be a valid handle and `dir_utf8` a NUL-terminated UTF-8 path string.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn wtime_config_artifact_cache_dir(
    config: *mut wtime_config_t,
    dir_utf8: *const c_char,
) -> *mut wtime_error_t {
    ffi_err_boundary(|| {
        if config.is_null() {
            return Err("null wtime_config_t handle".to_owned());
        }
        // SAFETY: Validated non-null inside `read_utf8_cstr`.
        let dir = unsafe { read_utf8_cstr(dir_utf8, "dir_utf8")? };
        if dir.is_empty() {
            return Err("artifact_cache_dir path must not be empty".to_owned());
        }
        // SAFETY: `config` was checked non-null above.
        unsafe { (*config).inner.artifact_cache_dir(PathBuf::from(dir)) };
        Ok(())
    })
}

/// Creates a new [`wtime_engine_t`] from `config` (or default config if `config` is `NULL`).
///
/// # Safety
/// `config` may be `NULL`; if non-null it must be a valid handle. `err_out` may be `NULL`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn wtime_engine_new(
    config: *const wtime_config_t,
    err_out: *mut *mut wtime_error_t,
) -> *mut wtime_engine_t {
    ffi_ptr_boundary(err_out, || {
        let cfg = if config.is_null() {
            Config::new()
        } else {
            // SAFETY: Caller guarantees `config` is a valid live handle.
            unsafe { (*config).inner.clone() }
        };
        let engine = Engine::new(&cfg).map_err(|err| err.to_string())?;
        Ok(wtime_engine_t { inner: engine })
    })
}

/// Frees a [`wtime_engine_t`] handle. Safe to pass `NULL`.
///
/// # Safety
/// If non-null, `engine` must be a live handle returned by [`wtime_engine_new`].
#[unsafe(no_mangle)]
pub unsafe extern "C" fn wtime_engine_delete(engine: *mut wtime_engine_t) {
    if engine.is_null() {
        return;
    }
    let _ = catch_unwind(AssertUnwindSafe(|| {
        // SAFETY: `engine` was allocated via `Box::into_raw` in `wtime_engine_new`.
        let _ = unsafe { Box::from_raw(engine) };
    }));
}

/// Increments the monotonic epoch counter on `engine`. No-op if `engine` is `NULL`.
///
/// # Safety
/// If non-null, `engine` must be a live handle returned by [`wtime_engine_new`].
#[unsafe(no_mangle)]
pub unsafe extern "C" fn wtime_engine_increment_epoch(engine: *const wtime_engine_t) {
    if engine.is_null() {
        return;
    }
    let _ = catch_unwind(AssertUnwindSafe(|| {
        // SAFETY: Caller guarantees `engine` is live.
        unsafe { (*engine).inner.increment_epoch() };
    }));
}

/// Creates a new core WebAssembly [`wtime_store_t`] associated with `engine`.
///
/// # Safety
/// `engine` must be a live handle; `err_out` may be `NULL`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn wtime_store_new(
    engine: *const wtime_engine_t,
    err_out: *mut *mut wtime_error_t,
) -> *mut wtime_store_t {
    ffi_ptr_boundary(err_out, || {
        if engine.is_null() {
            return Err("null wtime_engine_t handle".to_owned());
        }
        // SAFETY: Checked non-null above.
        let eng = unsafe { &(*engine).inner };
        Ok(wtime_store_t {
            inner: Store::new(eng, ()),
        })
    })
}

/// Frees a [`wtime_store_t`] handle. Safe to pass `NULL`.
///
/// # Safety
/// If non-null, `store` must be a live handle returned by [`wtime_store_new`].
#[unsafe(no_mangle)]
pub unsafe extern "C" fn wtime_store_delete(store: *mut wtime_store_t) {
    if store.is_null() {
        return;
    }
    let _ = catch_unwind(AssertUnwindSafe(|| {
        // SAFETY: `store` was allocated via `Box::into_raw` in `wtime_store_new`.
        let _ = unsafe { Box::from_raw(store) };
    }));
}

/// Sets the remaining fuel balance on `store`.
///
/// # Safety
/// `store` must be a live handle returned by [`wtime_store_new`].
#[unsafe(no_mangle)]
pub unsafe extern "C" fn wtime_store_set_fuel(
    store: *mut wtime_store_t,
    fuel: u64,
) -> *mut wtime_error_t {
    ffi_err_boundary(|| {
        if store.is_null() {
            return Err("null wtime_store_t handle".to_owned());
        }
        // SAFETY: Checked non-null above.
        unsafe { (*store).inner.set_fuel(fuel) }.map_err(|err| err.to_string())
    })
}

/// Reads the remaining fuel balance of `store` into `*fuel_out`.
///
/// # Safety
/// `store` and `fuel_out` must be valid non-null pointers.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn wtime_store_get_fuel(
    store: *const wtime_store_t,
    fuel_out: *mut u64,
) -> *mut wtime_error_t {
    ffi_err_boundary(|| {
        if store.is_null() {
            return Err("null wtime_store_t handle".to_owned());
        }
        if fuel_out.is_null() {
            return Err("null fuel_out pointer".to_owned());
        }
        // SAFETY: `store` was checked non-null above.
        let remaining = unsafe { (*store).inner.get_fuel() }.map_err(|err| err.to_string())?;
        // SAFETY: `fuel_out` was checked non-null above and may be uninitialized.
        unsafe { ptr::write(fuel_out, remaining) };
        Ok(())
    })
}

/// Sets the store epoch deadline relative to the engine's current epoch.
///
/// # Safety
/// `store` must be a valid non-null handle.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn wtime_store_set_epoch_deadline(
    store: *mut wtime_store_t,
    ticks_beyond_current: u64,
) -> *mut wtime_error_t {
    ffi_err_boundary(|| {
        if store.is_null() {
            return Err("null wtime_store_t handle".to_owned());
        }
        // SAFETY: Checked non-null above.
        unsafe { (*store).inner.set_epoch_deadline(ticks_beyond_current) };
        Ok(())
    })
}

// -----------------------------------------------------------------------------
// Core WebAssembly Module & Instance API
// -----------------------------------------------------------------------------

/// Compiles a core WebAssembly module binary into a native [`wtime_module_t`].
///
/// # Safety
/// `engine` must be a live handle; `wasm_bytes` must point to `wasm_len` readable bytes.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn wtime_module_new(
    engine: *const wtime_engine_t,
    wasm_bytes: *const u8,
    wasm_len: usize,
    err_out: *mut *mut wtime_error_t,
) -> *mut wtime_module_t {
    ffi_ptr_boundary(err_out, || {
        if engine.is_null() {
            return Err("null wtime_engine_t handle".to_owned());
        }
        // SAFETY: Validated inside `read_byte_slice`.
        let bytes = unsafe { read_byte_slice(wasm_bytes, wasm_len, "wasm_bytes")? };
        if bytes.is_empty() {
            return Err("empty WebAssembly module buffer".to_owned());
        }
        // SAFETY: Checked non-null above.
        let eng = unsafe { &(*engine).inner };
        let module = Module::new(eng, bytes).map_err(|err| err.to_string())?;
        Ok(wtime_module_t { inner: module })
    })
}

/// Serializes a compiled [`wtime_module_t`] into a precompiled `.cwasm` binary artifact written
/// into `bytes_out` (caller must free with [`wtime_bytes_delete`]).
///
/// # Safety
/// `module` and `bytes_out` must be valid non-null pointers.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn wtime_module_serialize(
    module: *const wtime_module_t,
    bytes_out: *mut wtime_bytes_t,
) -> *mut wtime_error_t {
    if !bytes_out.is_null() {
        // SAFETY: Zero-initialize caller's buffer struct so cleanup is always safe on error.
        unsafe {
            ptr::write(
                bytes_out,
                wtime_bytes_t {
                    data: ptr::null_mut(),
                    len: 0,
                },
            );
        }
    }
    ffi_err_boundary(|| {
        if module.is_null() {
            return Err("null wtime_module_t handle".to_owned());
        }
        if bytes_out.is_null() {
            return Err("null bytes_out pointer".to_owned());
        }
        // SAFETY: Checked non-null above.
        let serialized = unsafe { (*module).inner.serialize() }.map_err(|err| err.to_string())?;
        // SAFETY: Checked non-null above.
        unsafe { ptr::write(bytes_out, vec_to_wtime_bytes(serialized)) };
        Ok(())
    })
}

/// Deserializes a precompiled `.cwasm` core WebAssembly module produced by
/// [`wtime_module_serialize`] without invoking the AOT compiler.
///
/// # Safety
/// `engine` must be a live handle; `cwasm_bytes` must point to `cwasm_len` readable bytes
/// containing a trusted precompiled artifact produced by a compatible `wtime` build.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn wtime_module_deserialize(
    engine: *const wtime_engine_t,
    cwasm_bytes: *const u8,
    cwasm_len: usize,
    err_out: *mut *mut wtime_error_t,
) -> *mut wtime_module_t {
    ffi_ptr_boundary(err_out, || {
        if engine.is_null() {
            return Err("null wtime_engine_t handle".to_owned());
        }
        // SAFETY: Validated inside `read_byte_slice`.
        let bytes = unsafe { read_byte_slice(cwasm_bytes, cwasm_len, "cwasm_bytes")? };
        if bytes.is_empty() {
            return Err("empty precompiled module buffer".to_owned());
        }
        // SAFETY: Checked non-null above; caller upholds native artifact trust contract.
        let eng = unsafe { &(*engine).inner };
        let module = unsafe { Module::deserialize(eng, bytes) }.map_err(|err| err.to_string())?;
        Ok(wtime_module_t { inner: module })
    })
}

/// Frees a [`wtime_module_t`] handle. Safe to pass `NULL`.
///
/// # Safety
/// If non-null, `module` must be a live handle returned by [`wtime_module_new`].
#[unsafe(no_mangle)]
pub unsafe extern "C" fn wtime_module_delete(module: *mut wtime_module_t) {
    if module.is_null() {
        return;
    }
    let _ = catch_unwind(AssertUnwindSafe(|| {
        // SAFETY: `module` was allocated via `Box::into_raw` in `wtime_module_new`.
        let _ = unsafe { Box::from_raw(module) };
    }));
}

/// Instantiates a core WebAssembly `module` (with no imports) inside `store`.
///
/// # Safety
/// `store` and `module` must be live handles; `err_out` may be `NULL`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn wtime_instance_new(
    store: *mut wtime_store_t,
    module: *const wtime_module_t,
    err_out: *mut *mut wtime_error_t,
) -> *mut wtime_instance_t {
    ffi_ptr_boundary(err_out, || {
        if store.is_null() {
            return Err("null wtime_store_t handle".to_owned());
        }
        if module.is_null() {
            return Err("null wtime_module_t handle".to_owned());
        }
        // SAFETY: Both pointers were validated non-null above.
        let inst = unsafe { Instance::new(&mut (*store).inner, &(*module).inner, &[]) }
            .map_err(|err| err.to_string())?;
        Ok(wtime_instance_t { inner: inst })
    })
}

// -----------------------------------------------------------------------------
// Core WebAssembly Linker & Host Callback API
// -----------------------------------------------------------------------------

/// Creates a new core WebAssembly [`wtime_linker_t`] bound to `engine`.
///
/// # Safety
/// `engine` must be a live handle; `err_out` may be `NULL`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn wtime_linker_new(
    engine: *const wtime_engine_t,
    err_out: *mut *mut wtime_error_t,
) -> *mut wtime_linker_t {
    ffi_ptr_boundary(err_out, || {
        if engine.is_null() {
            return Err("null wtime_engine_t handle".to_owned());
        }
        // SAFETY: Checked non-null above.
        let eng = unsafe { (*engine).inner.clone() };
        let inner = Linker::<()>::new(&eng);
        Ok(wtime_linker_t { engine: eng, inner })
    })
}

/// Frees a [`wtime_linker_t`] handle. Safe to pass `NULL`.
///
/// # Safety
/// If non-null, `linker` must be a live handle returned by [`wtime_linker_new`].
#[unsafe(no_mangle)]
pub unsafe extern "C" fn wtime_linker_delete(linker: *mut wtime_linker_t) {
    if linker.is_null() {
        return;
    }
    let _ = catch_unwind(AssertUnwindSafe(|| {
        // SAFETY: `linker` was allocated via `Box::into_raw` in `wtime_linker_new`.
        let _ = unsafe { Box::from_raw(linker) };
    }));
}

/// Registers a scalar C host function `(module_name, func_name)` on `linker`.
///
/// # Safety
/// `linker`, `module_name`, `func_name`, and `callback` must be valid non-null pointers. When
/// `num_params > 0`, `param_kinds` must point to `num_params` readable `uint8_t` values. When
/// `num_results > 0`, `result_kinds` must point to `num_results` readable `uint8_t` values.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn wtime_linker_define_func(
    linker: *mut wtime_linker_t,
    module_name: *const c_char,
    func_name: *const c_char,
    param_kinds: *const u8,
    num_params: usize,
    result_kinds: *const u8,
    num_results: usize,
    callback: wtime_host_callback_t,
    user_data: *mut c_void,
    finalizer: wtime_finalizer_t,
) -> *mut wtime_error_t {
    ffi_err_boundary(|| {
        if linker.is_null() {
            return Err("null wtime_linker_t handle".to_owned());
        }
        let cb = callback
            .ok_or_else(|| "null callback passed to wtime_linker_define_func".to_owned())?;
        // SAFETY: Validated inside `read_utf8_cstr`.
        let module = unsafe { read_utf8_cstr(module_name, "module_name")? }.to_owned();
        // SAFETY: Validated inside `read_utf8_cstr`.
        let name = unsafe { read_utf8_cstr(func_name, "func_name")? }.to_owned();
        // SAFETY: Validated inside `read_byte_slice`.
        let raw_params = unsafe { read_byte_slice(param_kinds, num_params, "param_kinds")? };
        // SAFETY: Validated inside `read_byte_slice`.
        let raw_results = unsafe { read_byte_slice(result_kinds, num_results, "result_kinds")? };

        let mut host_params = Vec::with_capacity(raw_params.len());
        for &k in raw_params {
            host_params.push(c_kind_to_host_valtype(k)?);
        }
        let mut host_results = Vec::with_capacity(raw_results.len());
        for &k in raw_results {
            host_results.push(c_kind_to_host_valtype(k)?);
        }
        let expected_result_kinds: Vec<u8> = raw_results.to_vec();

        // SAFETY: `linker` was validated non-null above.
        let lnk = unsafe { &mut *linker };
        let fty = FuncType::new(&lnk.engine, host_params, host_results);
        let ud = Arc::new(HostUserData::new(user_data, finalizer));
        let ud_cb = Arc::clone(&ud);

        lnk.inner
            .func_new(&module, &name, fty, move |_caller, wasm_params, wasm_results| {
                let mut c_params = Vec::with_capacity(wasm_params.len());
                for p in wasm_params {
                    c_params.push(wasm_val_to_c(p).map_err(HostError::msg)?);
                }
                let mut c_results = Vec::with_capacity(expected_result_kinds.len());
                for &k in &expected_result_kinds {
                    c_results.push(zero_c_val_for_kind(k).map_err(HostError::msg)?);
                }
                let p_ptr = if c_params.is_empty() {
                    ptr::null()
                } else {
                    c_params.as_ptr()
                };
                let r_ptr = if c_results.is_empty() {
                    ptr::null_mut()
                } else {
                    c_results.as_mut_ptr()
                };
                // SAFETY: `cb` is a caller-provided C callback valid for the lifetime of `ud_cb`.
                let err_ptr = unsafe {
                    cb(
                        ud_cb.as_ptr(),
                        p_ptr,
                        c_params.len(),
                        r_ptr,
                        c_results.len(),
                    )
                };
                if !err_ptr.is_null() {
                    // SAFETY: Ownership of `err_ptr` (allocated via `wtime_error_new`) transfers
                    // to wtime on non-NULL return.
                    let owned_err = unsafe { Box::from_raw(err_ptr) };
                    let msg = owned_err.message.to_string_lossy().into_owned();
                    return Err(HostError::msg(msg));
                }
                for (i, (&expected_kind, &c_val)) in
                    expected_result_kinds.iter().zip(&c_results).enumerate()
                {
                    if c_val.kind != expected_kind {
                        return Err(HostError::msg(format!(
                            "host callback result[{i}] kind mismatch: expected {expected_kind}, got {}",
                            c_val.kind
                        )));
                    }
                    wasm_results[i] = c_val_to_wasm(c_val).map_err(HostError::msg)?;
                }
                Ok(())
            })
            .map_err(|err| err.to_string())?;

        // Arm finalizer only after registration succeeds so failures never drop caller data.
        ud.arm();
        Ok(())
    })
}

/// Instantiates a core WebAssembly `module` inside `store` using imports registered on `linker`.
///
/// # Safety
/// `linker`, `store`, and `module` must be live handles; `err_out` may be `NULL`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn wtime_linker_instantiate(
    linker: *const wtime_linker_t,
    store: *mut wtime_store_t,
    module: *const wtime_module_t,
    err_out: *mut *mut wtime_error_t,
) -> *mut wtime_instance_t {
    ffi_ptr_boundary(err_out, || {
        if linker.is_null() {
            return Err("null wtime_linker_t handle".to_owned());
        }
        if store.is_null() {
            return Err("null wtime_store_t handle".to_owned());
        }
        if module.is_null() {
            return Err("null wtime_module_t handle".to_owned());
        }
        // SAFETY: All three handles were checked non-null above.
        let inst = unsafe {
            (*linker)
                .inner
                .instantiate(&mut (*store).inner, &(*module).inner)
        }
        .map_err(|err| err.to_string())?;
        Ok(wtime_instance_t { inner: inst })
    })
}

/// Frees a [`wtime_instance_t`] handle. Safe to pass `NULL`.
///
/// This releases only the C handle wrapper; underlying instance slots, tables, linear memories,
/// and store quota entries remain owned by the parent [`wtime_store_t`] and are reclaimed when
/// [`wtime_store_delete`] frees that store. Embedders performing repeated instantiations should
/// rotate stores.
///
/// # Safety
/// If non-null, `instance` must be a live handle returned by [`wtime_instance_new`].
#[unsafe(no_mangle)]
pub unsafe extern "C" fn wtime_instance_delete(instance: *mut wtime_instance_t) {
    if instance.is_null() {
        return;
    }
    let _ = catch_unwind(AssertUnwindSafe(|| {
        // SAFETY: `instance` was allocated via `Box::into_raw` in `wtime_instance_new`.
        let _ = unsafe { Box::from_raw(instance) };
    }));
}

/// Invokes an exported `(i32, i32) -> i32` function on `instance`.
///
/// # Safety
/// `store`, `instance`, `export_name`, and `result_out` must be valid non-null pointers.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn wtime_instance_call_i32_i32_to_i32(
    store: *mut wtime_store_t,
    instance: *const wtime_instance_t,
    export_name: *const c_char,
    a: i32,
    b: i32,
    result_out: *mut i32,
) -> *mut wtime_error_t {
    ffi_err_boundary(|| {
        if store.is_null() {
            return Err("null wtime_store_t handle".to_owned());
        }
        if instance.is_null() {
            return Err("null wtime_instance_t handle".to_owned());
        }
        if result_out.is_null() {
            return Err("null result_out pointer".to_owned());
        }
        // SAFETY: Validated non-null inside `read_utf8_cstr`.
        let name = unsafe { read_utf8_cstr(export_name, "export_name")? };
        // SAFETY: Both handles were checked non-null above.
        let st = unsafe { &mut (*store).inner };
        // SAFETY: Checked non-null above.
        let inst = unsafe { &(*instance).inner };
        let func = inst
            .get_typed_func::<(i32, i32), i32>(&mut *st, name)
            .map_err(|err| err.to_string())?;
        let out = func.call(&mut *st, (a, b)).map_err(|err| err.to_string())?;
        // SAFETY: `result_out` was checked non-null above and may be uninitialized.
        unsafe { ptr::write(result_out, out) };
        Ok(())
    })
}

/// Invokes an exported core WebAssembly function with generic scalar [`wtime_val_t`] arguments and
/// results (`i32`, `i64`, `f32`, `f64`).
///
/// # Safety
/// `store`, `instance`, and `export_name` must be valid non-null pointers. When `num_params > 0`,
/// `params` must point to `num_params` readable [`wtime_val_t`] items. When `num_results > 0`,
/// `results` must point to `num_results` writable [`wtime_val_t`] items.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn wtime_instance_call(
    store: *mut wtime_store_t,
    instance: *const wtime_instance_t,
    export_name: *const c_char,
    params: *const wtime_val_t,
    num_params: usize,
    results: *mut wtime_val_t,
    num_results: usize,
) -> *mut wtime_error_t {
    ffi_err_boundary(|| {
        if store.is_null() {
            return Err("null wtime_store_t handle".to_owned());
        }
        if instance.is_null() {
            return Err("null wtime_instance_t handle".to_owned());
        }
        validate_slice_len::<wtime_val_t>(num_params, "params")?;
        validate_slice_len::<Val>(num_params, "params")?;
        validate_slice_len::<wtime_val_t>(num_results, "results")?;
        validate_slice_len::<Val>(num_results, "results")?;
        if num_params > 0 && params.is_null() {
            return Err(format!(
                "null params pointer passed with num_params={num_params}"
            ));
        }
        if num_results > 0 && results.is_null() {
            return Err(format!(
                "null results pointer passed with num_results={num_results}"
            ));
        }
        // SAFETY: Validated inside `read_utf8_cstr`.
        let name = unsafe { read_utf8_cstr(export_name, "export_name")? };

        // SAFETY: Checked non-null above.
        let st = unsafe { &mut (*store).inner };
        // SAFETY: Checked non-null above.
        let inst = unsafe { &(*instance).inner };
        let func = inst
            .get_func(&mut *st, name)
            .ok_or_else(|| format!("export function '{name}' not found"))?;
        let fty = func.ty(&*st);
        let expected_params = fty.params().len();
        if num_params != expected_params {
            return Err(format!(
                "export function '{name}' expects {expected_params} parameter(s), got {num_params}"
            ));
        }
        let expected_results = fty.results().len();
        if num_results != expected_results {
            return Err(format!(
                "export function '{name}' returns {expected_results} result(s), got {num_results}"
            ));
        }

        let param_slice = if num_params == 0 {
            &[]
        } else {
            // SAFETY: Validated non-null, `num_params <= isize::MAX / size_of::<wtime_val_t>()`,
            // and caller guarantees `num_params` initialized readable items.
            unsafe { std::slice::from_raw_parts(params, num_params) }
        };
        let mut wasm_params = Vec::with_capacity(num_params);
        for &p in param_slice {
            wasm_params.push(c_val_to_wasm(p)?);
        }

        let mut wasm_results = vec![Val::I32(0); num_results];
        func.call(&mut *st, &wasm_params, &mut wasm_results)
            .map_err(|err| err.to_string())?;

        if num_results > 0 {
            let mut c_results = Vec::with_capacity(num_results);
            for src in &wasm_results {
                c_results.push(wasm_val_to_c(src)?);
            }
            for (i, c_val) in c_results.into_iter().enumerate() {
                // SAFETY: Validated non-null, `num_results <= isize::MAX / size_of::<wtime_val_t>()`,
                // and caller guarantees `results` points to `num_results` writable (possibly
                // uninitialized) `wtime_val_t` elements. Using `ptr::write` avoids forming a
                // `&mut [wtime_val_t]` slice over uninitialized caller storage.
                unsafe { ptr::write(results.add(i), c_val) };
            }
        }
        Ok(())
    })
}

/// Reads `len` bytes from linear memory `memory_name` (defaults to `"memory"` if `NULL`) at
/// `offset` into `out_buf`.
///
/// # Safety
/// `store` and `instance` must be valid handles. When `len > 0`, `out_buf` must point to `len`
/// writable bytes.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn wtime_instance_memory_read(
    store: *mut wtime_store_t,
    instance: *const wtime_instance_t,
    memory_name: *const c_char,
    offset: usize,
    out_buf: *mut u8,
    len: usize,
) -> *mut wtime_error_t {
    ffi_err_boundary(|| {
        if store.is_null() {
            return Err("null wtime_store_t handle".to_owned());
        }
        if instance.is_null() {
            return Err("null wtime_instance_t handle".to_owned());
        }
        validate_slice_len::<u8>(len, "out_buf")?;
        if len > 0 && out_buf.is_null() {
            return Err(format!("null out_buf pointer passed with len={len}"));
        }
        let mem_name = if memory_name.is_null() {
            "memory"
        } else {
            // SAFETY: Checked non-null above.
            unsafe { read_utf8_cstr(memory_name, "memory_name")? }
        };
        // SAFETY: Checked non-null above.
        let st = unsafe { &mut (*store).inner };
        // SAFETY: Checked non-null above.
        let inst = unsafe { &(*instance).inner };
        let mem = inst
            .get_memory(&mut *st, mem_name)
            .ok_or_else(|| format!("exported memory '{mem_name}' not found"))?;
        let data = mem.data(&*st);
        let end = offset
            .checked_add(len)
            .filter(|&e| e <= data.len())
            .ok_or_else(|| "out of bounds memory access".to_owned())?;
        if len == 0 {
            return Ok(());
        }
        // SAFETY: `out_buf` was checked non-null, `len <= isize::MAX`, `data[offset..end]` is
        // validated in-bounds guest linear memory, and caller guarantees `out_buf` points to
        // `len` writable (possibly uninitialized) non-overlapping bytes.
        unsafe {
            ptr::copy_nonoverlapping(data[offset..end].as_ptr(), out_buf, len);
        }
        Ok(())
    })
}

/// Writes `len` bytes from `in_buf` into linear memory `memory_name` (defaults to `"memory"` if
/// `NULL`) at `offset`.
///
/// # Safety
/// `store` and `instance` must be valid handles. When `len > 0`, `in_buf` must point to `len`
/// readable bytes.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn wtime_instance_memory_write(
    store: *mut wtime_store_t,
    instance: *const wtime_instance_t,
    memory_name: *const c_char,
    offset: usize,
    in_buf: *const u8,
    len: usize,
) -> *mut wtime_error_t {
    ffi_err_boundary(|| {
        if store.is_null() {
            return Err("null wtime_store_t handle".to_owned());
        }
        if instance.is_null() {
            return Err("null wtime_instance_t handle".to_owned());
        }
        // SAFETY: Validated inside `read_byte_slice`.
        let src = unsafe { read_byte_slice(in_buf, len, "in_buf")? };
        let mem_name = if memory_name.is_null() {
            "memory"
        } else {
            // SAFETY: Checked non-null above.
            unsafe { read_utf8_cstr(memory_name, "memory_name")? }
        };
        // SAFETY: Checked non-null above.
        let st = unsafe { &mut (*store).inner };
        // SAFETY: Checked non-null above.
        let inst = unsafe { &(*instance).inner };
        let mem = inst
            .get_memory(&mut *st, mem_name)
            .ok_or_else(|| format!("exported memory '{mem_name}' not found"))?;
        if src.is_empty() {
            return Ok(());
        }
        mem.write(&mut *st, offset, src)
            .map_err(|err| err.to_string())
    })
}

// -----------------------------------------------------------------------------
// StoreSnapshot capture, serialization, and restore API
// -----------------------------------------------------------------------------

/// Captures a portable binary [`wtime_snapshot_t`] of `store`'s compacted GC heap, globals,
/// linear memories, tables, and weak/ephemeron entries.
///
/// # Safety
/// `store` must be a live mutable handle; `err_out` may be `NULL`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn wtime_store_capture_snapshot(
    store: *mut wtime_store_t,
    err_out: *mut *mut wtime_error_t,
) -> *mut wtime_snapshot_t {
    ffi_ptr_boundary(err_out, || {
        if store.is_null() {
            return Err("null wtime_store_t handle".to_owned());
        }
        let empty_roots: &[OwnedRooted<EqRef>] = &[];
        // SAFETY: Checked non-null above.
        let snapshot = unsafe { (*store).inner.capture_snapshot(empty_roots) }
            .map_err(|err| err.to_string())?;
        Ok(wtime_snapshot_t { inner: snapshot })
    })
}

/// Serializes `snapshot` into an owned byte buffer written to `bytes_out` (caller must free with
/// [`wtime_bytes_delete`]).
///
/// # Safety
/// `snapshot` and `bytes_out` must be valid non-null pointers.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn wtime_snapshot_to_bytes(
    snapshot: *const wtime_snapshot_t,
    bytes_out: *mut wtime_bytes_t,
) -> *mut wtime_error_t {
    if !bytes_out.is_null() {
        // SAFETY: Zero-initialize caller's buffer struct so cleanup is always safe on error.
        unsafe {
            ptr::write(
                bytes_out,
                wtime_bytes_t {
                    data: ptr::null_mut(),
                    len: 0,
                },
            );
        }
    }
    ffi_err_boundary(|| {
        if snapshot.is_null() {
            return Err("null wtime_snapshot_t handle".to_owned());
        }
        if bytes_out.is_null() {
            return Err("null bytes_out pointer".to_owned());
        }
        // SAFETY: Checked non-null above.
        let encoded = unsafe { (*snapshot).inner.to_bytes() };
        // SAFETY: Checked non-null above.
        unsafe { ptr::write(bytes_out, vec_to_wtime_bytes(encoded)) };
        Ok(())
    })
}

/// Deserializes a [`wtime_snapshot_t`] from bytes produced by [`wtime_snapshot_to_bytes`].
///
/// # Safety
/// `bytes` must point to `len` readable bytes; `err_out` may be `NULL`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn wtime_snapshot_from_bytes(
    bytes: *const u8,
    len: usize,
    err_out: *mut *mut wtime_error_t,
) -> *mut wtime_snapshot_t {
    ffi_ptr_boundary(err_out, || {
        // SAFETY: Validated inside `read_byte_slice`.
        let slice = unsafe { read_byte_slice(bytes, len, "bytes")? };
        if slice.is_empty() {
            return Err("empty store snapshot buffer".to_owned());
        }
        let snapshot = StoreSnapshot::from_bytes(slice).map_err(|err| err.to_string())?;
        Ok(wtime_snapshot_t { inner: snapshot })
    })
}

/// Restores `snapshot` into `store`, replacing its GC heap, globals, linear memories, and tables
/// while rebasing all GC heap and funcref pointers.
///
/// # Safety
/// `store` and `snapshot` must be valid live handles.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn wtime_store_restore_snapshot(
    store: *mut wtime_store_t,
    snapshot: *const wtime_snapshot_t,
) -> *mut wtime_error_t {
    ffi_err_boundary(|| {
        if store.is_null() {
            return Err("null wtime_store_t handle".to_owned());
        }
        if snapshot.is_null() {
            return Err("null wtime_snapshot_t handle".to_owned());
        }
        // SAFETY: Both handles were checked non-null above.
        let _roots = unsafe { (*store).inner.restore_snapshot(&(*snapshot).inner) }
            .map_err(|err| err.to_string())?;
        Ok(())
    })
}

/// Returns the compacted GC heap byte size recorded in `snapshot`, or `0` if `snapshot` is `NULL`.
///
/// # Safety
/// If non-null, `snapshot` must be a live handle returned by [`wtime_store_capture_snapshot`] or
/// [`wtime_snapshot_from_bytes`].
#[unsafe(no_mangle)]
pub unsafe extern "C" fn wtime_snapshot_heap_bytes(snapshot: *const wtime_snapshot_t) -> usize {
    if snapshot.is_null() {
        return 0;
    }
    catch_unwind(AssertUnwindSafe(|| {
        // SAFETY: Caller guarantees `snapshot` is live.
        unsafe { (*snapshot).inner.heap_bytes_len() }
    }))
    .unwrap_or_default()
}

/// Frees a [`wtime_snapshot_t`] handle. Safe to pass `NULL`.
///
/// # Safety
/// If non-null, `snapshot` must be a live handle returned by [`wtime_store_capture_snapshot`] or
/// [`wtime_snapshot_from_bytes`].
#[unsafe(no_mangle)]
pub unsafe extern "C" fn wtime_snapshot_delete(snapshot: *mut wtime_snapshot_t) {
    if snapshot.is_null() {
        return;
    }
    let _ = catch_unwind(AssertUnwindSafe(|| {
        // SAFETY: `snapshot` was allocated via `Box::into_raw`.
        let _ = unsafe { Box::from_raw(snapshot) };
    }));
}

// -----------------------------------------------------------------------------
// WASI Preview 1 & Component Model WASI Preview 2 / Preview 3 API
// -----------------------------------------------------------------------------

/// Creates a new [`wtime_wasi_config_t`] with zero ambient capabilities and in-memory stdio capture.
#[unsafe(no_mangle)]
pub extern "C" fn wtime_wasi_config_new() -> *mut wtime_wasi_config_t {
    match catch_unwind(|| Box::into_raw(Box::new(wtime_wasi_config_t::default()))) {
        Ok(ptr) => ptr,
        Err(_) => ptr::null_mut(),
    }
}

/// Frees a [`wtime_wasi_config_t`] handle. Safe to pass `NULL`.
///
/// # Safety
/// If non-null, `cfg` must be a live handle returned by [`wtime_wasi_config_new`].
#[unsafe(no_mangle)]
pub unsafe extern "C" fn wtime_wasi_config_delete(cfg: *mut wtime_wasi_config_t) {
    if cfg.is_null() {
        return;
    }
    let _ = catch_unwind(AssertUnwindSafe(|| {
        // SAFETY: `cfg` was allocated via `Box::into_raw` in `wtime_wasi_config_new`.
        let _ = unsafe { Box::from_raw(cfg) };
    }));
}

/// Replaces the guest CLI argument vector on `cfg`.
///
/// # Safety
/// `cfg` must be a valid handle; when `argc > 0`, `argv` must point to `argc` NUL-terminated UTF-8
/// C string pointers.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn wtime_wasi_config_set_args(
    cfg: *mut wtime_wasi_config_t,
    argv: *const *const c_char,
    argc: usize,
) -> *mut wtime_error_t {
    ffi_err_boundary(|| {
        if cfg.is_null() {
            return Err("null wtime_wasi_config_t handle".to_owned());
        }
        validate_slice_len::<*const c_char>(argc, "argv")?;
        validate_slice_len::<String>(argc, "argv")?;
        if argc > 0 && argv.is_null() {
            return Err(format!("null argv pointer passed with argc={argc}"));
        }
        let mut parsed = Vec::new();
        parsed
            .try_reserve_exact(argc)
            .map_err(|_| format!("unable to allocate storage for argc={argc} arguments"))?;
        for i in 0..argc {
            // SAFETY: Validated `argv` non-null and `i < argc`.
            let arg_ptr = unsafe { *argv.add(i) };
            // SAFETY: Validated inside `read_utf8_cstr`.
            let s = unsafe { read_utf8_cstr(arg_ptr, "argv[i]")? };
            parsed.push(s.to_owned());
        }
        // SAFETY: Checked non-null above.
        unsafe { (*cfg).args = parsed };
        Ok(())
    })
}

/// Replaces the guest environment variables on `cfg`.
///
/// # Safety
/// `cfg` must be a valid handle; when `count > 0`, `keys` and `vals` must each point to `count`
/// NUL-terminated UTF-8 C string pointers.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn wtime_wasi_config_set_env(
    cfg: *mut wtime_wasi_config_t,
    keys: *const *const c_char,
    vals: *const *const c_char,
    count: usize,
) -> *mut wtime_error_t {
    ffi_err_boundary(|| {
        if cfg.is_null() {
            return Err("null wtime_wasi_config_t handle".to_owned());
        }
        validate_slice_len::<*const c_char>(count, "keys/vals")?;
        validate_slice_len::<(String, String)>(count, "keys/vals")?;
        if count > 0 && (keys.is_null() || vals.is_null()) {
            return Err(format!("null keys/vals pointer passed with count={count}"));
        }
        let mut parsed = Vec::new();
        parsed
            .try_reserve_exact(count)
            .map_err(|_| format!("unable to allocate storage for count={count} env entries"))?;
        for i in 0..count {
            // SAFETY: Validated `keys`/`vals` non-null and `i < count`.
            let k_ptr = unsafe { *keys.add(i) };
            // SAFETY: Validated `keys`/`vals` non-null and `i < count`.
            let v_ptr = unsafe { *vals.add(i) };
            // SAFETY: Validated inside `read_utf8_cstr`.
            let k = unsafe { read_utf8_cstr(k_ptr, "keys[i]")? };
            // SAFETY: Validated inside `read_utf8_cstr`.
            let v = unsafe { read_utf8_cstr(v_ptr, "vals[i]")? };
            parsed.push((k.to_owned(), v.to_owned()));
        }
        // SAFETY: Checked non-null above.
        unsafe { (*cfg).envs = parsed };
        Ok(())
    })
}

/// Configures guest stdin, stdout, and stderr to inherit the host process stdio streams.
///
/// Individual streams can subsequently be overridden independently via
/// [`wtime_wasi_config_set_stdin`], [`wtime_wasi_config_capture_stdout`], or
/// [`wtime_wasi_config_capture_stderr`].
///
/// # Safety
/// If non-null, `cfg` must be a valid mutable handle.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn wtime_wasi_config_inherit_stdio(cfg: *mut wtime_wasi_config_t) {
    if cfg.is_null() {
        return;
    }
    let _ = catch_unwind(AssertUnwindSafe(|| {
        // SAFETY: Checked non-null above.
        let c = unsafe { &mut *cfg };
        c.stdin = StdinMode::Inherit;
        c.stdout = OutputMode::Inherit;
        c.stderr = OutputMode::Inherit;
    }));
}

/// Enables or disables in-memory capture of guest stdout on `cfg` without modifying stdin or
/// stderr.
///
/// Passing `false` discards stdout unless stdout is configured to inherit.
///
/// # Safety
/// If non-null, `cfg` must be a valid mutable handle.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn wtime_wasi_config_capture_stdout(
    cfg: *mut wtime_wasi_config_t,
    capture: bool,
) {
    if cfg.is_null() {
        return;
    }
    let _ = catch_unwind(AssertUnwindSafe(|| {
        // SAFETY: Checked non-null above.
        let c = unsafe { &mut *cfg };
        if capture {
            c.stdout = OutputMode::Capture;
        } else if c.stdout != OutputMode::Inherit {
            c.stdout = OutputMode::Null;
        }
    }));
}

/// Enables or disables in-memory capture of guest stderr on `cfg` without modifying stdin or
/// stdout.
///
/// Passing `false` discards stderr unless stderr is configured to inherit.
///
/// # Safety
/// If non-null, `cfg` must be a valid mutable handle.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn wtime_wasi_config_capture_stderr(
    cfg: *mut wtime_wasi_config_t,
    capture: bool,
) {
    if cfg.is_null() {
        return;
    }
    let _ = catch_unwind(AssertUnwindSafe(|| {
        // SAFETY: Checked non-null above.
        let c = unsafe { &mut *cfg };
        if capture {
            c.stderr = OutputMode::Capture;
        } else if c.stderr != OutputMode::Inherit {
            c.stderr = OutputMode::Null;
        }
    }));
}

/// Configures in-memory guest `stdin` bytes on `cfg` without modifying stdout or stderr.
///
/// # Safety
/// `cfg` must be a valid handle; when `len > 0`, `data` must point to `len` readable bytes.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn wtime_wasi_config_set_stdin(
    cfg: *mut wtime_wasi_config_t,
    data: *const u8,
    len: usize,
) -> *mut wtime_error_t {
    ffi_err_boundary(|| {
        if cfg.is_null() {
            return Err("null wtime_wasi_config_t handle".to_owned());
        }
        // SAFETY: Validated inside `read_byte_slice`.
        let slice = unsafe { read_byte_slice(data, len, "data")? };
        // SAFETY: Checked non-null above.
        let c = unsafe { &mut *cfg };
        c.stdin = StdinMode::Bytes(slice.to_vec());
        Ok(())
    })
}

/// Sets the initial fuel budget applied to the execution store in [`wtime_run_wasi_p1`],
/// [`wtime_run_wasi_p2_command`], and [`wtime_run_wasi_p3_command`] (requires
/// [`wtime_config_consume_fuel`] enabled on the engine).
///
/// No-op if `cfg` is `NULL`.
///
/// # Safety
/// If non-null, `cfg` must be a valid mutable handle.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn wtime_wasi_config_set_fuel(cfg: *mut wtime_wasi_config_t, fuel: u64) {
    if cfg.is_null() {
        return;
    }
    let _ = catch_unwind(AssertUnwindSafe(|| {
        // SAFETY: Checked non-null above.
        unsafe { (*cfg).fuel = Some(fuel) };
    }));
}

/// Sets the relative epoch deadline applied to the execution store in [`wtime_run_wasi_p1`],
/// [`wtime_run_wasi_p2_command`], and [`wtime_run_wasi_p3_command`] (requires
/// [`wtime_config_epoch_interruption`] enabled on the engine).
///
/// No-op if `cfg` is `NULL`.
///
/// # Safety
/// If non-null, `cfg` must be a valid mutable handle.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn wtime_wasi_config_set_epoch_deadline(
    cfg: *mut wtime_wasi_config_t,
    ticks_beyond_current: u64,
) {
    if cfg.is_null() {
        return;
    }
    let _ = catch_unwind(AssertUnwindSafe(|| {
        // SAFETY: Checked non-null above.
        unsafe { (*cfg).epoch_deadline = Some(ticks_beyond_current) };
    }));
}

/// Configures outbound networking policy for WASI Preview 2 and Preview 3 commands on `cfg`:
/// `allow == true` permits loopback connections only; `allow == false` restores default-deny.
///
/// No-op if `cfg` is `NULL`.
///
/// # Safety
/// If non-null, `cfg` must be a valid mutable handle.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn wtime_wasi_config_allow_loopback(
    cfg: *mut wtime_wasi_config_t,
    allow: bool,
) {
    if cfg.is_null() {
        return;
    }
    let _ = catch_unwind(AssertUnwindSafe(|| {
        // SAFETY: Checked non-null above.
        unsafe {
            (*cfg).net_policy = if allow {
                WasiNetPolicy::AllowLoopbackOnly
            } else {
                WasiNetPolicy::DenyAll
            };
        }
    }));
}

/// Configures outbound networking policy for WASI Preview 2 and Preview 3 commands on `cfg`:
/// `allow == true` permits outbound connections to all hosts; `allow == false` restores
/// default-deny.
///
/// No-op if `cfg` is `NULL`.
///
/// # Safety
/// If non-null, `cfg` must be a valid mutable handle.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn wtime_wasi_config_allow_all_hosts(
    cfg: *mut wtime_wasi_config_t,
    allow: bool,
) {
    if cfg.is_null() {
        return;
    }
    let _ = catch_unwind(AssertUnwindSafe(|| {
        // SAFETY: Checked non-null above.
        unsafe {
            (*cfg).net_policy = if allow {
                WasiNetPolicy::AllowAllHosts
            } else {
                WasiNetPolicy::DenyAll
            };
        }
    }));
}

/// Grants sandboxed preopened directory access mapping `host_path` at `guest_path`.
///
/// # Safety
/// `cfg` must be a valid handle; `host_path` and `guest_path` must be NUL-terminated UTF-8 strings.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn wtime_wasi_config_preopen_dir(
    cfg: *mut wtime_wasi_config_t,
    host_path: *const c_char,
    guest_path: *const c_char,
    read_only: bool,
) -> *mut wtime_error_t {
    ffi_err_boundary(|| {
        if cfg.is_null() {
            return Err("null wtime_wasi_config_t handle".to_owned());
        }
        // SAFETY: Validated inside `read_utf8_cstr`.
        let hp = unsafe { read_utf8_cstr(host_path, "host_path")? };
        // SAFETY: Validated inside `read_utf8_cstr`.
        let gp = unsafe { read_utf8_cstr(guest_path, "guest_path")? };
        if hp.is_empty() || gp.is_empty() {
            return Err("host_path and guest_path must not be empty".to_owned());
        }
        // SAFETY: Checked non-null above.
        unsafe {
            (*cfg)
                .preopens
                .push((PathBuf::from(hp), gp.to_owned(), read_only))
        };
        Ok(())
    })
}

/// Instantiates and runs a Core WASI Preview 1 module (`_start`), returning its exit code and
/// captured stdout/stderr buffers in `result_out`.
///
/// # Safety
/// `engine`, `module`, and `result_out` must be valid non-null pointers. `wasi_cfg` may be `NULL`
/// (in which case a default zero-capability capturing WASI config is used).
#[unsafe(no_mangle)]
pub unsafe extern "C" fn wtime_run_wasi_p1(
    engine: *const wtime_engine_t,
    module: *const wtime_module_t,
    wasi_cfg: *const wtime_wasi_config_t,
    result_out: *mut wtime_wasi_result_t,
) -> *mut wtime_error_t {
    if !result_out.is_null() {
        // SAFETY: Zero-initialize caller's result struct (which may be uninitialized) so cleanup
        // is always safe on error.
        unsafe {
            ptr::write(
                result_out,
                wtime_wasi_result_t {
                    exit_code: 0,
                    stdout_bytes: wtime_bytes_t {
                        data: ptr::null_mut(),
                        len: 0,
                    },
                    stderr_bytes: wtime_bytes_t {
                        data: ptr::null_mut(),
                        len: 0,
                    },
                },
            );
        }
    }
    ffi_err_boundary(|| {
        if engine.is_null() {
            return Err("null wtime_engine_t handle".to_owned());
        }
        if module.is_null() {
            return Err("null wtime_module_t handle".to_owned());
        }
        if result_out.is_null() {
            return Err("null result_out pointer".to_owned());
        }
        // SAFETY: Checked non-null above.
        let eng = unsafe { &(*engine).inner };
        // SAFETY: Checked non-null above.
        let modu = unsafe { &(*module).inner };
        let (ctx, fuel, epoch_deadline) = if wasi_cfg.is_null() {
            (wtime_wasi_config_t::default().build_ctx()?, None, None)
        } else {
            // SAFETY: Checked non-null above.
            let cfg_ref = unsafe { &*wasi_cfg };
            (cfg_ref.build_ctx()?, cfg_ref.fuel, cfg_ref.epoch_deadline)
        };

        let mut linker = Linker::<WasiHostCtx>::new(eng);
        add_wasi_p1_to_linker(&mut linker, |c| c).map_err(|err| err.to_string())?;
        let mut store = Store::new(eng, ctx);
        if let Some(budget) = fuel {
            store.set_fuel(budget).map_err(|err| err.to_string())?;
        }
        if let Some(ticks) = epoch_deadline {
            store.set_epoch_deadline(ticks);
        }
        let instance = linker
            .instantiate(&mut store, modu)
            .map_err(|err| err.to_string())?;
        let exit_code =
            run_wasi_start(&mut store, &instance, |c| c).map_err(|err| err.to_string())?;

        let stdout_bytes = vec_to_wtime_bytes(store.data().stdout_bytes());
        let stderr_bytes = vec_to_wtime_bytes(store.data().stderr_bytes());
        // SAFETY: Checked non-null above.
        unsafe {
            ptr::write(
                result_out,
                wtime_wasi_result_t {
                    exit_code,
                    stdout_bytes,
                    stderr_bytes,
                },
            );
        }
        Ok(())
    })
}

/// Compiles a WebAssembly Component Model binary into a [`wtime_component_t`].
///
/// # Safety
/// `engine` must be a live handle; `component_bytes` must point to `component_len` readable bytes.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn wtime_component_new(
    engine: *const wtime_engine_t,
    component_bytes: *const u8,
    component_len: usize,
    err_out: *mut *mut wtime_error_t,
) -> *mut wtime_component_t {
    ffi_ptr_boundary(err_out, || {
        if engine.is_null() {
            return Err("null wtime_engine_t handle".to_owned());
        }
        // SAFETY: Validated inside `read_byte_slice`.
        let bytes = unsafe { read_byte_slice(component_bytes, component_len, "component_bytes")? };
        if bytes.is_empty() {
            return Err("empty WebAssembly component buffer".to_owned());
        }
        // SAFETY: Checked non-null above.
        let eng = unsafe { &(*engine).inner };
        let comp = NativeComponent::from_binary(eng, bytes).map_err(|err| err.to_string())?;
        Ok(wtime_component_t { inner: comp })
    })
}

/// Serializes a compiled [`wtime_component_t`] and all of its embedded core modules into a
/// self-contained precompiled `.cwasm` bundle (`WTCMP01\0`) written to `bytes_out` (caller must
/// free with [`wtime_bytes_delete`]).
///
/// # Safety
/// `component` and `bytes_out` must be valid non-null pointers.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn wtime_component_serialize(
    component: *const wtime_component_t,
    bytes_out: *mut wtime_bytes_t,
) -> *mut wtime_error_t {
    if !bytes_out.is_null() {
        // SAFETY: Zero-initialize caller's buffer struct so cleanup is always safe on error.
        unsafe {
            ptr::write(
                bytes_out,
                wtime_bytes_t {
                    data: ptr::null_mut(),
                    len: 0,
                },
            );
        }
    }
    ffi_err_boundary(|| {
        if component.is_null() {
            return Err("null wtime_component_t handle".to_owned());
        }
        if bytes_out.is_null() {
            return Err("null bytes_out pointer".to_owned());
        }
        // SAFETY: Checked non-null above.
        let serialized =
            unsafe { (*component).inner.serialize() }.map_err(|err| err.to_string())?;
        // SAFETY: Checked non-null above.
        unsafe { ptr::write(bytes_out, vec_to_wtime_bytes(serialized)) };
        Ok(())
    })
}

/// Deserializes a precompiled `.cwasm` component bundle produced by [`wtime_component_serialize`]
/// without invoking the AOT compiler.
///
/// # Safety
/// `engine` must be a live handle; `cwasm_bytes` must point to `cwasm_len` readable bytes
/// containing a trusted precompiled component bundle produced by a compatible `wtime` build.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn wtime_component_deserialize(
    engine: *const wtime_engine_t,
    cwasm_bytes: *const u8,
    cwasm_len: usize,
    err_out: *mut *mut wtime_error_t,
) -> *mut wtime_component_t {
    ffi_ptr_boundary(err_out, || {
        if engine.is_null() {
            return Err("null wtime_engine_t handle".to_owned());
        }
        // SAFETY: Validated inside `read_byte_slice`.
        let bytes = unsafe { read_byte_slice(cwasm_bytes, cwasm_len, "cwasm_bytes")? };
        if bytes.is_empty() {
            return Err("empty precompiled component buffer".to_owned());
        }
        // SAFETY: Checked non-null above; caller upholds native artifact trust contract.
        let eng = unsafe { &(*engine).inner };
        let bundle =
            unsafe { PrecompiledBundle::deserialize(eng, bytes) }.map_err(|err| err.to_string())?;
        let comp =
            NativeComponent::from_precompiled_bundle(eng, bundle).map_err(|err| err.to_string())?;
        Ok(wtime_component_t { inner: comp })
    })
}

/// Frees a [`wtime_component_t`] handle. Safe to pass `NULL`.
///
/// # Safety
/// If non-null, `component` must be a live handle returned by [`wtime_component_new`] or
/// [`wtime_component_deserialize`].
#[unsafe(no_mangle)]
pub unsafe extern "C" fn wtime_component_delete(component: *mut wtime_component_t) {
    if component.is_null() {
        return;
    }
    let _ = catch_unwind(AssertUnwindSafe(|| {
        // SAFETY: `component` was allocated via `Box::into_raw`.
        let _ = unsafe { Box::from_raw(component) };
    }));
}

/// Instantiates and runs a Component Model WASI Preview 2 command (`wasi:cli/run@0.2.x`),
/// returning its exit code and captured stdout/stderr buffers in `result_out`.
///
/// # Safety
/// `engine`, `component`, and `result_out` must be valid non-null pointers. `wasi_cfg` may be
/// `NULL` (default zero-capability capturing WASI config).
#[unsafe(no_mangle)]
pub unsafe extern "C" fn wtime_run_wasi_p2_command(
    engine: *const wtime_engine_t,
    component: *const wtime_component_t,
    wasi_cfg: *const wtime_wasi_config_t,
    result_out: *mut wtime_wasi_result_t,
) -> *mut wtime_error_t {
    if !result_out.is_null() {
        // SAFETY: Zero-initialize caller's result struct (which may be uninitialized) so cleanup
        // is always safe on error.
        unsafe {
            ptr::write(
                result_out,
                wtime_wasi_result_t {
                    exit_code: 0,
                    stdout_bytes: wtime_bytes_t {
                        data: ptr::null_mut(),
                        len: 0,
                    },
                    stderr_bytes: wtime_bytes_t {
                        data: ptr::null_mut(),
                        len: 0,
                    },
                },
            );
        }
    }
    ffi_err_boundary(|| {
        if engine.is_null() {
            return Err("null wtime_engine_t handle".to_owned());
        }
        if component.is_null() {
            return Err("null wtime_component_t handle".to_owned());
        }
        if result_out.is_null() {
            return Err("null result_out pointer".to_owned());
        }
        // SAFETY: Checked non-null above.
        let eng = unsafe { &(*engine).inner };
        // SAFETY: Checked non-null above.
        let comp = unsafe { &(*component).inner };
        let (ctx, fuel, epoch_deadline, net_policy) = if wasi_cfg.is_null() {
            (
                wtime_wasi_config_t::default().build_ctx()?,
                None,
                None,
                WasiNetPolicy::DenyAll,
            )
        } else {
            // SAFETY: Checked non-null above.
            let cfg_ref = unsafe { &*wasi_cfg };
            (
                cfg_ref.build_ctx()?,
                cfg_ref.fuel,
                cfg_ref.epoch_deadline,
                cfg_ref.net_policy.clone(),
            )
        };

        let mut linker = NativeComponentLinker::<WasiHostCtx>::new(eng);
        add_wasi_p2_with_config_to_linker(
            &mut linker,
            WasiP2Config::new().with_net_policy(net_policy),
            |c| c,
        )
        .map_err(|err| err.to_string())?;
        let mut store = Store::new(eng, ctx);
        if let Some(budget) = fuel {
            store.set_fuel(budget).map_err(|err| err.to_string())?;
        }
        if let Some(ticks) = epoch_deadline {
            store.set_epoch_deadline(ticks);
        }
        let instance = linker
            .instantiate(&mut store, comp)
            .map_err(|err| err.to_string())?;
        let exit_code =
            run_wasi_p2_command(&mut store, &instance, |c| c).map_err(|err| err.to_string())?;

        let stdout_bytes = vec_to_wtime_bytes(store.data().stdout_bytes());
        let stderr_bytes = vec_to_wtime_bytes(store.data().stderr_bytes());
        // SAFETY: Checked non-null above.
        unsafe {
            ptr::write(
                result_out,
                wtime_wasi_result_t {
                    exit_code,
                    stdout_bytes,
                    stderr_bytes,
                },
            );
        }
        Ok(())
    })
}

/// Instantiates and runs a Component Model WASI Preview 3 async command (`wasi:cli/run@0.3.x`)
/// on a managed [`AsyncComponentRuntime`], returning its exit code and captured stdout/stderr
/// buffers in `result_out`.
///
/// # Safety
/// `engine`, `component`, and `result_out` must be valid non-null pointers. `wasi_cfg` may be
/// `NULL` (default zero-capability capturing WASI config).
#[unsafe(no_mangle)]
pub unsafe extern "C" fn wtime_run_wasi_p3_command(
    engine: *const wtime_engine_t,
    component: *const wtime_component_t,
    wasi_cfg: *const wtime_wasi_config_t,
    result_out: *mut wtime_wasi_result_t,
) -> *mut wtime_error_t {
    if !result_out.is_null() {
        // SAFETY: Zero-initialize caller's result struct (which may be uninitialized) so cleanup
        // is always safe on error.
        unsafe {
            ptr::write(
                result_out,
                wtime_wasi_result_t {
                    exit_code: 0,
                    stdout_bytes: wtime_bytes_t {
                        data: ptr::null_mut(),
                        len: 0,
                    },
                    stderr_bytes: wtime_bytes_t {
                        data: ptr::null_mut(),
                        len: 0,
                    },
                },
            );
        }
    }
    ffi_err_boundary(|| {
        if engine.is_null() {
            return Err("null wtime_engine_t handle".to_owned());
        }
        if component.is_null() {
            return Err("null wtime_component_t handle".to_owned());
        }
        if result_out.is_null() {
            return Err("null result_out pointer".to_owned());
        }
        // SAFETY: Checked non-null above.
        let eng = unsafe { &(*engine).inner };
        // SAFETY: Checked non-null above.
        let comp = unsafe { &(*component).inner };
        let (ctx, fuel, epoch_deadline, net_policy) = if wasi_cfg.is_null() {
            (
                wtime_wasi_config_t::default().build_ctx()?,
                None,
                None,
                WasiNetPolicy::DenyAll,
            )
        } else {
            // SAFETY: Checked non-null above.
            let cfg_ref = unsafe { &*wasi_cfg };
            (
                cfg_ref.build_ctx()?,
                cfg_ref.fuel,
                cfg_ref.epoch_deadline,
                cfg_ref.net_policy.clone(),
            )
        };

        let mut linker = NativeComponentLinker::<WasiHostCtx>::new(eng);
        add_wasi_p3_with_config_to_linker(
            &mut linker,
            WasiP2Config::new().with_net_policy(net_policy),
            |c| c,
        )
        .map_err(|err| err.to_string())?;
        let mut store = Store::new(eng, ctx);
        if let Some(budget) = fuel {
            store.set_fuel(budget).map_err(|err| err.to_string())?;
        }
        if let Some(ticks) = epoch_deadline {
            store.set_epoch_deadline(ticks);
        }
        let instance = linker
            .instantiate(&mut store, comp)
            .map_err(|err| err.to_string())?;
        let rt = AsyncComponentRuntime::new();
        let exit_code = rt
            .block_on(run_wasi_p3_command_async(&mut store, &instance, |c| c))
            .map_err(|err| err.to_string())?;

        let stdout_bytes = vec_to_wtime_bytes(store.data().stdout_bytes());
        let stderr_bytes = vec_to_wtime_bytes(store.data().stderr_bytes());
        // SAFETY: Checked non-null above.
        unsafe {
            ptr::write(
                result_out,
                wtime_wasi_result_t {
                    exit_code,
                    stdout_bytes,
                    stderr_bytes,
                },
            );
        }
        Ok(())
    })
}

// -----------------------------------------------------------------------------
// WASI HTTP Server API (auto-dispatches WASI Preview 2 & Preview 3 handlers)
// -----------------------------------------------------------------------------

fn component_exports_interface(component: &NativeComponent, interface: &str) -> bool {
    for section in &component.decoded().sections {
        if let DecodedSection::Exports(exports) = section {
            for exp in exports {
                if exp.sort == Sort::Instance
                    && (exp.name.name == interface
                        || semver_interfaces_compatible(interface, &exp.name.name))
                {
                    return true;
                }
            }
        }
    }
    false
}

/// Creates a default [`wtime_http_config_t`].
#[unsafe(no_mangle)]
pub extern "C" fn wtime_http_config_new() -> *mut wtime_http_config_t {
    match catch_unwind(|| Box::into_raw(Box::new(wtime_http_config_t::default()))) {
        Ok(ptr) => ptr,
        Err(_) => ptr::null_mut(),
    }
}

/// Frees a [`wtime_http_config_t`] handle. Safe to pass `NULL`.
///
/// # Safety
/// If non-null, `cfg` must be a live handle returned by [`wtime_http_config_new`].
#[unsafe(no_mangle)]
pub unsafe extern "C" fn wtime_http_config_delete(cfg: *mut wtime_http_config_t) {
    if cfg.is_null() {
        return;
    }
    let _ = catch_unwind(AssertUnwindSafe(|| {
        // SAFETY: `cfg` was allocated via `Box::into_raw` in `wtime_http_config_new`.
        let _ = unsafe { Box::from_raw(cfg) };
    }));
}

/// Sets the TCP bind address (`HOST:PORT`, e.g. `"127.0.0.1:0"`) on `cfg`.
///
/// # Safety
/// `cfg` and `addr_utf8` must be valid non-null pointers.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn wtime_http_config_set_bind_addr(
    cfg: *mut wtime_http_config_t,
    addr_utf8: *const c_char,
) -> *mut wtime_error_t {
    ffi_err_boundary(|| {
        if cfg.is_null() {
            return Err("null wtime_http_config_t handle".to_owned());
        }
        // SAFETY: Validated inside `read_utf8_cstr`.
        let addr = unsafe { read_utf8_cstr(addr_utf8, "addr_utf8")? };
        if addr.is_empty() {
            return Err("bind address must not be empty".to_owned());
        }
        // SAFETY: Checked non-null above.
        unsafe { (*cfg).bind_addr = addr.to_owned() };
        Ok(())
    })
}

/// Sets the worker thread count on `cfg` (`0` = auto-detect host CPUs). No-op if `cfg` is `NULL`.
///
/// # Safety
/// If non-null, `cfg` must be a live handle returned by [`wtime_http_config_new`].
#[unsafe(no_mangle)]
pub unsafe extern "C" fn wtime_http_config_set_workers(
    cfg: *mut wtime_http_config_t,
    workers: usize,
) {
    if cfg.is_null() {
        return;
    }
    let _ = catch_unwind(AssertUnwindSafe(|| {
        // SAFETY: Checked non-null above.
        unsafe { (*cfg).workers = workers };
    }));
}

/// Sets the per-request WebAssembly fuel budget (`0` = unlimited). No-op if `cfg` is `NULL`.
///
/// # Safety
/// If non-null, `cfg` must be a live handle returned by [`wtime_http_config_new`].
#[unsafe(no_mangle)]
pub unsafe extern "C" fn wtime_http_config_set_max_fuel(
    cfg: *mut wtime_http_config_t,
    max_fuel: u64,
) {
    if cfg.is_null() {
        return;
    }
    let _ = catch_unwind(AssertUnwindSafe(|| {
        // SAFETY: Checked non-null above.
        unsafe { (*cfg).max_fuel = if max_fuel == 0 { None } else { Some(max_fuel) } };
    }));
}

/// Sets the per-request epoch preemption timeout in milliseconds (`0` = disabled). No-op if `cfg`
/// is `NULL`.
///
/// # Safety
/// If non-null, `cfg` must be a live handle returned by [`wtime_http_config_new`].
#[unsafe(no_mangle)]
pub unsafe extern "C" fn wtime_http_config_set_epoch_timeout_ms(
    cfg: *mut wtime_http_config_t,
    timeout_ms: u64,
) {
    if cfg.is_null() {
        return;
    }
    let _ = catch_unwind(AssertUnwindSafe(|| {
        // SAFETY: Checked non-null above.
        unsafe {
            (*cfg).epoch_timeout = if timeout_ms == 0 {
                None
            } else {
                Some(Duration::from_millis(timeout_ms))
            };
        }
    }));
}

/// Sets the graceful shutdown drain timeout in milliseconds. No-op if `cfg` is `NULL`.
///
/// # Safety
/// If non-null, `cfg` must be a live handle returned by [`wtime_http_config_new`].
#[unsafe(no_mangle)]
pub unsafe extern "C" fn wtime_http_config_set_shutdown_timeout_ms(
    cfg: *mut wtime_http_config_t,
    timeout_ms: u64,
) {
    if cfg.is_null() {
        return;
    }
    let _ = catch_unwind(AssertUnwindSafe(|| {
        // SAFETY: Checked non-null above.
        unsafe { (*cfg).shutdown_timeout = Duration::from_millis(timeout_ms) };
    }));
}

/// Enables or disables HTTP/2 (`h2c` / ALPN `h2`) on `cfg`. No-op if `cfg` is `NULL`.
///
/// # Safety
/// If non-null, `cfg` must be a live handle returned by [`wtime_http_config_new`].
#[unsafe(no_mangle)]
pub unsafe extern "C" fn wtime_http_config_set_enable_http2(
    cfg: *mut wtime_http_config_t,
    enable: bool,
) {
    if cfg.is_null() {
        return;
    }
    let _ = catch_unwind(AssertUnwindSafe(|| {
        // SAFETY: Checked non-null above.
        unsafe { (*cfg).enable_http2 = enable };
    }));
}

/// Deep-copies WASI sandbox settings from `wasi_cfg` into `cfg` (or resets to default if `NULL`).
///
/// # Safety
/// `cfg` must be a valid non-null handle; `wasi_cfg` may be `NULL`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn wtime_http_config_set_wasi(
    cfg: *mut wtime_http_config_t,
    wasi_cfg: *const wtime_wasi_config_t,
) -> *mut wtime_error_t {
    ffi_err_boundary(|| {
        if cfg.is_null() {
            return Err("null wtime_http_config_t handle".to_owned());
        }
        let cloned = if wasi_cfg.is_null() {
            wtime_wasi_config_t::default()
        } else {
            // SAFETY: Checked non-null above.
            unsafe { (*wasi_cfg).clone() }
        };
        // SAFETY: Checked non-null above.
        unsafe { (*cfg).wasi = cloned };
        Ok(())
    })
}

fn prepare_http_server_parts(
    component: &NativeComponent,
    cfg: &wtime_http_config_t,
) -> Result<(bool, TcpListener), String> {
    let is_p3_http = component_exports_interface(component, WASI_P3_HTTP_HANDLER);
    let is_p2_http = component_exports_interface(component, WASI_HTTP_INCOMING_HANDLER);
    if !is_p3_http && !is_p2_http {
        return Err(format!(
            "component does not export '{WASI_HTTP_INCOMING_HANDLER}' (0.2.x) or '{WASI_P3_HTTP_HANDLER}' (0.3.x)"
        ));
    }
    // Validate preopens & sandbox upfront before binding the listener.
    let _ = cfg.wasi.build_ctx()?;
    let listener = TcpListener::bind(&cfg.bind_addr)
        .map_err(|err| format!("failed to bind '{}': {err}", cfg.bind_addr))?;
    Ok((is_p3_http, listener))
}

fn run_http_server_loop(
    engine: &Engine,
    component: &NativeComponent,
    is_p3_http: bool,
    listener: TcpListener,
    cfg: wtime_http_config_t,
    shutdown: Arc<AtomicBool>,
) -> Result<(), String> {
    let wasi_template = cfg.wasi;
    let wasi_p2_cfg = WasiP2Config::new().with_net_policy(wasi_template.net_policy.clone());
    let server_cfg = HttpServerConfig {
        wasi_config: wasi_p2_cfg,
        workers: cfg.workers,
        enable_http2: cfg.enable_http2,
        shutdown: Some(shutdown),
        max_fuel: cfg.max_fuel,
        epoch_timeout: cfg.epoch_timeout,
        shutdown_timeout: cfg.shutdown_timeout,
        ..HttpServerConfig::default()
    };
    if is_p3_http {
        serve_wasi_p3_http_fallible(engine, component, listener, server_cfg, move || {
            wasi_template
                .build_ctx()
                .map_err(|msg| component_err(ComponentError::canon(msg)))
        })
        .map_err(|err| err.to_string())
    } else {
        serve_wasi_http_fallible(engine, component, listener, server_cfg, move || {
            wasi_template
                .build_ctx()
                .map_err(|msg| component_err(ComponentError::canon(msg)))
        })
        .map_err(|err| err.to_string())
    }
}

/// Starts a non-blocking WASI HTTP server on a background thread (auto-dispatching Preview 2 or
/// Preview 3 HTTP handler components).
///
/// # Safety
/// `engine` and `component` must be valid non-null handles; `http_cfg` and `err_out` may be `NULL`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn wtime_http_server_start(
    engine: *const wtime_engine_t,
    component: *const wtime_component_t,
    http_cfg: *const wtime_http_config_t,
    err_out: *mut *mut wtime_error_t,
) -> *mut wtime_http_server_t {
    ffi_ptr_boundary(err_out, || {
        if engine.is_null() {
            return Err("null wtime_engine_t handle".to_owned());
        }
        if component.is_null() {
            return Err("null wtime_component_t handle".to_owned());
        }
        // SAFETY: Checked non-null above.
        let eng = unsafe { (*engine).inner.clone() };
        // SAFETY: Checked non-null above.
        let comp = unsafe { (*component).inner.clone() };
        let cfg = if http_cfg.is_null() {
            wtime_http_config_t::default()
        } else {
            // SAFETY: Checked non-null above.
            unsafe { (*http_cfg).clone() }
        };

        let (is_p3_http, listener) = prepare_http_server_parts(&comp, &cfg)?;
        let port = listener
            .local_addr()
            .map_err(|err| format!("failed to query listener address: {err}"))?
            .port();
        let shutdown = Arc::new(AtomicBool::new(false));
        let shutdown_bg = Arc::clone(&shutdown);
        let handle = thread::Builder::new()
            .name("wtime-c-http-server".to_owned())
            .spawn(move || {
                run_http_server_loop(&eng, &comp, is_p3_http, listener, cfg, shutdown_bg)
            })
            .map_err(|err| format!("failed to spawn HTTP server thread: {err}"))?;

        Ok(wtime_http_server_t {
            port,
            shutdown,
            join_handle: Mutex::new(Some(handle)),
        })
    })
}

/// Returns the bound local TCP port of `server`, or `0` if `server` is `NULL`.
///
/// # Safety
/// If non-null, `server` must be a live handle returned by [`wtime_http_server_start`].
#[unsafe(no_mangle)]
pub unsafe extern "C" fn wtime_http_server_port(server: *const wtime_http_server_t) -> u16 {
    if server.is_null() {
        return 0;
    }
    // SAFETY: Caller guarantees `server` is a live handle.
    unsafe { (*server).port }
}

/// Signals `server` to stop accepting new connections, drains active requests, and joins the
/// background server thread. Safe to call more than once.
///
/// # Safety
/// `server` must be a valid non-null handle returned by [`wtime_http_server_start`].
#[unsafe(no_mangle)]
pub unsafe extern "C" fn wtime_http_server_shutdown(
    server: *mut wtime_http_server_t,
) -> *mut wtime_error_t {
    ffi_err_boundary(|| {
        if server.is_null() {
            return Err("null wtime_http_server_t handle".to_owned());
        }
        // SAFETY: Checked non-null above.
        let srv = unsafe { &*server };
        srv.shutdown.store(true, Ordering::Release);
        let handle = srv
            .join_handle
            .lock()
            .map_err(|_| "HTTP server state lock poisoned".to_owned())?
            .take();
        if let Some(h) = handle {
            match h.join() {
                Ok(res) => res?,
                Err(payload) => return Err(panic_payload_to_string(payload)),
            }
        }
        Ok(())
    })
}

/// Shuts down `server` (if still running) and frees its handle. Safe to pass `NULL`.
///
/// # Safety
/// If non-null, `server` must be a live handle returned by [`wtime_http_server_start`].
#[unsafe(no_mangle)]
pub unsafe extern "C" fn wtime_http_server_delete(server: *mut wtime_http_server_t) {
    if server.is_null() {
        return;
    }
    let _ = catch_unwind(AssertUnwindSafe(|| {
        // SAFETY: `server` was allocated via `Box::into_raw` in `wtime_http_server_start`.
        let boxed = unsafe { Box::from_raw(server) };
        boxed.shutdown.store(true, Ordering::Release);
        if let Ok(mut guard) = boxed.join_handle.lock()
            && let Some(h) = guard.take()
        {
            let _ = h.join();
        }
    }));
}

/// Blocking convenience entrypoint serving a WASI HTTP Preview 2 or Preview 3 component on the
/// calling thread until `SIGINT`/`SIGTERM` is received.
///
/// # Safety
/// `engine` and `component` must be valid non-null handles; `http_cfg` may be `NULL`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn wtime_serve_wasi_http(
    engine: *const wtime_engine_t,
    component: *const wtime_component_t,
    http_cfg: *const wtime_http_config_t,
) -> *mut wtime_error_t {
    ffi_err_boundary(|| {
        if engine.is_null() {
            return Err("null wtime_engine_t handle".to_owned());
        }
        if component.is_null() {
            return Err("null wtime_component_t handle".to_owned());
        }
        // SAFETY: Checked non-null above.
        let eng = unsafe { &(*engine).inner };
        // SAFETY: Checked non-null above.
        let comp = unsafe { &(*component).inner };
        let cfg = if http_cfg.is_null() {
            wtime_http_config_t::default()
        } else {
            // SAFETY: Checked non-null above.
            unsafe { (*http_cfg).clone() }
        };
        let (is_p3_http, listener) = prepare_http_server_parts(comp, &cfg)?;
        let shutdown = Arc::new(AtomicBool::new(false));
        let _sig = ShutdownSignal::install_with_flag(Arc::clone(&shutdown))
            .map_err(|err| format!("failed to install shutdown signal: {err}"))?;
        run_http_server_loop(eng, comp, is_p3_http, listener, cfg, shutdown)
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn defensive_null_and_invalid_input_checks() {
        // SAFETY: Exercises NULL safety and invalid UTF-8 checks on FFI entry points.
        unsafe {
            let ver = CStr::from_ptr(wtime_version()).to_str().unwrap();
            assert_eq!(ver, env!("CARGO_PKG_VERSION"));
            assert_eq!(
                CStr::from_ptr(wtime_error_message(ptr::null()))
                    .to_str()
                    .unwrap(),
                ""
            );

            // Null deletes must be safe no-ops.
            wtime_error_delete(ptr::null_mut());
            wtime_bytes_delete(ptr::null_mut());
            wtime_wasi_result_delete(ptr::null_mut());
            wtime_config_delete(ptr::null_mut());
            wtime_engine_delete(ptr::null_mut());
            wtime_store_delete(ptr::null_mut());
            wtime_module_delete(ptr::null_mut());
            wtime_instance_delete(ptr::null_mut());
            wtime_wasi_config_delete(ptr::null_mut());
            wtime_component_delete(ptr::null_mut());

            // Null engine rejected cleanly with structured error.
            let mut err: *mut wtime_error_t = ptr::null_mut();
            let store = wtime_store_new(ptr::null(), &mut err);
            assert!(store.is_null());
            assert!(!err.is_null());
            let msg = CStr::from_ptr(wtime_error_message(err)).to_str().unwrap();
            assert!(msg.contains("null wtime_engine_t"));
            wtime_error_delete(err);

            // Invalid UTF-8 rejected cleanly.
            let cfg = wtime_config_new();
            let bad_utf8: [u8; 3] = [0xff, 0xfe, 0x00];
            let err2 = wtime_config_artifact_cache_dir(cfg, bad_utf8.as_ptr().cast());
            assert!(!err2.is_null());
            let msg2 = CStr::from_ptr(wtime_error_message(err2)).to_str().unwrap();
            assert!(msg2.contains("UTF-8"));
            wtime_error_delete(err2);
            wtime_config_delete(cfg);

            // Double wtime_bytes_delete is safe because first call zeroes data/len.
            let mut b = vec_to_wtime_bytes(b"hello".to_vec());
            assert_eq!(b.len, 5);
            wtime_bytes_delete(&mut b);
            assert!(b.data.is_null());
            assert_eq!(b.len, 0);
            wtime_bytes_delete(&mut b);
        }
    }

    #[test]
    fn rejects_impossible_c_lengths_without_ub_or_abort() {
        // SAFETY: Passes non-null dummy pointers with impossible C lengths; FFI must reject
        // lengths exceeding `isize::MAX / size_of::<T>()` before touching the pointers.
        unsafe {
            let mut err: *mut wtime_error_t = ptr::null_mut();
            let engine = wtime_engine_new(ptr::null(), &mut err);
            assert!(err.is_null() && !engine.is_null());

            let dummy_byte: u8 = 0;
            let too_big_bytes = (isize::MAX as usize) + 1;
            let mod_ptr = wtime_module_new(engine, &dummy_byte, too_big_bytes, &mut err);
            assert!(mod_ptr.is_null() && !err.is_null());
            assert!(
                CStr::from_ptr(wtime_error_message(err))
                    .to_str()
                    .unwrap()
                    .contains("exceeds maximum")
            );
            wtime_error_delete(err);

            err = ptr::null_mut();
            let comp_ptr = wtime_component_new(engine, &dummy_byte, usize::MAX, &mut err);
            assert!(comp_ptr.is_null() && !err.is_null());
            assert!(
                CStr::from_ptr(wtime_error_message(err))
                    .to_str()
                    .unwrap()
                    .contains("exceeds maximum")
            );
            wtime_error_delete(err);

            let wasi_cfg = wtime_wasi_config_new();
            assert!(!wasi_cfg.is_null());
            let err_stdin = wtime_wasi_config_set_stdin(wasi_cfg, &dummy_byte, too_big_bytes);
            assert!(!err_stdin.is_null());
            wtime_error_delete(err_stdin);

            let dummy_cstr_ptr: *const c_char = EMPTY_CSTR.as_ptr().cast();
            let too_big_ptrs = (isize::MAX as usize) / std::mem::size_of::<*const c_char>() + 1;
            let err_args = wtime_wasi_config_set_args(wasi_cfg, &dummy_cstr_ptr, too_big_ptrs);
            assert!(!err_args.is_null());
            wtime_error_delete(err_args);

            let err_env =
                wtime_wasi_config_set_env(wasi_cfg, &dummy_cstr_ptr, &dummy_cstr_ptr, too_big_ptrs);
            assert!(!err_env.is_null());
            wtime_error_delete(err_env);
            wtime_wasi_config_delete(wasi_cfg);

            // Minimal valid module with exported `add(i32, i32) -> i32` and 1-page `memory`.
            let minimal_wasm: &[u8] = &[
                0x00, 0x61, 0x73, 0x6d, 0x01, 0x00, 0x00, 0x00, // magic + version
                0x01, 0x07, 0x01, 0x60, 0x02, 0x7f, 0x7f, 0x01,
                0x7f, // type (i32, i32) -> i32
                0x03, 0x02, 0x01, 0x00, // func 0 -> type 0
                0x05, 0x03, 0x01, 0x00, 0x01, // memory 1 page
                0x07, 0x10, 0x02, // 2 exports
                0x03, b'a', b'd', b'd', 0x00, 0x00, // export "add" func 0
                0x06, b'm', b'e', b'm', b'o', b'r', b'y', 0x02, 0x00, // export "memory" mem 0
                0x0a, 0x09, 0x01, 0x07, 0x00, 0x20, 0x00, 0x20, 0x01, 0x6a, 0x0b, // a + b
            ];
            let modu =
                wtime_module_new(engine, minimal_wasm.as_ptr(), minimal_wasm.len(), &mut err);
            assert!(err.is_null() && !modu.is_null());
            let store = wtime_store_new(engine, &mut err);
            assert!(err.is_null() && !store.is_null());
            let inst = wtime_instance_new(store, modu, &mut err);
            assert!(err.is_null() && !inst.is_null());

            let add_name = CString::new("add").unwrap();
            let dummy_val = wtime_val_t {
                kind: WTIME_I32,
                of: wtime_val_union_t { i32: 1 },
            };
            let too_big_vals = (isize::MAX as usize) / std::mem::size_of::<wtime_val_t>() + 1;
            let err_p = wtime_instance_call(
                store,
                inst,
                add_name.as_ptr(),
                &dummy_val,
                too_big_vals,
                ptr::null_mut(),
                0,
            );
            assert!(!err_p.is_null());
            wtime_error_delete(err_p);

            let mut uninit_res = std::mem::MaybeUninit::<wtime_val_t>::uninit();
            let err_r = wtime_instance_call(
                store,
                inst,
                add_name.as_ptr(),
                &dummy_val,
                0,
                uninit_res.as_mut_ptr(),
                too_big_vals,
            );
            assert!(!err_r.is_null());
            wtime_error_delete(err_r);

            // Valid call into explicitly uninitialized MaybeUninit result slot (must not UB).
            let params = [
                wtime_val_t {
                    kind: WTIME_I32,
                    of: wtime_val_union_t { i32: 11 },
                },
                wtime_val_t {
                    kind: WTIME_I32,
                    of: wtime_val_union_t { i32: 31 },
                },
            ];
            let err_ok = wtime_instance_call(
                store,
                inst,
                add_name.as_ptr(),
                params.as_ptr(),
                params.len(),
                uninit_res.as_mut_ptr(),
                1,
            );
            assert!(err_ok.is_null());
            let out_val = uninit_res.assume_init();
            assert_eq!(out_val.kind, WTIME_I32);
            assert_eq!(out_val.of.i32, 42);

            // Impossible memory read/write lengths rejected cleanly.
            let mut uninit_buf = [std::mem::MaybeUninit::<u8>::uninit(); 4];
            let err_mr = wtime_instance_memory_read(
                store,
                inst,
                ptr::null(),
                0,
                uninit_buf.as_mut_ptr().cast::<u8>(),
                too_big_bytes,
            );
            assert!(!err_mr.is_null());
            wtime_error_delete(err_mr);

            let err_mw = wtime_instance_memory_write(
                store,
                inst,
                ptr::null(),
                0,
                &dummy_byte,
                too_big_bytes,
            );
            assert!(!err_mw.is_null());
            wtime_error_delete(err_mw);

            // Valid write + read into explicitly uninitialized MaybeUninit byte buffer.
            let bytes = *b"abcd";
            let err_w = wtime_instance_memory_write(
                store,
                inst,
                ptr::null(),
                16,
                bytes.as_ptr(),
                bytes.len(),
            );
            assert!(err_w.is_null());
            let err_read = wtime_instance_memory_read(
                store,
                inst,
                ptr::null(),
                16,
                uninit_buf.as_mut_ptr().cast::<u8>(),
                uninit_buf.len(),
            );
            assert!(err_read.is_null());
            let read_bytes = [
                uninit_buf[0].assume_init(),
                uninit_buf[1].assume_init(),
                uninit_buf[2].assume_init(),
                uninit_buf[3].assume_init(),
            ];
            assert_eq!(read_bytes, bytes);

            wtime_instance_delete(inst);
            wtime_store_delete(store);
            wtime_module_delete(modu);
            wtime_engine_delete(engine);
        }
    }

    #[test]
    fn wasi_stdio_streams_and_fuel_configure_independently() {
        // SAFETY: Exercises valid config pointers returned by `wtime_wasi_config_new`.
        unsafe {
            let cfg = wtime_wasi_config_new();
            assert!(!cfg.is_null());
            assert_eq!((*cfg).stdin, StdinMode::Null);
            assert_eq!((*cfg).stdout, OutputMode::Capture);
            assert_eq!((*cfg).stderr, OutputMode::Capture);
            assert_eq!((*cfg).fuel, None);

            // Inheriting stdio sets all three streams to Inherit.
            wtime_wasi_config_inherit_stdio(cfg);
            assert_eq!((*cfg).stdin, StdinMode::Inherit);
            assert_eq!((*cfg).stdout, OutputMode::Inherit);
            assert_eq!((*cfg).stderr, OutputMode::Inherit);

            // Overriding stdin must NOT disconnect inherited stdout or stderr.
            let input = b"hello";
            let err = wtime_wasi_config_set_stdin(cfg, input.as_ptr(), input.len());
            assert!(err.is_null());
            assert_eq!((*cfg).stdin, StdinMode::Bytes(input.to_vec()));
            assert_eq!((*cfg).stdout, OutputMode::Inherit);
            assert_eq!((*cfg).stderr, OutputMode::Inherit);

            // Capturing stdout must NOT disconnect inherited stderr or buffered stdin.
            wtime_wasi_config_capture_stdout(cfg, true);
            assert_eq!((*cfg).stdin, StdinMode::Bytes(input.to_vec()));
            assert_eq!((*cfg).stdout, OutputMode::Capture);
            assert_eq!((*cfg).stderr, OutputMode::Inherit);

            // Disabling stdout capture discards stdout while leaving stderr inherited.
            wtime_wasi_config_capture_stdout(cfg, false);
            assert_eq!((*cfg).stdout, OutputMode::Null);
            assert_eq!((*cfg).stderr, OutputMode::Inherit);

            // Disabling stderr capture while inherited preserves Inherit per C API contract.
            wtime_wasi_config_capture_stderr(cfg, false);
            assert_eq!((*cfg).stderr, OutputMode::Inherit);

            // Enabling stderr capture switches only stderr.
            wtime_wasi_config_capture_stderr(cfg, true);
            assert_eq!((*cfg).stdout, OutputMode::Null);
            assert_eq!((*cfg).stderr, OutputMode::Capture);

            // Setting fuel stores the budget (and NULL is a safe no-op).
            wtime_wasi_config_set_fuel(ptr::null_mut(), 999);
            wtime_wasi_config_set_fuel(cfg, 50_000);
            assert_eq!((*cfg).fuel, Some(50_000));

            // Epoch deadline and network policy setters update independently and ignore NULL.
            wtime_wasi_config_set_epoch_deadline(ptr::null_mut(), 5);
            wtime_wasi_config_set_epoch_deadline(cfg, 42);
            assert_eq!((*cfg).epoch_deadline, Some(42));
            assert_eq!((*cfg).net_policy, WasiNetPolicy::DenyAll);

            wtime_wasi_config_allow_loopback(ptr::null_mut(), true);
            wtime_wasi_config_allow_loopback(cfg, true);
            assert_eq!((*cfg).net_policy, WasiNetPolicy::AllowLoopbackOnly);
            wtime_wasi_config_allow_loopback(cfg, false);
            assert_eq!((*cfg).net_policy, WasiNetPolicy::DenyAll);

            wtime_wasi_config_allow_all_hosts(ptr::null_mut(), true);
            wtime_wasi_config_allow_all_hosts(cfg, true);
            assert_eq!((*cfg).net_policy, WasiNetPolicy::AllowAllHosts);
            wtime_wasi_config_allow_all_hosts(cfg, false);
            assert_eq!((*cfg).net_policy, WasiNetPolicy::DenyAll);

            wtime_wasi_config_delete(cfg);

            // Snapshot & config NULL safety + impossible length rejection.
            assert_eq!(wtime_snapshot_heap_bytes(ptr::null()), 0);
            wtime_snapshot_delete(ptr::null_mut());
            wtime_config_enable_compiler(ptr::null_mut(), false);
            wtime_config_cont_stack_size(ptr::null_mut(), 256 * 1024);
            wtime_config_async_stack_size(ptr::null_mut(), 1024 * 1024);

            let dummy_byte: u8 = 0;
            let too_big_bytes = (isize::MAX as usize) + 1;
            let mut err: *mut wtime_error_t = ptr::null_mut();
            let snap_ptr = wtime_snapshot_from_bytes(&dummy_byte, too_big_bytes, &mut err);
            assert!(snap_ptr.is_null() && !err.is_null());
            wtime_error_delete(err);

            let engine = wtime_engine_new(ptr::null(), &mut err);
            assert!(err.is_null() && !engine.is_null());
            let mod_ptr = wtime_module_deserialize(engine, &dummy_byte, too_big_bytes, &mut err);
            assert!(mod_ptr.is_null() && !err.is_null());
            wtime_error_delete(err);
            let comp_ptr =
                wtime_component_deserialize(engine, &dummy_byte, too_big_bytes, &mut err);
            assert!(comp_ptr.is_null() && !err.is_null());
            wtime_error_delete(err);
            wtime_engine_delete(engine);
        }
    }

    #[test]
    fn linker_error_pooling_and_http_null_and_error_guards() {
        use std::sync::atomic::AtomicUsize;

        static FIN_COUNT: AtomicUsize = AtomicUsize::new(0);
        unsafe extern "C" fn test_finalizer(_ud: *mut c_void) {
            FIN_COUNT.fetch_add(1, Ordering::SeqCst);
        }
        unsafe extern "C" fn noop_cb(
            _ud: *mut c_void,
            _params: *const wtime_val_t,
            _nparams: usize,
            _results: *mut wtime_val_t,
            _nresults: usize,
        ) -> *mut wtime_error_t {
            ptr::null_mut()
        }

        // SAFETY: Exercises NULL safety and validation errors on Track 4 C API entry points.
        unsafe {
            // wtime_error_new: non-null and null fallback.
            let msg = CString::new("boom-custom").unwrap();
            let e1 = wtime_error_new(msg.as_ptr());
            assert!(!e1.is_null());
            assert_eq!(
                CStr::from_ptr(wtime_error_message(e1)).to_str().unwrap(),
                "boom-custom"
            );
            wtime_error_delete(e1);

            let e_null = wtime_error_new(ptr::null());
            assert!(!e_null.is_null());
            assert_eq!(
                CStr::from_ptr(wtime_error_message(e_null))
                    .to_str()
                    .unwrap(),
                "host error"
            );
            wtime_error_delete(e_null);

            // wtime_config_pooling: NULL safe, toggles pooling cleanly.
            wtime_config_pooling(ptr::null_mut(), true, 16);
            let cfg = wtime_config_new();
            assert!(!cfg.is_null());
            wtime_config_pooling(cfg, true, 16);
            wtime_config_pooling(cfg, false, 0);
            wtime_config_pooling(cfg, true, 8);

            let mut err: *mut wtime_error_t = ptr::null_mut();
            let engine = wtime_engine_new(cfg, &mut err);
            assert!(err.is_null() && !engine.is_null());
            wtime_config_delete(cfg);

            // Linker NULL safety & failed define_func must NOT invoke finalizer.
            wtime_linker_delete(ptr::null_mut());
            let bad_lnk = wtime_linker_new(ptr::null(), &mut err);
            assert!(bad_lnk.is_null() && !err.is_null());
            wtime_error_delete(err);
            err = ptr::null_mut();

            let lnk = wtime_linker_new(engine, &mut err);
            assert!(err.is_null() && !lnk.is_null());

            let mod_name = CString::new("host").unwrap();
            let fn_name = CString::new("bad").unwrap();
            let fin_before = FIN_COUNT.load(Ordering::SeqCst);
            let invalid_kind: [u8; 1] = [0xff];
            let err_kind = wtime_linker_define_func(
                lnk,
                mod_name.as_ptr(),
                fn_name.as_ptr(),
                invalid_kind.as_ptr(),
                1,
                ptr::null(),
                0,
                Some(noop_cb),
                ptr::null_mut(),
                Some(test_finalizer),
            );
            assert!(!err_kind.is_null());
            wtime_error_delete(err_kind);
            assert_eq!(
                FIN_COUNT.load(Ordering::SeqCst),
                fin_before,
                "finalizer must not run when define_func fails"
            );

            let err_null_cb = wtime_linker_define_func(
                lnk,
                mod_name.as_ptr(),
                fn_name.as_ptr(),
                ptr::null(),
                0,
                ptr::null(),
                0,
                None,
                ptr::null_mut(),
                Some(test_finalizer),
            );
            assert!(!err_null_cb.is_null());
            wtime_error_delete(err_null_cb);
            assert_eq!(FIN_COUNT.load(Ordering::SeqCst), fin_before);

            let inst_bad = wtime_linker_instantiate(lnk, ptr::null_mut(), ptr::null(), &mut err);
            assert!(inst_bad.is_null() && !err.is_null());
            wtime_error_delete(err);
            err = ptr::null_mut();

            wtime_linker_delete(lnk);

            // HTTP config & server NULL safety and validation.
            wtime_http_config_delete(ptr::null_mut());
            wtime_http_config_set_workers(ptr::null_mut(), 4);
            wtime_http_config_set_max_fuel(ptr::null_mut(), 100);
            wtime_http_config_set_epoch_timeout_ms(ptr::null_mut(), 50);
            wtime_http_config_set_shutdown_timeout_ms(ptr::null_mut(), 1000);
            wtime_http_config_set_enable_http2(ptr::null_mut(), false);
            assert_eq!(wtime_http_server_port(ptr::null()), 0);
            wtime_http_server_delete(ptr::null_mut());

            let err_sd = wtime_http_server_shutdown(ptr::null_mut());
            assert!(!err_sd.is_null());
            wtime_error_delete(err_sd);

            let hcfg = wtime_http_config_new();
            assert!(!hcfg.is_null());
            let empty_addr = CString::new("").unwrap();
            let err_empty = wtime_http_config_set_bind_addr(hcfg, empty_addr.as_ptr());
            assert!(!err_empty.is_null());
            wtime_error_delete(err_empty);

            let ok_addr = CString::new("127.0.0.1:0").unwrap();
            assert!(wtime_http_config_set_bind_addr(hcfg, ok_addr.as_ptr()).is_null());
            wtime_http_config_set_workers(hcfg, 2);
            wtime_http_config_set_max_fuel(hcfg, 500_000);
            wtime_http_config_set_epoch_timeout_ms(hcfg, 250);
            wtime_http_config_set_shutdown_timeout_ms(hcfg, 2_000);
            wtime_http_config_set_enable_http2(hcfg, true);
            assert!(wtime_http_config_set_wasi(hcfg, ptr::null()).is_null());

            let bad_srv = wtime_http_server_start(engine, ptr::null(), hcfg, &mut err);
            assert!(bad_srv.is_null() && !err.is_null());
            wtime_error_delete(err);

            let bad_serve = wtime_serve_wasi_http(ptr::null(), ptr::null(), hcfg);
            assert!(!bad_serve.is_null());
            wtime_error_delete(bad_serve);

            wtime_http_config_delete(hcfg);
            wtime_engine_delete(engine);
        }
    }
}
