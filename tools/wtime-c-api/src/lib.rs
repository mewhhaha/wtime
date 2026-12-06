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

use wtime_aot_host::{Config, Engine, Instance, Linker, Module, Store, Val};
use wtime_component_host::{
    NativeComponent, NativeComponentLinker, WasiP2Config, add_wasi_p2_with_config_to_linker,
    run_wasi_p2_command,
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

/// Opaque error object returned by fallible `wtime_*` FFI functions.
pub struct wtime_error_t {
    message: CString,
}

/// Reusable WASI sandbox configuration handle.
pub struct wtime_wasi_config_t {
    args: Vec<String>,
    envs: Vec<(String, String)>,
    stdin_bytes: Option<Vec<u8>>,
    inherit_stdio: bool,
    capture_stdout: bool,
    capture_stderr: bool,
    preopens: Vec<(PathBuf, String, bool)>,
}

impl Default for wtime_wasi_config_t {
    fn default() -> Self {
        Self {
            args: Vec::new(),
            envs: Vec::new(),
            stdin_bytes: None,
            inherit_stdio: false,
            capture_stdout: true,
            capture_stderr: true,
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
        if self.inherit_stdio {
            builder.inherit_stdio();
        } else {
            if let Some(bytes) = &self.stdin_bytes {
                builder.stdin_bytes(bytes.clone());
            } else {
                builder.null_stdin();
            }
            if !self.capture_stdout {
                builder.null_stdout();
            }
            if !self.capture_stderr {
                builder.null_stderr();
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

/// Execution output from [`wtime_run_wasi_p1`] and [`wtime_run_wasi_p2_command`].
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
        unsafe { *err_out = err };
    } else if !err.is_null() {
        // Caller ignored the error; free it immediately to prevent leaks.
        // SAFETY: `err` was allocated by `make_error` via `Box::into_raw`.
        let _ = unsafe { Box::from_raw(err) };
    }
}

fn clear_error_out(err_out: *mut *mut wtime_error_t) {
    if !err_out.is_null() {
        // SAFETY: Caller passed a valid writable `wtime_error_t**` out-parameter.
        unsafe { *err_out = ptr::null_mut() };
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

unsafe fn read_byte_slice<'a>(ptr: *const u8, len: usize, name: &str) -> Result<&'a [u8], String> {
    if len == 0 {
        return Ok(&[]);
    }
    if ptr.is_null() {
        return Err(format!("null buffer passed for '{name}' with len={len}"));
    }
    // SAFETY: Caller guarantees `ptr` points to `len` readable bytes.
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
        // SAFETY: `fuel_out` was checked non-null above.
        unsafe { *fuel_out = remaining };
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
        // SAFETY: `result_out` was checked non-null above.
        unsafe { *result_out = out };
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

        let param_slice = if num_params == 0 {
            &[]
        } else {
            // SAFETY: Validated non-null above and caller guarantees `num_params` readable items.
            unsafe { std::slice::from_raw_parts(params, num_params) }
        };
        let mut wasm_params = Vec::with_capacity(num_params);
        for &p in param_slice {
            wasm_params.push(c_val_to_wasm(p)?);
        }

        // SAFETY: Checked non-null above.
        let st = unsafe { &mut (*store).inner };
        // SAFETY: Checked non-null above.
        let inst = unsafe { &(*instance).inner };
        let func = inst
            .get_func(&mut *st, name)
            .ok_or_else(|| format!("export function '{name}' not found"))?;

        let mut wasm_results = vec![Val::I32(0); num_results];
        func.call(&mut *st, &wasm_params, &mut wasm_results)
            .map_err(|err| err.to_string())?;

        if num_results > 0 {
            // SAFETY: Validated non-null above and caller guarantees `num_results` writable items.
            let out_slice = unsafe { std::slice::from_raw_parts_mut(results, num_results) };
            for (dst, src) in out_slice.iter_mut().zip(&wasm_results) {
                *dst = wasm_val_to_c(src)?;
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
        if len == 0 {
            return Ok(());
        }
        // SAFETY: Checked non-null above and caller guarantees `len` writable bytes.
        let dst = unsafe { std::slice::from_raw_parts_mut(out_buf, len) };
        mem.read(&*st, offset, dst).map_err(|err| err.to_string())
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
// WASI Preview 1 & Component Model WASI Preview 2 API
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
        if argc > 0 && argv.is_null() {
            return Err(format!("null argv pointer passed with argc={argc}"));
        }
        let mut parsed = Vec::with_capacity(argc);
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
        if count > 0 && (keys.is_null() || vals.is_null()) {
            return Err(format!("null keys/vals pointer passed with count={count}"));
        }
        let mut parsed = Vec::with_capacity(count);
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
/// # Safety
/// If non-null, `cfg` must be a valid mutable handle.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn wtime_wasi_config_inherit_stdio(cfg: *mut wtime_wasi_config_t) {
    if cfg.is_null() {
        return;
    }
    let _ = catch_unwind(AssertUnwindSafe(|| {
        // SAFETY: Checked non-null above.
        unsafe { (*cfg).inherit_stdio = true };
    }));
}

/// Enables or disables in-memory capture of guest stdout on `cfg`.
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
        c.capture_stdout = capture;
        if capture {
            c.inherit_stdio = false;
        }
    }));
}

/// Enables or disables in-memory capture of guest stderr on `cfg`.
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
        c.capture_stderr = capture;
        if capture {
            c.inherit_stdio = false;
        }
    }));
}

