//! Wall-clock and monotonic clock implementations (system and deterministic virtual clocks).

use std::sync::{Arc, Mutex};
use std::time::Instant;
#[cfg(not(windows))]
use std::time::{SystemTime, UNIX_EPOCH};

use crate::types::ClockId;

/// Converts a pair of Windows `FILETIME` durations (`kernel` and `user`, each measured in
/// 100-nanosecond ticks) into total CPU time in nanoseconds, saturating on overflow.
#[cfg(any(test, windows))]
#[inline]
pub(crate) const fn cpu_filetimes_to_ns(
    kernel_lo: u32,
    kernel_hi: u32,
    user_lo: u32,
    user_hi: u32,
) -> u64 {
    let kernel_ticks = ((kernel_hi as u64) << 32) | (kernel_lo as u64);
    let user_ticks = ((user_hi as u64) << 32) | (user_lo as u64);
    kernel_ticks.saturating_add(user_ticks).saturating_mul(100)
}

#[cfg(windows)]
mod win_clock {
    use std::ffi::c_void;
    use std::sync::OnceLock;

    use super::cpu_filetimes_to_ns;
    use crate::os_fs_windows::filetime_to_unix_ns;

    #[repr(C)]
    #[derive(Clone, Copy, Default)]
    struct FileTime {
        dw_low_date_time: u32,
        dw_high_date_time: u32,
    }

    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn QueryPerformanceCounter(lp_performance_count: *mut i64) -> i32;
        fn QueryPerformanceFrequency(lp_frequency: *mut i64) -> i32;
        fn GetSystemTimePreciseAsFileTime(lp_system_time_as_file_time: *mut FileTime);
        fn GetCurrentProcess() -> *mut c_void;
        fn GetCurrentThread() -> *mut c_void;
        fn GetProcessTimes(
            h_process: *mut c_void,
            lp_creation_time: *mut FileTime,
            lp_exit_time: *mut FileTime,
            lp_kernel_time: *mut FileTime,
            lp_user_time: *mut FileTime,
        ) -> i32;
        fn GetThreadTimes(
            h_thread: *mut c_void,
            lp_creation_time: *mut FileTime,
            lp_exit_time: *mut FileTime,
            lp_kernel_time: *mut FileTime,
            lp_user_time: *mut FileTime,
        ) -> i32;
    }

    fn qpc_frequency() -> u64 {
        static FREQ: OnceLock<u64> = OnceLock::new();
        *FREQ.get_or_init(|| {
            let mut freq: i64 = 0;
            let ok = unsafe { QueryPerformanceFrequency(&mut freq) };
            if ok != 0 && freq > 0 {
                freq as u64
            } else {
                10_000_000
            }
        })
    }

    pub(super) fn monotonic_resolution_ns() -> u64 {
        (1_000_000_000u64 / qpc_frequency()).max(1)
    }

    pub(super) fn realtime_resolution_ns() -> u64 {
        100
    }

    pub(super) fn cpu_time_resolution_ns() -> u64 {
        100
    }

    pub(super) fn realtime_now_ns() -> u64 {
        let mut ft = FileTime::default();
        unsafe { GetSystemTimePreciseAsFileTime(&mut ft) };
        filetime_to_unix_ns(ft.dw_low_date_time, ft.dw_high_date_time)
    }

    pub(super) fn monotonic_now_ns() -> u64 {
        let mut counter: i64 = 0;
        let ok = unsafe { QueryPerformanceCounter(&mut counter) };
        if ok == 0 || counter <= 0 {
            return 0;
        }
        let freq = u128::from(qpc_frequency());
        let ns = (u128::from(counter as u64) * 1_000_000_000u128) / freq;
        u64::try_from(ns).unwrap_or(u64::MAX)
    }

    pub(super) fn process_cpu_time_now_ns() -> u64 {
        let mut creation = FileTime::default();
        let mut exit = FileTime::default();
        let mut kernel = FileTime::default();
        let mut user = FileTime::default();
        let ok = unsafe {
            GetProcessTimes(
                GetCurrentProcess(),
                &mut creation,
                &mut exit,
                &mut kernel,
                &mut user,
            )
        };
        if ok == 0 {
            return 0;
        }
        cpu_filetimes_to_ns(
            kernel.dw_low_date_time,
            kernel.dw_high_date_time,
            user.dw_low_date_time,
            user.dw_high_date_time,
        )
    }

    pub(super) fn thread_cpu_time_now_ns() -> u64 {
        let mut creation = FileTime::default();
        let mut exit = FileTime::default();
        let mut kernel = FileTime::default();
        let mut user = FileTime::default();
        let ok = unsafe {
            GetThreadTimes(
                GetCurrentThread(),
                &mut creation,
                &mut exit,
                &mut kernel,
                &mut user,
            )
        };
        if ok == 0 {
            return 0;
        }
        cpu_filetimes_to_ns(
            kernel.dw_low_date_time,
            kernel.dw_high_date_time,
            user.dw_low_date_time,
            user.dw_high_date_time,
        )
    }
}

