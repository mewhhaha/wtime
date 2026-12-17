// Adapt the Rust example's private TieringPlan/Session calls to the five
// exported host ABI functions. Keep the original calls, callbacks and tests.
#[link(name = "wtime_tier")]
unsafe extern "C" {
    fn wtime_tier_compile_v1(
        wasm: *const u8,
        len: usize,
        cpu: *const u8,
        n: usize,
        timeout: u64,
        out: *mut *mut c_void,
    ) -> i32;
    fn wtime_tier_module_drop_v1(plan: *mut c_void);
    fn wtime_tier_attach_v1(plan: *mut c_void, ctx: *mut c_void, call: usize) -> *mut c_void;
    fn wtime_tier_poll_v1(session: *mut c_void, bytes: *mut usize) -> i32;
    fn wtime_tier_session_drop_v1(session: *mut c_void);
}

struct TieringPlan(*mut c_void);
impl TieringPlan {
    fn start(wasm: &[u8]) -> Result<(Vec<u8>, Self), String> {
        let mut p = null_mut();
        let fd = unsafe {
            wtime_tier_compile_v1(
                wasm.as_ptr(),
                wasm.len(),
                b"native".as_ptr(),
                6,
                30_000_000_000,
                &mut p,
            )
        };
        if fd < 0 || p.is_null() {
            return Err(format!("tier compiler returned {fd}"));
        }
        let plan = TieringPlan(p);
        assert_eq!(unsafe { libc::fcntl(fd, libc::F_GET_SEALS) }, 15);
        let image = std::fs::read(format!("/proc/self/fd/{fd}")).map_err(|e| e.to_string())?;
        Ok((image, plan))
    }
}
impl Drop for TieringPlan {
    fn drop(&mut self) {
        unsafe { wtime_tier_module_drop_v1(self.0) }
    }
}

pub struct Promotion {
    pub hot: usize,
}
struct Session {
    raw: NonNull<c_void>,
    plan: Arc<TieringPlan>,
}
impl Session {
    unsafe fn attach(plan: Arc<TieringPlan>, ctx: NonNull<c_void>, call: usize) -> Self {
        let raw = unsafe { wtime_tier_attach_v1(plan.0, ctx.as_ptr(), call) };
        Session {
            raw: NonNull::new(raw).expect("attach"),
            plan,
        }
    }
    unsafe fn poll(&mut self) -> Result<Option<Promotion>, String> {
        let mut bytes = 0;
        let n = unsafe { wtime_tier_poll_v1(self.raw.as_ptr(), &mut bytes) };
        match n {
            0 => Ok(None),
            n if n > 0 && bytes > 0 && bytes % 4096 == 0 => Ok(Some(Promotion { hot: n as usize })),
            _ => Err(format!("bad promotion: {n} entries, {bytes} bytes")),
        }
    }
    // Private white-box assertions in the example inspect live counters.
    // Read the Goose session layout instead of the Rust CtxLayout offsets.
    fn counts(&self) -> &[u64] {
        unsafe {
            let n = self.plan.0.cast::<u64>().add(1).read() as usize;
            std::slice::from_raw_parts(self.raw.as_ptr().cast::<u64>().add(3), n)
        }
    }
}
impl Drop for Session {
    fn drop(&mut self) {
        unsafe { wtime_tier_session_drop_v1(self.raw.as_ptr()) }
    }
}
