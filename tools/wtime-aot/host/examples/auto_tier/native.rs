//! Single-owner ABI 8 harness. The only images loaded here come directly
//! from the compiler. Never pass an arbitrary .so or another guest's handle.

use std::ffi::{CStr, CString, c_void};
use std::fs::File;
use std::io::Write;
use std::os::fd::{AsRawFd, FromRawFd};
use std::ptr::{NonNull, null_mut};
use std::sync::Arc;
use wtime_aot::x64::{
    TieringPlan, X64CompileOptions, compile_wasm_to_x64_baseline, compile_wasm_to_x64_so,
    resolve_x64_isa,
};
pub use wtime_aot_host::tiering::Promotion;
use wtime_aot_host::tiering::Session;

pub fn thread_ns() -> u64 {
    let mut time = libc::timespec {
        tv_sec: 0,
        tv_nsec: 0,
    };
    // SAFETY: the kernel writes a single initialized timespec.
    assert_eq!(
        unsafe { libc::clock_gettime(libc::CLOCK_THREAD_CPUTIME_ID, &mut time) },
        0
    );
    time.tv_sec as u64 * 1_000_000_000 + time.tv_nsec as u64
}

type MemData = unsafe extern "C" fn(*mut c_void, *mut *mut u8, *mut usize);
type New = unsafe extern "C" fn(*mut c_void, *mut c_void, u64, *mut u8) -> *mut c_void;
type Release = unsafe extern "C" fn(*mut c_void);
type Call = unsafe extern "C" fn(*mut c_void, *const u8, usize, u64, *mut u64, *mut u8) -> i32;

struct Library {
    handle: NonNull<c_void>,
    // Keep distinct /proc/self/fd paths until dlclose, even after loading.
    _file: File,
}

impl Library {
    fn load(image: &[u8]) -> Result<Self, String> {
        // SAFETY: NUL terminated name. A successful fd is owned by file.
        let fd = unsafe { libc::memfd_create(c"wtime-tier".as_ptr(), libc::MFD_CLOEXEC) };
        if fd < 0 {
            return Err(std::io::Error::last_os_error().to_string());
        }
        let mut file = unsafe { File::from_raw_fd(fd) };
        file.write_all(image).map_err(|e| e.to_string())?;
        let path = CString::new(format!("/proc/self/fd/{}", file.as_raw_fd())).unwrap();
        // SAFETY: private compiler output and a live, NUL terminated path.
        let raw = unsafe { libc::dlopen(path.as_ptr(), libc::RTLD_NOW | libc::RTLD_LOCAL) };
        let handle = NonNull::new(raw).ok_or("cannot load tier image")?;
        Ok(Self {
            handle,
            _file: file,
        })
    }

    fn symbol(&self, name: &CStr) -> Result<*mut c_void, String> {
        // SAFETY: self owns the dlopen reference for the entire lookup.
        let ptr = unsafe { libc::dlsym(self.handle.as_ptr(), name.as_ptr()) };
        NonNull::new(ptr)
            .map(NonNull::as_ptr)
            .ok_or_else(|| format!("missing {name:?}"))
    }

    fn call_export(&self) -> Result<Call, String> {
        // SAFETY: x64 ABI 8 export. Guest retains this library through drop.
        Ok(unsafe {
            std::mem::transmute::<*mut c_void, Call>(self.symbol(c"wtime_aot_call_export")?)
        })
    }
}

impl Drop for Library {
    fn drop(&mut self) {
        // SAFETY: the matching dlopen succeeded and the guest has been released.
        unsafe {
            libc::dlclose(self.handle.as_ptr());
        }
    }
}

pub struct Guest {
    session: Option<Session>,
    _owner: Library,
    ctx: NonNull<c_void>,
    release: Release,
    mem_data: MemData,
    call: Call,
    #[cfg(test)]
    slots: Option<wtime_aot::x64::TierSlots>,
    pub bytes: usize,
}

impl Guest {
    pub fn new(wasm: Arc<[u8]>, mode: &str, jobs: usize) -> Result<Self, String> {
        let dir = std::env::var_os("WTIME_AOT_TIER_CACHE");
        Self::with_cache(wasm, mode, jobs, dir.as_deref().map(std::path::Path::new))
    }