/// Handle to a deterministic virtual clock shared with a [`crate::WasiHostCtx`].
///
/// Both real-time (nanoseconds since Unix epoch) and monotonic timestamps can be inspected
/// or manually advanced between guest calls, and `poll_oneoff` clock timeouts advance the
/// virtual clock instantaneously without sleeping.
#[derive(Clone, Debug)]
pub struct DeterministicClock {
    inner: Arc<Mutex<DeterministicClockState>>,
}

#[derive(Debug)]
struct DeterministicClockState {
    realtime_ns: u64,
    monotonic_ns: u64,
    resolution_ns: u64,
    auto_step_ns: u64,
}

impl DeterministicClock {
    /// Creates a new deterministic clock with explicit initial real-time and monotonic timestamps
    /// (in nanoseconds).
    pub fn new(realtime_ns: u64, monotonic_ns: u64) -> Self {
        Self {
            inner: Arc::new(Mutex::new(DeterministicClockState {
                realtime_ns,
                monotonic_ns,
                resolution_ns: 1_000,
                auto_step_ns: 0,
            })),
        }
    }

    /// Configures the reported clock resolution in nanoseconds (defaults to `1_000` ns).
    pub fn with_resolution_ns(self, resolution_ns: u64) -> Self {
        if let Ok(mut state) = self.inner.lock() {
            state.resolution_ns = resolution_ns.max(1);
        }
        self
    }

    /// Configures an optional automatic nanosecond increment applied on every `clock_time_get` read.
    pub fn with_auto_step_ns(self, step_ns: u64) -> Self {
        if let Ok(mut state) = self.inner.lock() {
            state.auto_step_ns = step_ns;
        }
        self
    }

    /// Advances both the real-time and monotonic clocks by `delta_ns` nanoseconds.
    pub fn advance_ns(&self, delta_ns: u64) {
        if let Ok(mut state) = self.inner.lock() {
            state.realtime_ns = state.realtime_ns.saturating_add(delta_ns);
            state.monotonic_ns = state.monotonic_ns.saturating_add(delta_ns);
        }
    }

    /// Returns the current real-time timestamp in nanoseconds without stepping the clock.
    pub fn realtime_ns(&self) -> u64 {
        self.inner.lock().map(|g| g.realtime_ns).unwrap_or(0)
    }

    /// Returns the current monotonic timestamp in nanoseconds without stepping the clock.
    pub fn monotonic_ns(&self) -> u64 {
        self.inner.lock().map(|g| g.monotonic_ns).unwrap_or(0)
    }

    pub(crate) fn resolution(&self) -> u64 {
        self.inner.lock().map(|g| g.resolution_ns).unwrap_or(1_000)
    }

    pub(crate) fn now(&self, clock: ClockId) -> u64 {
        let Ok(mut state) = self.inner.lock() else {
            return 0;
        };
        let value = match clock {
            ClockId::Realtime => state.realtime_ns,
            ClockId::Monotonic | ClockId::ProcessCpuTime | ClockId::ThreadCpuTime => {
                state.monotonic_ns
            }
        };
        if state.auto_step_ns > 0 {
            let step = state.auto_step_ns;
            state.realtime_ns = state.realtime_ns.saturating_add(step);
            state.monotonic_ns = state.monotonic_ns.saturating_add(step);
        }
        value
    }
}

/// Clock backend configured on a [`crate::WasiHostCtxBuilder`].
#[derive(Clone, Debug)]
pub enum WasiClock {
    /// Real host system clocks backed by [`std::time::SystemTime`] and [`Instant`] on Unix,
    /// or `GetSystemTimePreciseAsFileTime`, `QueryPerformanceCounter`, `GetProcessTimes`, and
    /// `GetThreadTimes` on Windows.
    System {
        /// Reference instant captured when the clock was created.
        origin: Instant,
    },
    /// Deterministic virtual clock for reproducible execution and testing.
    Deterministic(DeterministicClock),
}

