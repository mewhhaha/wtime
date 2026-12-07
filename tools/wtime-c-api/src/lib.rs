#![warn(missing_docs)]
#![allow(non_camel_case_types)]
//! Standalone C99 embedding API (`cdylib` / `staticlib` / `rlib`) for `wtime-aot-host`,
//! `wtime-wasi-host`, and `wtime-component-host`.
//!
//! All `extern "C"` entry points validate input pointers for `NULL`, check UTF-8 strings and
//! buffer lengths, catch panics across the FFI boundary via [`std::panic::catch_unwind`], and
//! return structured [`wtime_error_t`] diagnostics on failure.

use std::ffi::{CStr, CString, c_char};
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::path::PathBuf;
use std::ptr;

use wtime_aot_host::{
    Config, Engine, EqRef, Instance, Linker, Module, OwnedRooted, PrecompiledBundle, Store,
    StoreSnapshot, Val,
};
use wtime_component_host::{
    AsyncComponentRuntime, NativeComponent, NativeComponentLinker, WasiNetPolicy, WasiP2Config,
    add_wasi_p2_with_config_to_linker, add_wasi_p3_with_config_to_linker, run_wasi_p2_command,
    run_wasi_p3_command_async,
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
}