    pub(super) fn with_cache(
        wasm: Arc<[u8]>,
        mode: &str,
        jobs: usize,
        cache: Option<&std::path::Path>,
    ) -> Result<Self, String> {
        let (_, isa) = resolve_x64_isa("native")?;
        let opts = X64CompileOptions {
            isa,
            jobs,
            ..Default::default()
        };
        let (image, mut plan) = match mode {
            "baseline" => compile_wasm_to_x64_baseline(&wasm, &opts).map(|i| (i, None)),
            "full" => compile_wasm_to_x64_so(&wasm, &opts).map(|i| (i, None)),
            "auto" => TieringPlan::start(&wasm, isa, jobs).map(|(i, p)| (i, Some(p))),
            _ => return Err("expected baseline, full or auto".into()),
        }
        .map_err(|e| e.to_string())?;
        if let (Some(plan), Some(dir)) = (&mut plan, cache) {
            plan.enable_cache(dir)?;
        }
        let owner = Library::load(&image)?;
        let call = owner.call_export()?;
        // SAFETY: ABI 8 function signatures. Imports have no host callback and trap if reached.
        let (new, release, mem_data) = unsafe {
            (
                std::mem::transmute::<*mut c_void, New>(owner.symbol(c"wtime_aot_new")?),
                std::mem::transmute::<*mut c_void, Release>(owner.symbol(c"wtime_aot_drop")?),
                std::mem::transmute::<*mut c_void, MemData>(owner.symbol(c"wtime_aot_mem_data")?),
            )
        };
        let mut trap = 0;
        let ctx = NonNull::new(unsafe { new(null_mut(), null_mut(), 0, &mut trap) })
            .ok_or_else(|| format!("instantiate trap {trap}"))?;
        Ok(Self {
            _owner: owner,
            ctx,
            release,
            mem_data,
            call,
            #[cfg(test)]
            slots: plan.as_ref().map(TieringPlan::slots),
            // SAFETY: ctx and call came from the exact image above. Session
            // drops after release and before the library field.
            session: plan.map(|p| unsafe { Session::attach(Arc::new(p), ctx, call as usize) }),
            bytes: image.len(),
        })
    }

    pub fn memory(&mut self) -> Result<&mut [u8], String> {
        let mut ptr = null_mut();
        let mut len = 0;
        // SAFETY: exclusive access between calls, no callbacks or other
        // users of this mapping. The borrow prevents invocation and growth.
        unsafe {
            (self.mem_data)(self.ctx.as_ptr(), &mut ptr, &mut len);
            if ptr.is_null() || len > isize::MAX as usize {
                return Err("invalid linear memory".into());
            }
            Ok(std::slice::from_raw_parts_mut(ptr, len))
        }
    }

    pub fn invoke(&mut self, name: &[u8], arg: u64) -> Result<u64, String> {
        let mut trap = 0;
        let mut result = 0;
        // SAFETY: exclusive call on the original instance with valid output
        // storage. All code mappings outlive this instance.
        let rc = unsafe {
            (self.call)(
                self.ctx.as_ptr(),
                name.as_ptr(),
                name.len(),
                arg,
                &mut result,
                &mut trap,
            )
        };
        if rc != 0 {
            return Err(format!("export failed (rc {rc}, trap {trap})"));
        }
        Ok(result)
    }

    #[cfg(test)]
    pub fn counts(&self) -> Vec<u64> {
        let slots = self.slots.unwrap();
        // SAFETY: this test runs on the owner thread between invocations.
        unsafe {
            std::slice::from_raw_parts(
                self.ctx.as_ptr().byte_add(slots.counts).cast::<u64>(),
                slots.len,
            )
            .to_vec()
        }
    }

    pub fn poll(&mut self) -> Result<Option<Promotion>, String> {
        let Some(session) = &mut self.session else {
            return Ok(None);
        };
        // SAFETY: single owner between calls, before drop.
        unsafe { session.poll() }
    }
}

impl Drop for Guest {
    fn drop(&mut self) {
        // SAFETY: single owner, between calls, before any code is unmapped.
        unsafe {
            (self.release)(self.ctx.as_ptr());
        }
    }
}

#[cfg(test)]
mod callbacks;