impl Default for WasiClock {
    fn default() -> Self {
        Self::system()
    }
}

impl WasiClock {
    /// Creates a real host system clock anchored at [`Instant::now`].
    pub fn system() -> Self {
        Self::System {
            origin: Instant::now(),
        }
    }

    /// Creates a deterministic virtual clock starting at the given timestamps (in nanoseconds).
    pub fn deterministic(realtime_ns: u64, monotonic_ns: u64) -> Self {
        Self::Deterministic(DeterministicClock::new(realtime_ns, monotonic_ns))
    }

    /// Returns `true` when backed by a deterministic virtual clock.
    pub(crate) fn is_deterministic(&self) -> bool {
        matches!(self, Self::Deterministic(_))
    }

    /// Returns the resolution in nanoseconds for `clock`.
    pub(crate) fn resolution_ns(&self, clock: ClockId) -> u64 {
        match self {
            Self::System { .. } => {
                #[cfg(windows)]
                {
                    match clock {
                        ClockId::Realtime => win_clock::realtime_resolution_ns(),
                        ClockId::Monotonic => win_clock::monotonic_resolution_ns(),
                        ClockId::ProcessCpuTime | ClockId::ThreadCpuTime => {
                            win_clock::cpu_time_resolution_ns()
                        }
                    }
                }
                #[cfg(not(windows))]
                {
                    match clock {
                        ClockId::Realtime => 1_000,
                        ClockId::Monotonic | ClockId::ProcessCpuTime | ClockId::ThreadCpuTime => 1,
                    }
                }
            }
            Self::Deterministic(det) => det.resolution(),
        }
    }

    /// Returns the current timestamp in nanoseconds for `clock`.
    pub(crate) fn now_ns(&self, clock: ClockId) -> u64 {
        match self {
            Self::System { origin } => {
                #[cfg(windows)]
                {
                    let _ = origin;
                    match clock {
                        ClockId::Realtime => win_clock::realtime_now_ns(),
                        ClockId::Monotonic => win_clock::monotonic_now_ns(),
                        ClockId::ProcessCpuTime => win_clock::process_cpu_time_now_ns(),
                        ClockId::ThreadCpuTime => win_clock::thread_cpu_time_now_ns(),
                    }
                }
                #[cfg(not(windows))]
                {
                    match clock {
                        ClockId::Realtime => SystemTime::now()
                            .duration_since(UNIX_EPOCH)
                            .map(|d| u64::try_from(d.as_nanos()).unwrap_or(u64::MAX))
                            .unwrap_or(0),
                        ClockId::Monotonic | ClockId::ProcessCpuTime | ClockId::ThreadCpuTime => {
                            u64::try_from(origin.elapsed().as_nanos()).unwrap_or(u64::MAX)
                        }
                    }
                }
            }
            Self::Deterministic(det) => det.now(clock),
        }
    }

    /// Returns the current timestamp without triggering any deterministic auto-step.
    pub(crate) fn peek_ns(&self, clock: ClockId) -> u64 {
        match self {
            Self::System { .. } => self.now_ns(clock),
            Self::Deterministic(det) => match clock {
                ClockId::Realtime => det.realtime_ns(),
                ClockId::Monotonic | ClockId::ProcessCpuTime | ClockId::ThreadCpuTime => {
                    det.monotonic_ns()
                }
            },
        }
    }
}

#[cfg(test)]
mod tests {
    use super::cpu_filetimes_to_ns;

    #[test]
    fn cpu_filetimes_converts_kernel_plus_user_100ns_ticks() {
        assert_eq!(cpu_filetimes_to_ns(0, 0, 0, 0), 0);
        // 1_500_000 ticks (150 ms) kernel + 2_500_000 ticks (250 ms) user = 400 ms = 400_000_000 ns.
        assert_eq!(cpu_filetimes_to_ns(1_500_000, 0, 2_500_000, 0), 400_000_000);
        // High 32-bit carry: 1 << 32 ticks kernel + 10 ticks user.
        assert_eq!(cpu_filetimes_to_ns(0, 1, 10, 0), ((1u64 << 32) + 10) * 100);
        // Saturation on extreme overflow.
        assert_eq!(
            cpu_filetimes_to_ns(u32::MAX, u32::MAX, u32::MAX, u32::MAX),
            u64::MAX
        );
    }
}
