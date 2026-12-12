//! Optional in-process tier compiler. The small C interface lets a native
//! host use its existing cdylib loader, import validation and callback ABI.
//! The returned fd is borrowed until module_drop. Each session belongs to
//! exactly one handle and must be released before unloading either library.
#![cfg(all(target_os = "linux", target_arch = "x86_64"))]

use std::ffi::c_void;
use std::fs::File;
use std::io::Write;
use std::os::fd::{AsRawFd, FromRawFd};
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::ptr::NonNull;
use std::sync::Arc;
use std::time::{Duration, Instant};
use wtime_aot::x64::{TieringPlan, X64CompileError, resolve_x64_isa};
use wtime_aot_host::tiering::Session;

struct Module {
    plan: Arc<TieringPlan>,
    _image: File,
}

fn image_file(image: &[u8]) -> std::io::Result<File> {
    // SAFETY: the name is NUL terminated. File owns the fresh descriptor.
    let fd = unsafe {
        libc::memfd_create(
            c"wtime-tier".as_ptr(),
            libc::MFD_CLOEXEC | libc::MFD_ALLOW_SEALING,
        )
    };
    if fd < 0 {
        return Err(std::io::Error::last_os_error());
    }
    let mut file = unsafe { File::from_raw_fd(fd) };
    file.write_all(image)?;
    let seals = libc::F_SEAL_WRITE | libc::F_SEAL_SHRINK | libc::F_SEAL_GROW | libc::F_SEAL_SEAL;
    // SAFETY: F_ADD_SEALS takes an integer mask on this live memfd.
    if unsafe { libc::fcntl(fd, libc::F_ADD_SEALS, seals) } < 0 {
        return Err(std::io::Error::last_os_error());
    }
    Ok(file)
}

// SAFETY: input slices remain readable for this call and out is writable.
// Return a borrowed fd, -2 for unsupported modules or -1 on failure.
#[unsafe(no_mangle)]
unsafe extern "C" fn wtime_tier_compile_v1(
    wasm: *const u8,
    len: usize,
    cpu: *const u8,
    cpu_len: usize,
    timeout_ns: u64,
    out: *mut *mut Module,
) -> i32 {
    catch_unwind(|| {
        let deadline = Instant::now().checked_add(Duration::from_nanos(timeout_ns));
        let bytes = unsafe { std::slice::from_raw_parts(wasm, len) };
        let cpu = unsafe { std::slice::from_raw_parts(cpu, cpu_len) };
        let Ok(cpu) = std::str::from_utf8(cpu) else {
            return -1;
        };
        let Ok((_, isa)) = resolve_x64_isa(cpu) else {
            return -1;
        };
        let (image, mut plan) = match TieringPlan::start_before(bytes, isa, 8, deadline) {
            Ok(pair) => pair,
            Err(X64CompileError::AdmissionRejected(_)) => return -2,
            Err(err) => {
                eprintln!("wtime tier compile failed: {err}");
                return -1;
            }
        };
        if let Some(dir) = std::env::var_os("WTIME_AOT_TIER_CACHE")
            && let Err(err) = plan.enable_cache(std::path::Path::new(&dir))
        {
            eprintln!("wtime tier cache disabled ({err})");
        }
        let Ok(image) = image_file(&image) else {
            return -1;
        };
        let fd = image.as_raw_fd();
        unsafe {
            out.write(Box::into_raw(Box::new(Module {
                _image: image,
                plan: Arc::new(plan),
            })))
        };
        fd
    })
    .unwrap_or(-1)
}

// SAFETY: consume the unique returned module after all attachments are gone.
#[unsafe(no_mangle)]
unsafe extern "C" fn wtime_tier_module_drop_v1(module: *mut Module) {
    unsafe { drop(Box::from_raw(module)) };
}

// SAFETY: caller supplies a fresh instance and call_export from this module.
#[unsafe(no_mangle)]
unsafe extern "C" fn wtime_tier_attach_v1(
    module: *const Module,
    ctx: NonNull<c_void>,
    call: usize,
) -> *mut Session {
    let plan = unsafe { Arc::clone(&(*module).plan) };
    let session = unsafe { Session::attach(plan, ctx, call) };
    Box::into_raw(Box::new(session))
}

// SAFETY: owner thread, suspended or idle guest, valid output storage. Return
// newly installed function count, zero for idle or -1 to stop polling.
#[unsafe(no_mangle)]
unsafe extern "C" fn wtime_tier_poll_v1(session: *mut Session, bytes: *mut usize) -> i32 {
    catch_unwind(AssertUnwindSafe(|| match unsafe { (*session).poll() } {
        Ok(Some(p)) => {
            unsafe { bytes.write(p.bytes) };
            p.hot as i32
        }
        Ok(None) => 0,
        Err(err) => {
            eprintln!("wtime tier promotion stopped: {err}");
            -1
        }
    }))
    .unwrap_or(-1)
}

// SAFETY: consume once, after guest destruction, before either library unloads.
#[unsafe(no_mangle)]
unsafe extern "C" fn wtime_tier_session_drop_v1(session: *mut Session) {
    unsafe { drop(Box::from_raw(session)) };
}