/// Configures in-memory guest `stdin` bytes on `cfg`.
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
        c.stdin_bytes = Some(slice.to_vec());
        c.inherit_stdio = false;
        Ok(())
    })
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
        // SAFETY: Zero-initialize caller's result struct so cleanup is always safe on error.
        unsafe {
            *result_out = wtime_wasi_result_t {
                exit_code: 0,
                stdout_bytes: wtime_bytes_t {
                    data: ptr::null_mut(),
                    len: 0,
                },
                stderr_bytes: wtime_bytes_t {
                    data: ptr::null_mut(),
                    len: 0,
                },
            };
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
        let ctx = if wasi_cfg.is_null() {
            wtime_wasi_config_t::default().build_ctx()?
        } else {
            // SAFETY: Checked non-null above.
            unsafe { (*wasi_cfg).build_ctx()? }
        };

        let mut linker = Linker::<WasiHostCtx>::new(eng);
        add_wasi_p1_to_linker(&mut linker, |c| c).map_err(|err| err.to_string())?;
        let mut store = Store::new(eng, ctx);
        let instance = linker
            .instantiate(&mut store, modu)
            .map_err(|err| err.to_string())?;
        let exit_code =
            run_wasi_start(&mut store, &instance, |c| c).map_err(|err| err.to_string())?;

        let stdout_bytes = vec_to_wtime_bytes(store.data().stdout_bytes());
        let stderr_bytes = vec_to_wtime_bytes(store.data().stderr_bytes());
        // SAFETY: Checked non-null above.
        unsafe {
            *result_out = wtime_wasi_result_t {
                exit_code,
                stdout_bytes,
                stderr_bytes,
            };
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

/// Frees a [`wtime_component_t`] handle. Safe to pass `NULL`.
///
/// # Safety
/// If non-null, `component` must be a live handle returned by [`wtime_component_new`].
#[unsafe(no_mangle)]
pub unsafe extern "C" fn wtime_component_delete(component: *mut wtime_component_t) {
    if component.is_null() {
        return;
    }
    let _ = catch_unwind(AssertUnwindSafe(|| {
        // SAFETY: `component` was allocated via `Box::into_raw` in `wtime_component_new`.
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
        // SAFETY: Zero-initialize caller's result struct so cleanup is always safe on error.
        unsafe {
            *result_out = wtime_wasi_result_t {
                exit_code: 0,
                stdout_bytes: wtime_bytes_t {
                    data: ptr::null_mut(),
                    len: 0,
                },
                stderr_bytes: wtime_bytes_t {
                    data: ptr::null_mut(),
                    len: 0,
                },
            };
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
        let ctx = if wasi_cfg.is_null() {
            wtime_wasi_config_t::default().build_ctx()?
        } else {
            // SAFETY: Checked non-null above.
            unsafe { (*wasi_cfg).build_ctx()? }
        };

        let mut linker = NativeComponentLinker::<WasiHostCtx>::new(eng);
        add_wasi_p2_with_config_to_linker(&mut linker, WasiP2Config::default(), |c| c)
            .map_err(|err| err.to_string())?;
        let mut store = Store::new(eng, ctx);
        let instance = linker
            .instantiate(&mut store, comp)
            .map_err(|err| err.to_string())?;
        let exit_code =
            run_wasi_p2_command(&mut store, &instance, |c| c).map_err(|err| err.to_string())?;

        let stdout_bytes = vec_to_wtime_bytes(store.data().stdout_bytes());
        let stderr_bytes = vec_to_wtime_bytes(store.data().stderr_bytes());
        // SAFETY: Checked non-null above.
        unsafe {
            *result_out = wtime_wasi_result_t {
                exit_code,
                stdout_bytes,
                stderr_bytes,
            };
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
}
