//! Cooperative single-threaded async component runtime, managed guest-fiber execution
//! ([`ComponentCallAsync`]), and async `canon lower` host function bridging.
//!
//! Built directly on [`wtime_aot_host::TypedFunc::call_async`] and
//! [`wtime_aot_host::Linker::func_wrap_async`] with `#![forbid(unsafe_code)]` and zero external
//! dependencies. Multiple [`crate::NativeComponentInstance`] futures can run concurrently on a
//! single OS thread via [`AsyncComponentRuntime`]: whenever a guest invokes an async WASI Preview 2
//! operation (`wasi:io/poll`, blocking stream reads/writes, sockets, or outbound HTTP) or hits
//! `Store::fuel_async_yield_interval`, its managed guest fiber suspends immediately (`Poll::Pending`)
//! and yields the thread to other runnable components.

use std::cell::RefCell;
use std::cmp::Reverse;
use std::collections::{BinaryHeap, HashMap, VecDeque};
use std::future::Future;
use std::io;
use std::marker::PhantomData;
use std::net::{TcpListener, TcpStream, UdpSocket};
use std::pin::Pin;
use std::rc::Rc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex, Weak};
use std::task::{Context, Poll, Wake, Waker};
use std::time::{Duration, Instant};

use wtime_aot_host::{
    AsContext, AsContextMut, Caller, Engine, Extern, Func, Linker as CoreLinker, Result, Store,
    StoreContext, StoreContextMut, TypedFunc, Val, ValType as AotValType, WasmParams, WasmResults,
};
use wtime_component::{
    ActiveCallScope, ComponentError, ComponentFuncType, ComponentResult, ComponentVal,
    ResourceTable,
};
use wtime_types::ValType as CoreValType;
use wtime_wasi_host::{OsReactor, ReactorEvent, ReactorInterest, ReactorToken, ReactorWaker};

use crate::canon::{
    MayLeaveGuard, NativeCanonOptions, OwnTransferJournal, PreallocGuestGuard, check_aligned_range,
    collect_lifted_arg_allocs, core_func_type_for_lower, ensure_may_leave, expect_f32, expect_f64,
    expect_i32, expect_i64, lift_lifted_results, lift_lowered_args_journaled,
    lower_lowered_result_with_native_resources, prepare_lifted_args, require_memory,
};
use crate::resource::{NativeResources, component_err, trap_uncaught_wasm_exception};

// -----------------------------------------------------------------------------
// `ComponentCallAsync<'a, R>`: Thread-Bound (`!Send`) Guest Fiber Future
// -----------------------------------------------------------------------------

/// Future returned by [`crate::NativeComponentFunc::call_async`],
/// [`crate::NativeComponentInstance::call_async`], and [`crate::TypedComponentFunc::call_async`].
///
/// Executes the target native AOT component function on a managed, guard-page-protected guest
/// fiber (`wtime_aot_host::TypedFunc::call_async`), cooperatively yielding `Poll::Pending` when
/// calling async host imports (such as async `wasi:io/poll`, `wasi:http`, or `wasi:sockets`) or
/// when `Store::fuel_async_yield_interval` expires.
///
/// Intentionally `!Send` (thread-bound to the polling OS thread) matching
/// [`wtime_aot_host::CallAsync`].
pub struct ComponentCallAsync<'a, R> {
    fut: Pin<Box<dyn Future<Output = Result<R>> + 'a>>,
    _not_send: PhantomData<*const ()>,
}

impl<R> Unpin for ComponentCallAsync<'_, R> {}

impl<'a, R> ComponentCallAsync<'a, R> {
    /// Wraps an inner future into a thread-bound [`ComponentCallAsync`].
    pub(crate) fn new(fut: impl Future<Output = Result<R>> + 'a) -> Self {
        Self {
            fut: Box::pin(fut),
            _not_send: PhantomData,
        }
    }
}

impl<R> Future for ComponentCallAsync<'_, R> {
    type Output = Result<R>;

    fn poll(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
        self.fut.as_mut().poll(cx)
    }
}

// -----------------------------------------------------------------------------
// Cooperative Single-Threaded OS Reactor & `AsyncComponentRuntime`
// -----------------------------------------------------------------------------

/// Maximum number of runnable tasks polled before checking the OS reactor with a zero timeout and
/// expiring due timers, ensuring continuously self-waking or fuel-yielding tasks never starve
/// ready sockets or timers.
const MAX_RUNNABLE_BATCH: usize = 64;

/// Stable OS socket descriptor/handle identity used for reactor multiplexing and poll
/// deduplication.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub(crate) enum IoHandleKey {
    #[cfg(unix)]
    Fd(std::os::fd::RawFd),
    #[cfg(windows)]
    Socket(std::os::windows::io::RawSocket),
    #[cfg(not(any(unix, windows)))]
    Unsupported(u64),
}

impl IoHandleKey {
    pub(crate) fn from_tcp_stream(stream: &TcpStream) -> Self {
        #[cfg(unix)]
        {
            use std::os::fd::AsRawFd;
            Self::Fd(stream.as_raw_fd())
        }
        #[cfg(windows)]
        {
            use std::os::windows::io::AsRawSocket;
            Self::Socket(stream.as_raw_socket())
        }
        #[cfg(not(any(unix, windows)))]
        {
            let _ = stream;
            Self::Unsupported(0)
        }
    }

    pub(crate) fn from_tcp_listener(listener: &TcpListener) -> Self {
        #[cfg(unix)]
        {
            use std::os::fd::AsRawFd;
            Self::Fd(listener.as_raw_fd())
        }
        #[cfg(windows)]
        {
            use std::os::windows::io::AsRawSocket;
            Self::Socket(listener.as_raw_socket())
        }
        #[cfg(not(any(unix, windows)))]
        {
            let _ = listener;
            Self::Unsupported(0)
        }
    }

    pub(crate) fn from_udp_socket(socket: &UdpSocket) -> Self {
        #[cfg(unix)]
        {
            use std::os::fd::AsRawFd;
            Self::Fd(socket.as_raw_fd())
        }
        #[cfg(windows)]
        {
            use std::os::windows::io::AsRawSocket;
            Self::Socket(socket.as_raw_socket())
        }
        #[cfg(not(any(unix, windows)))]
        {
            let _ = socket;
            Self::Unsupported(0)
        }
    }
}

struct IoWaiterEntry {
    waiter_id: u64,
    waker: Waker,
}

struct HandleWaiters {
    token: ReactorToken,
    waiters: Vec<IoWaiterEntry>,
    registered_interest: ReactorInterest,
}

struct ActiveTimer {
    deadline: Instant,
    seq: u64,
    waker: Waker,
}

enum ReactorBackend {
    Os {
        reactor: Box<OsReactor>,
        waker: ReactorWaker,
    },
    Fallback {
        cvar: Condvar,
        init_err_kind: io::ErrorKind,
        init_err_msg: String,
    },
}

struct ReactorState {
    ready: VecDeque<usize>,
    queued: Vec<bool>,
    alive: Vec<bool>,
    generations: Vec<u64>,
    free_ids: Vec<usize>,
    park_notified: bool,
    /// Binary-heap timer wheel: `Reverse((deadline, seq, timer_id))`.
    timers: BinaryHeap<Reverse<(Instant, u64, u64)>>,
    /// Live cancellable timers keyed by monotonic `timer_id`.
    active_timers: HashMap<u64, ActiveTimer>,
    next_timer_seq: u64,
    next_timer_id: u64,
    /// Active OS reactor registrations keyed by OS handle.
    by_handle: HashMap<IoHandleKey, HandleWaiters>,
    /// Reverse lookup from `ReactorToken` to `IoHandleKey`.
    by_token: HashMap<ReactorToken, IoHandleKey>,
    next_token: u64,
    next_waiter_id: u64,
}

struct ReactorHub {
    backend: ReactorBackend,
    state: Mutex<ReactorState>,
}

impl ReactorHub {
    fn new(initial_tasks: usize) -> Arc<Self> {
        let backend = match OsReactor::new() {
            Ok(reactor) => {
                let waker = reactor.waker();
                ReactorBackend::Os {
                    reactor: Box::new(reactor),
                    waker,
                }
            }
            Err(err) => ReactorBackend::Fallback {
                cvar: Condvar::new(),
                init_err_kind: err.kind(),
                init_err_msg: err.to_string(),
            },
        };
        Self::with_backend(initial_tasks, backend)
    }

    #[cfg(test)]
    fn new_fallback(initial_tasks: usize, err: io::Error) -> Arc<Self> {
        Self::with_backend(
            initial_tasks,
            ReactorBackend::Fallback {
                cvar: Condvar::new(),
                init_err_kind: err.kind(),
                init_err_msg: err.to_string(),
            },
        )
    }

    fn with_backend(initial_tasks: usize, backend: ReactorBackend) -> Arc<Self> {
        let mut ready = VecDeque::with_capacity(initial_tasks);
        for i in 0..initial_tasks {
            ready.push_back(i);
        }
        Arc::new(Self {
            backend,
            state: Mutex::new(ReactorState {
                ready,
                queued: vec![true; initial_tasks],
                alive: vec![true; initial_tasks],
                generations: vec![0; initial_tasks],
                free_ids: Vec::new(),
                park_notified: false,
                timers: BinaryHeap::new(),
                active_timers: HashMap::new(),
                next_timer_seq: 0,
                next_timer_id: 1,
                by_handle: HashMap::new(),
                by_token: HashMap::new(),
                next_token: 1,
                next_waiter_id: 1,
            }),
        })
    }

    fn notify_parker(&self) {
        match &self.backend {
            ReactorBackend::Os { waker, .. } => {
                let _ = waker.wake();
            }
            ReactorBackend::Fallback { cvar, .. } => {
                let mut guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
                guard.park_notified = true;
                cvar.notify_one();
            }
        }
    }

    fn alloc_task(&self) -> (usize, u64) {
        let (task_id, generation) = {
            let mut guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
            let pair = if let Some(id) = guard.free_ids.pop() {
                let generation = guard.generations[id];
                guard.alive[id] = true;
                guard.queued[id] = true;
                guard.ready.push_back(id);
                (id, generation)
            } else {
                let id = guard.queued.len();
                guard.queued.push(true);
                guard.alive.push(true);
                guard.generations.push(0);
                guard.ready.push_back(id);
                (id, 0)
            };
            guard.park_notified = true;
            if let ReactorBackend::Fallback { cvar, .. } = &self.backend {
                cvar.notify_one();
            }
            pair
        };
        if let ReactorBackend::Os { waker, .. } = &self.backend {
            let _ = waker.wake();
        }
        (task_id, generation)
    }

    fn mark_completed(&self, task_id: usize, recycle: bool) {
        let mut guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(alive) = guard.alive.get_mut(task_id) {
            *alive = false;
        }
        if let Some(generation) = guard.generations.get_mut(task_id) {
            *generation = generation.wrapping_add(1);
        }
        if recycle {
            guard.free_ids.push(task_id);
        }
    }

    fn mark_ready(&self, task_id: usize, generation: u64) {
        let should_wake_os = {
            let mut guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
            if guard.alive.get(task_id).copied().unwrap_or(false)
                && guard.generations.get(task_id).copied() == Some(generation)
                && !guard.queued[task_id]
            {
                guard.queued[task_id] = true;
                guard.ready.push_back(task_id);
                guard.park_notified = true;
                if let ReactorBackend::Fallback { cvar, .. } = &self.backend {
                    cvar.notify_one();
                }
                true
            } else {
                false
            }
        };
        if should_wake_os && let ReactorBackend::Os { waker, .. } = &self.backend {
            let _ = waker.wake();
        }
    }

    fn pop_stale_timer_heads(state: &mut ReactorState) {
        while let Some(&Reverse((deadline, seq, timer_id))) = state.timers.peek() {
            let is_live = state
                .active_timers
                .get(&timer_id)
                .is_some_and(|t| t.deadline == deadline && t.seq == seq);
            if is_live {
                break;
            }
            let _ = state.timers.pop();
        }
    }

    fn maybe_compact_timers(state: &mut ReactorState) {
        let live_len = state.active_timers.len();
        let threshold = live_len.saturating_mul(2).max(64);
        if state.timers.len() > threshold {
            state.timers = state
                .active_timers
                .iter()
                .map(|(&id, t)| Reverse((t.deadline, t.seq, id)))
                .collect();
        }
    }

    fn upsert_timer(
        &self,
        existing_id: Option<u64>,
        deadline: Instant,
        waker: Waker,
    ) -> Option<u64> {
        let now = Instant::now();
        if deadline <= now {
            if let Some(old_id) = existing_id {
                self.cancel_timer(old_id);
            }
            waker.wake();
            return None;
        }

        let (id, should_wake) = {
            let mut guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
            let state = &mut *guard;
            Self::pop_stale_timer_heads(state);
            let earlier_than_head = state
                .timers
                .peek()
                .is_none_or(|Reverse((head, _, _))| deadline < *head);

            if let Some(old_id) = existing_id
                && let Some(slot) = state.active_timers.get_mut(&old_id)
            {
                if slot.deadline == deadline {
                    if !slot.waker.will_wake(&waker) {
                        slot.waker = waker;
                    }
                    return Some(old_id);
                }
                let seq = state.next_timer_seq;
                state.next_timer_seq = seq.wrapping_add(1);
                slot.deadline = deadline;
                slot.seq = seq;
                slot.waker = waker;
                state.timers.push(Reverse((deadline, seq, old_id)));
                Self::maybe_compact_timers(state);
                if earlier_than_head {
                    state.park_notified = true;
                    if let ReactorBackend::Fallback { cvar, .. } = &self.backend {
                        cvar.notify_one();
                    }
                }
                (old_id, earlier_than_head)
            } else {
                let id = loop {
                    let cand = state.next_timer_id;
                    state.next_timer_id = cand.wrapping_add(1);
                    if cand != 0 && !state.active_timers.contains_key(&cand) {
                        break cand;
                    }
                };
                let seq = state.next_timer_seq;
                state.next_timer_seq = seq.wrapping_add(1);
                state.active_timers.insert(
                    id,
                    ActiveTimer {
                        deadline,
                        seq,
                        waker,
                    },
                );
                state.timers.push(Reverse((deadline, seq, id)));
                Self::maybe_compact_timers(state);
                if earlier_than_head {
                    state.park_notified = true;
                    if let ReactorBackend::Fallback { cvar, .. } = &self.backend {
                        cvar.notify_one();
                    }
                }
                (id, earlier_than_head)
            }
        };

        if should_wake {
            self.notify_parker();
        }
        Some(id)
    }

    fn cancel_timer(&self, timer_id: u64) {
        let mut guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
        if guard.active_timers.remove(&timer_id).is_some() {
            Self::pop_stale_timer_heads(&mut guard);
            Self::maybe_compact_timers(&mut guard);
        }
    }

    fn expire_due_timers(&self) {
        let wakers = {
            let mut guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
            let now = Instant::now();
            let mut expired = Vec::new();
            while let Some(&Reverse((deadline, seq, timer_id))) = guard.timers.peek() {
                let is_live = guard
                    .active_timers
                    .get(&timer_id)
                    .is_some_and(|t| t.deadline == deadline && t.seq == seq);
                if !is_live {
                    let _ = guard.timers.pop();
                    continue;
                }
                if deadline > now {
                    break;
                }
                let _ = guard.timers.pop();
                if let Some(timer) = guard.active_timers.remove(&timer_id) {
                    expired.push(timer.waker);
                }
            }
            Self::maybe_compact_timers(&mut guard);
            expired
        };
        // Wake captured timer wakers strictly AFTER releasing `self.state`.
        for waker in wakers {
            waker.wake();
        }
    }

    fn register_io<FReg, FRereg>(
        self: &Arc<Self>,
        key: IoHandleKey,
        waker: Waker,
        interest: ReactorInterest,
        register_fn: FReg,
        reregister_fn: FRereg,
    ) -> io::Result<ReactorIoGuard>
    where
        FReg: Fn(&OsReactor, ReactorToken, ReactorInterest) -> io::Result<()>,
        FRereg: Fn(&OsReactor, ReactorToken, ReactorInterest) -> io::Result<()>,
    {
        let reactor = match &self.backend {
            ReactorBackend::Os { reactor, .. } => reactor,
            ReactorBackend::Fallback {
                init_err_kind,
                init_err_msg,
                ..
            } => {
                return Err(io::Error::new(*init_err_kind, init_err_msg.clone()));
            }
        };

        let mut guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
        let waiter_id = guard.next_waiter_id;
        guard.next_waiter_id = waiter_id.wrapping_add(1);

        if let Some(entry) = guard.by_handle.get_mut(&key) {
            let combined = entry.registered_interest | interest;
            if combined != entry.registered_interest {
                reregister_fn(reactor, entry.token, combined)?;
                entry.registered_interest = combined;
            }
            entry.waiters.push(IoWaiterEntry { waiter_id, waker });
            let token = entry.token;
            return Ok(ReactorIoGuard {
                hub: Arc::downgrade(self),
                key,
                token,
                waiter_id,
            });
        }

        let token = loop {
            let raw = guard.next_token;
            guard.next_token = raw.wrapping_add(1);
            if raw == u64::MAX {
                continue;
            }
            let tok = ReactorToken(raw);
            if !guard.by_token.contains_key(&tok) {
                break tok;
            }
        };

        if let Err(err) = register_fn(reactor, token, interest) {
            if err.kind() == io::ErrorKind::AlreadyExists {
                reregister_fn(reactor, token, interest)?;
            } else {
                return Err(err);
            }
        }

        guard.by_token.insert(token, key);
        guard.by_handle.insert(
            key,
            HandleWaiters {
                token,
                waiters: vec![IoWaiterEntry { waiter_id, waker }],
                registered_interest: interest,
            },
        );

        Ok(ReactorIoGuard {
            hub: Arc::downgrade(self),
            key,
            token,
            waiter_id,
        })
    }

    fn deregister_waiter(&self, key: IoHandleKey, token: ReactorToken, waiter_id: u64) {
        let mut guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
        let remove_entry = if let Some(entry) = guard.by_handle.get_mut(&key) {
            if entry.token != token {
                false
            } else {
                entry.waiters.retain(|w| w.waiter_id != waiter_id);
                entry.waiters.is_empty()
            }
        } else {
            false
        };
        if remove_entry {
            guard.by_handle.remove(&key);
            guard.by_token.remove(&token);
            if let ReactorBackend::Os { reactor, .. } = &self.backend {
                let _ = reactor.deregister_token(token);
            }
        }
    }

    fn drain_ready_batch(&self, batch: &mut Vec<(usize, u64)>, max_batch: usize) {
        self.expire_due_timers();
        batch.clear();
        let mut guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
        while batch.len() < max_batch {
            let Some(id) = guard.ready.pop_front() else {
                break;
            };
            guard.queued[id] = false;
            if guard.alive.get(id).copied().unwrap_or(false) {
                let generation = guard.generations[id];
                batch.push((id, generation));
            }
        }
    }

    fn poll_io_nonblocking(&self, io_events: &mut Vec<ReactorEvent>) {
        if let ReactorBackend::Os { reactor, .. } = &self.backend {
            let has_io = {
                let guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
                !guard.by_handle.is_empty()
            };
            if has_io {
                let _ = reactor.poll(io_events, Some(Duration::ZERO));
                self.dispatch_io_events(io_events);
            }
        }
        self.expire_due_timers();
    }

    /// Computes how long to park in `OsReactor::poll` (or fallback `Condvar`), or returns `None`
    /// when runnable tasks or expired timers are already pending.
    fn next_poll_timeout(&self, fallback: Duration) -> Option<Option<Duration>> {
        let mut guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
        if !guard.ready.is_empty() {
            return None;
        }
        Self::pop_stale_timer_heads(&mut guard);
        let now = Instant::now();
        if let Some(&Reverse((deadline, _, _))) = guard.timers.peek() {
            if deadline <= now {
                return None;
            }
            return Some(Some(deadline.saturating_duration_since(now)));
        }
        Some(Some(fallback))
    }

    fn park_until(&self, timeout: Option<Duration>, io_events: &mut Vec<ReactorEvent>) {
        match &self.backend {
            ReactorBackend::Os { reactor, .. } => {
                let _ = reactor.poll(io_events, timeout);
                self.dispatch_io_events(io_events);
            }
            ReactorBackend::Fallback { cvar, .. } => {
                let mut guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
                if !guard.ready.is_empty() || guard.park_notified {
                    guard.park_notified = false;
                    return;
                }
                Self::pop_stale_timer_heads(&mut guard);
                if let Some(&Reverse((deadline, _, _))) = guard.timers.peek()
                    && deadline <= Instant::now()
                {
                    return;
                }
                let mut g = match timeout {
                    Some(wait) => {
                        let (g, _) = cvar
                            .wait_timeout(guard, wait)
                            .unwrap_or_else(|e| e.into_inner());
                        g
                    }
                    None => cvar.wait(guard).unwrap_or_else(|e| e.into_inner()),
                };
                g.park_notified = false;
            }
        }
    }

    fn dispatch_io_events(&self, events: &[ReactorEvent]) {
        if events.is_empty() {
            return;
        }
        let ReactorBackend::Os { reactor, .. } = &self.backend else {
            return;
        };
        let wakers = {
            let mut guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
            let mut to_wake = Vec::new();
            for ev in events {
                let Some(key) = guard.by_token.remove(&ev.token) else {
                    let _ = reactor.deregister_token(ev.token);
                    continue;
                };
                let _ = reactor.deregister_token(ev.token);
                if let Some(entry) = guard.by_handle.remove(&key) {
                    for w in entry.waiters {
                        to_wake.push(w.waker);
                    }
                }
            }
            to_wake
        };
        // Wake captured I/O wakers strictly AFTER releasing `self.state`.
        for waker in wakers {
            waker.wake();
        }
    }
}

/// RAII guard deregistering an OS socket interest from the active [`AsyncComponentRuntime`]
/// [`OsReactor`] when dropped or cancelled so tokens never leak.
pub(crate) struct ReactorIoGuard {
    hub: Weak<ReactorHub>,
    key: IoHandleKey,
    token: ReactorToken,
    waiter_id: u64,
}

impl Drop for ReactorIoGuard {
    fn drop(&mut self) {
        if let Some(hub) = self.hub.upgrade() {
            hub.deregister_waiter(self.key, self.token, self.waiter_id);
        }
    }
}

const _: () = {
    const fn assert_send_sync<T: Send + Sync>() {}
    assert_send_sync::<ReactorIoGuard>();
};

enum TimerRegistrationInner {
    Reactor {
        hub: Weak<ReactorHub>,
        timer_id: u64,
    },
    External {
        deadline: Instant,
        cancelled: Arc<AtomicBool>,
        waker: Arc<Mutex<Option<Waker>>>,
    },
}

/// Cancellable RAII timer registration handle bound to the active [`AsyncComponentRuntime`]
/// binary-heap timer wheel (or a cancellable external fallback when polled outside
/// [`AsyncComponentRuntime`]).
///
/// Re-arming updates the registration in place without accumulating duplicate heap entries, and
/// dropping or calling [`Self::cancel`] cancels the timer immediately so stale deadlines never
/// wake unrelated future waits.
#[derive(Default)]
pub(crate) struct TimerRegistration {
    inner: Option<TimerRegistrationInner>,
}

impl TimerRegistration {
    pub(crate) fn new() -> Self {
        Self { inner: None }
    }

    pub(crate) fn cancel(&mut self) {
        match self.inner.take() {
            Some(TimerRegistrationInner::Reactor { hub, timer_id }) => {
                if let Some(h) = hub.upgrade() {
                    h.cancel_timer(timer_id);
                }
            }
            Some(TimerRegistrationInner::External {
                cancelled, waker, ..
            }) => {
                cancelled.store(true, Ordering::Release);
                *waker.lock().unwrap_or_else(|e| e.into_inner()) = None;
            }
            None => {}
        }
    }

    pub(crate) fn arm(&mut self, cx: &Context<'_>, deadline: Instant) {
        let active_hub = ACTIVE_REACTOR.with(|cell| cell.borrow().clone());
        if let Some(hub) = active_hub {
            let existing_id = match &self.inner {
                Some(TimerRegistrationInner::Reactor {
                    hub: prev_hub,
                    timer_id,
                }) if prev_hub.ptr_eq(&Arc::downgrade(&hub)) => Some(*timer_id),
                _ => {
                    self.cancel();
                    None
                }
            };
            match hub.upsert_timer(existing_id, deadline, cx.waker().clone()) {
                Some(timer_id) => {
                    self.inner = Some(TimerRegistrationInner::Reactor {
                        hub: Arc::downgrade(&hub),
                        timer_id,
                    });
                }
                None => {
                    self.inner = None;
                }
            }
            return;
        }

        // External executor fallback (polled outside `AsyncComponentRuntime`).
        if let Some(TimerRegistrationInner::External {
            deadline: prev_deadline,
            cancelled,
            waker,
        }) = &self.inner
            && !cancelled.load(Ordering::Acquire)
            && *prev_deadline <= deadline
        {
            *waker.lock().unwrap_or_else(|e| e.into_inner()) = Some(cx.waker().clone());
            return;
        }
        self.cancel();
        let now = Instant::now();
        if deadline <= now {
            cx.waker().wake_by_ref();
            return;
        }
        let cancelled = Arc::new(AtomicBool::new(false));
        let waker_slot = Arc::new(Mutex::new(Some(cx.waker().clone())));
        let c_bg = Arc::clone(&cancelled);
        let w_bg = Arc::clone(&waker_slot);
        let wait = deadline.saturating_duration_since(now);
        std::thread::spawn(move || {
            std::thread::sleep(wait);
            if !c_bg.load(Ordering::Acquire)
                && let Some(w) = w_bg.lock().unwrap_or_else(|e| e.into_inner()).take()
            {
                w.wake();
            }
        });
        self.inner = Some(TimerRegistrationInner::External {
            deadline,
            cancelled,
            waker: waker_slot,
        });
    }
}

impl Drop for TimerRegistration {
    fn drop(&mut self) {
        self.cancel();
    }
}

const _: () = {
    const fn assert_send_sync<T: Send + Sync>() {}
    assert_send_sync::<TimerRegistration>();
};

/// Cancellable timer future backed by [`TimerRegistration`] and [`AsyncComponentRuntime`]'s
/// binary-heap timer wheel.
#[cfg_attr(not(test), allow(dead_code))]
pub(crate) struct SleepUntilFuture {
    deadline: Instant,
    timer: TimerRegistration,
}

impl Future for SleepUntilFuture {
    type Output = ();

    fn poll(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<()> {
        if Instant::now() >= self.deadline {
            self.timer.cancel();
            return Poll::Ready(());
        }
        let deadline = self.deadline;
        self.timer.arm(cx, deadline);
        Poll::Pending
    }
}

/// Returns a cancellable future that resolves once `Instant::now() >= deadline`.
#[cfg_attr(not(test), allow(dead_code))]
pub(crate) fn sleep_until(deadline: Instant) -> SleepUntilFuture {
    SleepUntilFuture {
        deadline,
        timer: TimerRegistration::new(),
    }
}

struct TaskWaker {
    task_id: usize,
    generation: u64,
    hub: Weak<ReactorHub>,
}

impl Wake for TaskWaker {
    fn wake(self: Arc<Self>) {
        if let Some(hub) = self.hub.upgrade() {
            hub.mark_ready(self.task_id, self.generation);
        }
    }

    fn wake_by_ref(self: &Arc<Self>) {
        if let Some(hub) = self.hub.upgrade() {
            hub.mark_ready(self.task_id, self.generation);
        }
    }
}

thread_local! {
    static ACTIVE_REACTOR: RefCell<Option<Arc<ReactorHub>>> = const { RefCell::new(None) };
}

struct ReactorScopeGuard {
    prev: Option<Arc<ReactorHub>>,
}

impl ReactorScopeGuard {
    fn enter(hub: Arc<ReactorHub>) -> Self {
        let prev = ACTIVE_REACTOR.with(|cell| cell.borrow_mut().replace(hub));
        Self { prev }
    }
}

impl Drop for ReactorScopeGuard {
    fn drop(&mut self) {
        let prev = self.prev.take();
        ACTIVE_REACTOR.with(|cell| {
            *cell.borrow_mut() = prev;
        });
    }
}

/// Registers `stream` with the currently active [`AsyncComponentRuntime`]'s [`OsReactor`] for
/// kernel readiness notifications using `cx.waker()`, returning `None` if called outside
/// [`AsyncComponentRuntime`].
pub(crate) fn register_current_tcp_stream(
    stream: &TcpStream,
    interest: ReactorInterest,
    cx: &Context<'_>,
) -> Option<io::Result<ReactorIoGuard>> {
    ACTIVE_REACTOR.with(|cell| {
        let borrow = cell.borrow();
        let hub = borrow.as_ref()?;
        let key = IoHandleKey::from_tcp_stream(stream);
        Some(hub.register_io(
            key,
            cx.waker().clone(),
            interest,
            |r, tok, i| r.register_tcp_stream(stream, tok, i),
            |r, tok, i| r.reregister_tcp_stream(stream, tok, i),
        ))
    })
}

/// Registers `listener` with the currently active [`AsyncComponentRuntime`]'s [`OsReactor`] for
/// incoming connection readiness notifications using `cx.waker()`, returning `None` if called
/// outside [`AsyncComponentRuntime`].
pub(crate) fn register_current_tcp_listener(
    listener: &TcpListener,
    interest: ReactorInterest,
    cx: &Context<'_>,
) -> Option<io::Result<ReactorIoGuard>> {
    ACTIVE_REACTOR.with(|cell| {
        let borrow = cell.borrow();
        let hub = borrow.as_ref()?;
        let key = IoHandleKey::from_tcp_listener(listener);
        Some(hub.register_io(
            key,
            cx.waker().clone(),
            interest,
            |r, tok, i| r.register_tcp_listener(listener, tok, i),
            |r, tok, i| r.reregister_tcp_listener(listener, tok, i),
        ))
    })
}

/// Registers `socket` with the currently active [`AsyncComponentRuntime`]'s [`OsReactor`] for
/// UDP readiness notifications using `cx.waker()`, returning `None` if called outside
/// [`AsyncComponentRuntime`].
pub(crate) fn register_current_udp_socket(
    socket: &UdpSocket,
    interest: ReactorInterest,
    cx: &Context<'_>,
) -> Option<io::Result<ReactorIoGuard>> {
    ACTIVE_REACTOR.with(|cell| {
        let borrow = cell.borrow();
        let hub = borrow.as_ref()?;
        let key = IoHandleKey::from_udp_socket(socket);
        Some(hub.register_io(
            key,
            cx.waker().clone(),
            interest,
            |r, tok, i| r.register_udp_socket(socket, tok, i),
            |r, tok, i| r.reregister_udp_socket(socket, tok, i),
        ))
    })
}

type LocalSpawnQueue<'a> = Rc<RefCell<Vec<(usize, u64, Pin<Box<dyn Future<Output = ()> + 'a>>)>>>;
type LocalTaskSlot<'a> = Option<(u64, Pin<Box<dyn Future<Output = ()> + 'a>>, Waker)>;

/// Handle allowing `!Send` futures running inside [`AsyncComponentRuntime::run_local_set`] to
/// spawn additional concurrent tasks onto the same OS reactor thread.
pub(crate) struct LocalSpawner<'a> {
    hub: Arc<ReactorHub>,
    pending: LocalSpawnQueue<'a>,
}

impl<'a> Clone for LocalSpawner<'a> {
    fn clone(&self) -> Self {
        Self {
            hub: Arc::clone(&self.hub),
            pending: Rc::clone(&self.pending),
        }
    }
}

impl<'a> LocalSpawner<'a> {
    pub(crate) fn spawn(&self, fut: impl Future<Output = ()> + 'a) {
        let (task_id, generation) = self.hub.alloc_task();
        self.pending
            .borrow_mut()
            .push((task_id, generation, Box::pin(fut)));
    }
}

/// Zero-dependency cooperative single-threaded async executor for native AOT WebAssembly
/// components, backed by [`OsReactor`] (`epoll` / `kqueue` / `WSAPoll`) and a binary-heap timer
/// wheel.
///
/// Polls one or more `!Send` [`ComponentCallAsync`] futures concurrently on the calling OS thread,
/// multiplexing timers, kernel-driven nonblocking socket readiness, outbound HTTP responses, and
/// fuel-yield slices without blocking runnable components behind waiting ones.
#[derive(Clone, Debug)]
pub struct AsyncComponentRuntime {
    fallback_park_slice: Duration,
}

impl Default for AsyncComponentRuntime {
    fn default() -> Self {
        Self::new()
    }
}

impl AsyncComponentRuntime {
    /// Creates a new cooperative single-threaded [`AsyncComponentRuntime`].
    pub fn new() -> Self {
        Self {
            fallback_park_slice: Duration::from_millis(25),
        }
    }

    /// Drives a single future to completion on the current OS thread.
    pub fn block_on<F: Future>(&self, fut: F) -> F::Output {
        let mut results = self.run_concurrent(vec![
            Box::pin(fut) as Pin<Box<dyn Future<Output = F::Output>>>
        ]);
        results
            .pop()
            .expect("single future must produce exactly one result")
    }

    /// Runs a collection of boxed futures concurrently on the current OS thread until all complete,
    /// returning their outputs in the original submission order.
    pub fn run_concurrent<'a, R>(
        &self,
        futures: Vec<Pin<Box<dyn Future<Output = R> + 'a>>>,
    ) -> Vec<R> {
        if futures.is_empty() {
            return Vec::new();
        }
        let hub = ReactorHub::new(futures.len());
        self.run_concurrent_with_hub(hub, futures)
    }

    fn run_concurrent_with_hub<'a, R>(
        &self,
        hub: Arc<ReactorHub>,
        futures: Vec<Pin<Box<dyn Future<Output = R> + 'a>>>,
    ) -> Vec<R> {
        let n = futures.len();
        let mut slots: Vec<Option<Pin<Box<dyn Future<Output = R> + 'a>>>> =
            futures.into_iter().map(Some).collect();
        let mut results: Vec<Option<R>> = (0..n).map(|_| None).collect();
        let wakers: Vec<Waker> = (0..n)
            .map(|task_id| {
                Waker::from(Arc::new(TaskWaker {
                    task_id,
                    generation: 0,
                    hub: Arc::downgrade(&hub),
                }))
            })
            .collect();

        let mut remaining = n;
        let mut batch = Vec::with_capacity(n.min(MAX_RUNNABLE_BATCH));
        let mut io_events = Vec::with_capacity(64);

        while remaining > 0 {
            hub.drain_ready_batch(&mut batch, MAX_RUNNABLE_BATCH);

            if batch.is_empty() {
                if let Some(wait) = hub.next_poll_timeout(self.fallback_park_slice) {
                    hub.park_until(wait, &mut io_events);
                }
                continue;
            }

            for (task_id, _generation) in batch.iter().copied() {
                let Some(mut fut) = slots[task_id].take() else {
                    continue;
                };
                let mut cx = Context::from_waker(&wakers[task_id]);
                let _guard = ReactorScopeGuard::enter(Arc::clone(&hub));
                match fut.as_mut().poll(&mut cx) {
                    Poll::Ready(out) => {
                        results[task_id] = Some(out);
                        hub.mark_completed(task_id, false);
                        remaining -= 1;
                    }
                    Poll::Pending => {
                        slots[task_id] = Some(fut);
                    }
                }
            }

            if remaining > 0 {
                // Non-blocking OS reactor poll + due-timer expiry between bounded runnable batches
                // prevents continuously self-waking or fuel-yielding tasks from starving ready
                // sockets or timers.
                hub.poll_io_nonblocking(&mut io_events);
            }
        }

        results
            .into_iter()
            .map(|r| r.expect("all concurrent futures completed"))
            .collect()
    }

    /// Drives a root future together with dynamically spawned `!Send` background tasks on a single
    /// OS thread backed by [`OsReactor`], returning once the root future resolves.
    pub(crate) fn run_local_set<'a, R>(
        &self,
        build_root: impl FnOnce(LocalSpawner<'a>) -> Pin<Box<dyn Future<Output = R> + 'a>>,
    ) -> R {
        let hub = ReactorHub::new(1);
        let pending: LocalSpawnQueue<'a> = Rc::new(RefCell::new(Vec::new()));
        let spawner = LocalSpawner {
            hub: Arc::clone(&hub),
            pending: Rc::clone(&pending),
        };
        let mut root_fut = Some(build_root(spawner));
        let root_waker = Waker::from(Arc::new(TaskWaker {
            task_id: 0,
            generation: 0,
            hub: Arc::downgrade(&hub),
        }));

        let mut bg_slots: Vec<LocalTaskSlot<'a>> = vec![None];
        let mut batch = Vec::with_capacity(MAX_RUNNABLE_BATCH);
        let mut io_events = Vec::with_capacity(64);

        let drain_spawns = |pending: &LocalSpawnQueue<'a>,
                            bg_slots: &mut Vec<LocalTaskSlot<'a>>,
                            hub: &Arc<ReactorHub>| {
            let mut q = pending.borrow_mut();
            for (task_id, generation, fut) in q.drain(..) {
                if bg_slots.len() <= task_id {
                    bg_slots.resize_with(task_id + 1, || None);
                }
                let waker = Waker::from(Arc::new(TaskWaker {
                    task_id,
                    generation,
                    hub: Arc::downgrade(hub),
                }));
                bg_slots[task_id] = Some((generation, fut, waker));
            }
        };

        loop {
            drain_spawns(&pending, &mut bg_slots, &hub);
            hub.drain_ready_batch(&mut batch, MAX_RUNNABLE_BATCH);

            if batch.is_empty() {
                if let Some(wait) = hub.next_poll_timeout(self.fallback_park_slice) {
                    hub.park_until(wait, &mut io_events);
                }
                continue;
            }

            for (task_id, generation) in batch.iter().copied() {
                if task_id == 0 {
                    let Some(mut fut) = root_fut.take() else {
                        continue;
                    };
                    let mut cx = Context::from_waker(&root_waker);
                    let _guard = ReactorScopeGuard::enter(Arc::clone(&hub));
                    match fut.as_mut().poll(&mut cx) {
                        Poll::Ready(out) => {
                            hub.mark_completed(0, false);
                            drop(bg_slots);
                            return out;
                        }
                        Poll::Pending => {
                            root_fut = Some(fut);
                        }
                    }
                } else if let Some(slot) = bg_slots.get_mut(task_id) {
                    let Some((slot_gen, mut fut, waker)) = slot.take() else {
                        continue;
                    };
                    if slot_gen != generation {
                        *slot = Some((slot_gen, fut, waker));
                        continue;
                    }
                    let mut cx = Context::from_waker(&waker);
                    let _guard = ReactorScopeGuard::enter(Arc::clone(&hub));
                    match fut.as_mut().poll(&mut cx) {
                        Poll::Ready(()) => {
                            hub.mark_completed(task_id, true);
                        }
                        Poll::Pending => {
                            bg_slots[task_id] = Some((slot_gen, fut, waker));
                        }
                    }
                }
                drain_spawns(&pending, &mut bg_slots, &hub);
            }

            hub.poll_io_nonblocking(&mut io_events);
        }
    }
}

/// Convenience function driving a single future on a default [`AsyncComponentRuntime`].
pub fn block_on<F: Future>(fut: F) -> F::Output {
    AsyncComponentRuntime::new().block_on(fut)
}

/// Convenience function running multiple boxed futures concurrently on a single OS thread.
pub fn run_concurrent<'a, R>(futures: Vec<Pin<Box<dyn Future<Output = R> + 'a>>>) -> Vec<R> {
    AsyncComponentRuntime::new().run_concurrent(futures)
}

// -----------------------------------------------------------------------------
// Async Host Callback Context & Lowering (`Linker::func_wrap_async`)
// -----------------------------------------------------------------------------

enum AsyncHostStore<'a, T> {
    Caller(Caller<'a, T>),
    Store(StoreContextMut<'a, T>),
}

/// Context passed to an asynchronous host component function registered via
/// [`crate::NativeComponentLinker::func_async`] or [`crate::NativeHostInstance::func_async`].
///
/// Owns store access (either a [`Caller<'a, T>`] when invoked from a guest fiber or a
/// [`StoreContextMut<'a, T>`] when invoked directly as a re-exported host function) and the shared
/// [`ResourceTable`] handle so the callback can hold them across `.await` suspension points.
pub struct NativeAsyncHostCallContext<'a, T> {
    store: AsyncHostStore<'a, T>,
    resources: Arc<Mutex<ResourceTable>>,
}

impl<'a, T> NativeAsyncHostCallContext<'a, T> {
    /// Creates a new [`NativeAsyncHostCallContext`] from an active [`Caller`] and shared
    /// [`ResourceTable`].
    pub fn new(caller: Caller<'a, T>, resources: Arc<Mutex<ResourceTable>>) -> Self {
        Self {
            store: AsyncHostStore::Caller(caller),
            resources,
        }
    }

    /// Creates a new [`NativeAsyncHostCallContext`] directly from a [`StoreContextMut`] (used when
    /// calling a re-exported async host function via `call_async`).
    pub(crate) fn from_store(
        store: StoreContextMut<'a, T>,
        resources: Arc<Mutex<ResourceTable>>,
    ) -> Self {
        Self {
            store: AsyncHostStore::Store(store),
            resources,
        }
    }

    /// Returns shared access to the store's user data `T`.
    pub fn data(&self) -> &T {
        match &self.store {
            AsyncHostStore::Caller(c) => c.data(),
            AsyncHostStore::Store(s) => s.data(),
        }
    }

    /// Returns mutable access to the store's user data `T`.
    pub fn data_mut(&mut self) -> &mut T {
        match &mut self.store {
            AsyncHostStore::Caller(c) => c.data_mut(),
            AsyncHostStore::Store(s) => s.data_mut(),
        }
    }

    /// Returns shared access to the active [`wtime_aot_host::Store`].
    pub fn store(&self) -> StoreContext<'_, T> {
        match &self.store {
            AsyncHostStore::Caller(c) => c.as_context(),
            AsyncHostStore::Store(s) => s.as_context(),
        }
    }

    /// Returns mutable access to the active [`wtime_aot_host::Store`].
    pub fn store_mut(&mut self) -> StoreContextMut<'_, T> {
        match &mut self.store {
            AsyncHostStore::Caller(c) => c.as_context_mut(),
            AsyncHostStore::Store(s) => s.as_context_mut(),
        }
    }

    /// Returns the shared handle to the component's [`ResourceTable`].
    pub fn resources(&self) -> &Arc<Mutex<ResourceTable>> {
        &self.resources
    }

    /// Splits this context into disjoint mutable store access and shared [`ResourceTable`] access.
    pub fn split(&mut self) -> (StoreContextMut<'_, T>, &Arc<Mutex<ResourceTable>>) {
        let store = match &mut self.store {
            AsyncHostStore::Caller(c) => c.as_context_mut(),
            AsyncHostStore::Store(s) => s.as_context_mut(),
        };
        (store, &self.resources)
    }

    /// Runs `f` with an exclusive lock on the component's [`ResourceTable`].
    pub fn with_resources<R>(
        &self,
        f: impl FnOnce(&mut ResourceTable) -> ComponentResult<R>,
    ) -> Result<R> {
        let mut guard = self
            .resources
            .lock()
            .map_err(|_| component_err(ComponentError::resource("resource table lock poisoned")))?;
        f(&mut guard).map_err(component_err)
    }

    pub(crate) fn into_caller(self) -> Result<Caller<'a, T>> {
        match self.store {
            AsyncHostStore::Caller(c) => Ok(c),
            AsyncHostStore::Store(_) => Err(component_err(ComponentError::canon(
                "async host context did not originate from a guest caller",
            ))),
        }
    }
}

/// Type-erased async host callback for a native Component Model function executed inside a
/// managed guest fiber.
pub type NativeAsyncHostCallback<T> = Arc<
    dyn for<'a> Fn(
            NativeAsyncHostCallContext<'a, T>,
            Vec<ComponentVal>,
        ) -> Pin<
            Box<
                dyn Future<
                        Output = Result<(NativeAsyncHostCallContext<'a, T>, Option<ComponentVal>)>,
                    > + Send
                    + 'a,
            >,
        > + Send
        + Sync,
>;

/// Internal closure capturing `T: Send + 'static` so [`crate::NativeComponentLinker::instantiate`]
/// keeps its existing `T: 'static` bound while lowering async host imports via
/// [`wtime_aot_host::Linker::func_wrap_async`].
pub(crate) type AsyncCoreLowerer<T> = Arc<
    dyn Fn(
            &Engine,
            &mut StoreContextMut<'_, T>,
            ComponentFuncType,
            NativeCanonOptions,
            NativeResources<T>,
        ) -> Result<Func>
        + Send
        + Sync,
>;

/// Builds an [`AsyncCoreLowerer`] bridging a [`NativeAsyncHostCallback`] to
/// [`wtime_aot_host::Linker::func_wrap_async`] for the exact lowered core WebAssembly signature.
pub(crate) fn make_async_core_lowerer<T: Send + 'static>(
    callback: NativeAsyncHostCallback<T>,
) -> AsyncCoreLowerer<T> {
    Arc::new(move |engine, store, func_ty, runtime_opts, resources| {
        lower_async_callback_to_core_func(
            engine,
            store,
            func_ty,
            runtime_opts,
            resources,
            Arc::clone(&callback),
        )
    })
}

/// RAII guard protecting call-scoped borrows and transferred `own<R>` handles across `.await`
/// points so cancelling/dropping a pending async future never strands a resource table entry.
/// RAII rollback guard for `own<R>` handle transfers and active borrow scopes across async `.await`
/// points. If the future is dropped/cancelled before handoff, pending borrows are released and any
/// unhanded-off transferred handles are disposed cleanly so zero resource table entries leak.
pub(crate) struct AsyncTransferRollbackGuard<T> {
    resources: NativeResources<T>,
    borrow_guard: Option<ActiveCallScope>,
    transfers: OwnTransferJournal,
    armed: bool,
}

impl<T> AsyncTransferRollbackGuard<T> {
    pub(crate) fn new(
        resources: NativeResources<T>,
        borrow_guard: ActiveCallScope,
        transfers: OwnTransferJournal,
    ) -> Self {
        Self {
            resources,
            borrow_guard: Some(borrow_guard),
            transfers,
            armed: true,
        }
    }

    pub(crate) fn release_borrows(&mut self) {
        if let Some(bg) = self.borrow_guard.take() {
            bg.release();
        }
    }

    fn rollback_and_disarm(&mut self) {
        self.release_borrows();
        if self.armed {
            self.armed = false;
            self.transfers.rollback(self.resources.table());
        }
    }

    pub(crate) fn disarm_transfers(&mut self) {
        self.armed = false;
    }
}

impl<T> Drop for AsyncTransferRollbackGuard<T> {
    fn drop(&mut self) {
        self.release_borrows();
        if self.armed {
            self.armed = false;
            self.transfers.dispose_pending(self.resources.table());
        }
    }
}

async fn run_async_lowered_call<'a, T: Send + 'static>(
    caller: Caller<'a, T>,
    core_args: Vec<Val>,
    func_ty: ComponentFuncType,
    runtime_opts: NativeCanonOptions,
    res_handle: NativeResources<T>,
    callback: NativeAsyncHostCallback<T>,
) -> Result<Vec<Val>> {
    ensure_may_leave(runtime_opts.may_leave.as_ref())?;
    let mut borrow_guard = ActiveCallScope::new(Arc::clone(res_handle.table()));
    let (lifted_args, retptr, lift_transfers) = lift_lowered_args_journaled(
        &caller,
        &func_ty,
        &runtime_opts,
        res_handle.table(),
        borrow_guard.scope_mut(),
        &core_args,
    )?;
    let mut guard =
        AsyncTransferRollbackGuard::new(res_handle.clone(), borrow_guard, lift_transfers);
    let async_ctx = NativeAsyncHostCallContext::new(caller, Arc::clone(res_handle.table()));
    let (returned_ctx, result) = match callback(async_ctx, lifted_args).await {
        Ok(pair) => pair,
        Err(err) => {
            guard.rollback_and_disarm();
            return Err(err);
        }
    };
    guard.disarm_transfers();
    guard.release_borrows();
    let mut caller = returned_ctx.into_caller()?;
    lower_lowered_result_with_native_resources(
        &mut caller,
        &func_ty,
        &runtime_opts,
        &res_handle,
        retptr,
        result,
    )
}

#[allow(clippy::too_many_arguments)]
fn wrap_async_sig<T, P, R>(
    engine: &Engine,
    store: &mut StoreContextMut<'_, T>,
    func_ty: ComponentFuncType,
    runtime_opts: NativeCanonOptions,
    resources: NativeResources<T>,
    callback: NativeAsyncHostCallback<T>,
    encode_args: fn(P) -> Vec<Val>,
    decode_ret: fn(&[Val]) -> Result<R>,
) -> Result<Func>
where
    T: Send + 'static,
    P: WasmParams + Send + 'static,
    R: WasmResults + Send + 'static,
{
    let mut core_linker: CoreLinker<T> = CoreLinker::new(engine);
    core_linker.func_wrap_async("_", "_", move |caller, params: P| {
        let core_args = encode_args(params);
        let ft = func_ty.clone();
        let opts = runtime_opts.clone();
        let res = resources.clone();
        let cb = Arc::clone(&callback);
        Box::new(async move {
            let lowered = run_async_lowered_call(caller, core_args, ft, opts, res, cb).await?;
            decode_ret(&lowered)
        })
    })?;
    match core_linker.get(&mut *store, "_", "_")? {
        Extern::Func(f) => Ok(f),
        _ => Err(component_err(ComponentError::link(
            "failed to extract async lowered core function",
        ))),
    }
}

fn ret_unit(vals: &[Val]) -> Result<()> {
    if vals.is_empty() {
        Ok(())
    } else {
        Err(component_err(ComponentError::canon(
            "expected 0 lowered results",
        )))
    }
}

fn ret_i32(vals: &[Val]) -> Result<i32> {
    if vals.len() != 1 {
        return Err(component_err(ComponentError::canon(
            "expected 1 lowered i32 result",
        )));
    }
    expect_i32(vals[0])
}

fn ret_i64(vals: &[Val]) -> Result<i64> {
    if vals.len() != 1 {
        return Err(component_err(ComponentError::canon(
            "expected 1 lowered i64 result",
        )));
    }
    expect_i64(vals[0])
}

fn ret_f32(vals: &[Val]) -> Result<f32> {
    if vals.len() != 1 {
        return Err(component_err(ComponentError::canon(
            "expected 1 lowered f32 result",
        )));
    }
    Ok(f32::from_bits(expect_f32(vals[0])?))
}

fn ret_f64(vals: &[Val]) -> Result<f64> {
    if vals.len() != 1 {
        return Err(component_err(ComponentError::canon(
            "expected 1 lowered f64 result",
        )));
    }
    Ok(f64::from_bits(expect_f64(vals[0])?))
}

macro_rules! dispatch_async_lower_for_ret {
    ($engine:expr, $store:expr, $func_ty:expr, $opts:expr, $res:expr, $cb:expr, $params:expr, $ret_ty:ty, $ret_fn:expr) => {{
        use CoreValType::{F32, F64, I32, I64};
        match $params {
            [] => wrap_async_sig::<T, (), $ret_ty>(
                $engine,
                $store,
                $func_ty,
                $opts,
                $res,
                $cb,
                |()| Vec::new(),
                $ret_fn,
            ),
            [I32] => wrap_async_sig::<T, i32, $ret_ty>(
                $engine,
                $store,
                $func_ty,
                $opts,
                $res,
                $cb,
                |a| vec![Val::I32(a)],
                $ret_fn,
            ),
            [I64] => wrap_async_sig::<T, i64, $ret_ty>(
                $engine,
                $store,
                $func_ty,
                $opts,
                $res,
                $cb,
                |a| vec![Val::I64(a)],
                $ret_fn,
            ),
            [F32] => wrap_async_sig::<T, f32, $ret_ty>(
                $engine,
                $store,
                $func_ty,
                $opts,
                $res,
                $cb,
                |a| vec![Val::F32(a.to_bits())],
                $ret_fn,
            ),
            [F64] => wrap_async_sig::<T, f64, $ret_ty>(
                $engine,
                $store,
                $func_ty,
                $opts,
                $res,
                $cb,
                |a| vec![Val::F64(a.to_bits())],
                $ret_fn,
            ),
            [I32, I32] => wrap_async_sig::<T, (i32, i32), $ret_ty>(
                $engine,
                $store,
                $func_ty,
                $opts,
                $res,
                $cb,
                |(a, b)| vec![Val::I32(a), Val::I32(b)],
                $ret_fn,
            ),
            [I32, I64] => wrap_async_sig::<T, (i32, i64), $ret_ty>(
                $engine,
                $store,
                $func_ty,
                $opts,
                $res,
                $cb,
                |(a, b)| vec![Val::I32(a), Val::I64(b)],
                $ret_fn,
            ),
            [I64, I32] => wrap_async_sig::<T, (i64, i32), $ret_ty>(
                $engine,
                $store,
                $func_ty,
                $opts,
                $res,
                $cb,
                |(a, b)| vec![Val::I64(a), Val::I32(b)],
                $ret_fn,
            ),
            [I64, I64] => wrap_async_sig::<T, (i64, i64), $ret_ty>(
                $engine,
                $store,
                $func_ty,
                $opts,
                $res,
                $cb,
                |(a, b)| vec![Val::I64(a), Val::I64(b)],
                $ret_fn,
            ),
            [I32, I32, I32] => wrap_async_sig::<T, (i32, i32, i32), $ret_ty>(
                $engine,
                $store,
                $func_ty,
                $opts,
                $res,
                $cb,
                |(a, b, c)| vec![Val::I32(a), Val::I32(b), Val::I32(c)],
                $ret_fn,
            ),
            [I32, I64, I32] => wrap_async_sig::<T, (i32, i64, i32), $ret_ty>(
                $engine,
                $store,
                $func_ty,
                $opts,
                $res,
                $cb,
                |(a, b, c)| vec![Val::I32(a), Val::I64(b), Val::I32(c)],
                $ret_fn,
            ),
            [I32, I32, I32, I32] => wrap_async_sig::<T, (i32, i32, i32, i32), $ret_ty>(
                $engine,
                $store,
                $func_ty,
                $opts,
                $res,
                $cb,
                |(a, b, c, d)| vec![Val::I32(a), Val::I32(b), Val::I32(c), Val::I32(d)],
                $ret_fn,
            ),
            [I32, I32, I64, I32] => wrap_async_sig::<T, (i32, i32, i64, i32), $ret_ty>(
                $engine,
                $store,
                $func_ty,
                $opts,
                $res,
                $cb,
                |(a, b, c, d)| vec![Val::I32(a), Val::I32(b), Val::I64(c), Val::I32(d)],
                $ret_fn,
            ),
            [I32, I32, I32, I32, I32] => wrap_async_sig::<T, (i32, i32, i32, i32, i32), $ret_ty>(
                $engine,
                $store,
                $func_ty,
                $opts,
                $res,
                $cb,
                |(a, b, c, d, e)| {
                    vec![
                        Val::I32(a),
                        Val::I32(b),
                        Val::I32(c),
                        Val::I32(d),
                        Val::I32(e),
                    ]
                },
                $ret_fn,
            ),
            [I32, I32, I32, I32, I32, I32] => {
                wrap_async_sig::<T, (i32, i32, i32, i32, i32, i32), $ret_ty>(
                    $engine,
                    $store,
                    $func_ty,
                    $opts,
                    $res,
                    $cb,
                    |(a, b, c, d, e, f)| {
                        vec![
                            Val::I32(a),
                            Val::I32(b),
                            Val::I32(c),
                            Val::I32(d),
                            Val::I32(e),
                            Val::I32(f),
                        ]
                    },
                    $ret_fn,
                )
            }
            [I32, I32, I32, I32, I32, I32, I32] => {
                wrap_async_sig::<T, (i32, i32, i32, i32, i32, i32, i32), $ret_ty>(
                    $engine,
                    $store,
                    $func_ty,
                    $opts,
                    $res,
                    $cb,
                    |(a, b, c, d, e, f, g)| {
                        vec![
                            Val::I32(a),
                            Val::I32(b),
                            Val::I32(c),
                            Val::I32(d),
                            Val::I32(e),
                            Val::I32(f),
                            Val::I32(g),
                        ]
                    },
                    $ret_fn,
                )
            }
            [I32, I32, I32, I32, I32, I32, I32, I32] => {
                wrap_async_sig::<T, (i32, i32, i32, i32, i32, i32, i32, i32), $ret_ty>(
                    $engine,
                    $store,
                    $func_ty,
                    $opts,
                    $res,
                    $cb,
                    |(a, b, c, d, e, f, g, h)| {
                        vec![
                            Val::I32(a),
                            Val::I32(b),
                            Val::I32(c),
                            Val::I32(d),
                            Val::I32(e),
                            Val::I32(f),
                            Val::I32(g),
                            Val::I32(h),
                        ]
                    },
                    $ret_fn,
                )
            }
            [I32, I32, I32, I32, I32, I32, I32, I32, I32] => {
                wrap_async_sig::<T, (i32, i32, i32, i32, i32, i32, i32, i32, i32), $ret_ty>(
                    $engine,
                    $store,
                    $func_ty,
                    $opts,
                    $res,
                    $cb,
                    |(a, b, c, d, e, f, g, h, i)| {
                        vec![
                            Val::I32(a),
                            Val::I32(b),
                            Val::I32(c),
                            Val::I32(d),
                            Val::I32(e),
                            Val::I32(f),
                            Val::I32(g),
                            Val::I32(h),
                            Val::I32(i),
                        ]
                    },
                    $ret_fn,
                )
            }
            [I32, I32, I32, I32, I32, I32, I32, I32, I32, I32] => {
                wrap_async_sig::<T, (i32, i32, i32, i32, i32, i32, i32, i32, i32, i32), $ret_ty>(
                    $engine,
                    $store,
                    $func_ty,
                    $opts,
                    $res,
                    $cb,
                    |(a, b, c, d, e, f, g, h, i, j)| {
                        vec![
                            Val::I32(a),
                            Val::I32(b),
                            Val::I32(c),
                            Val::I32(d),
                            Val::I32(e),
                            Val::I32(f),
                            Val::I32(g),
                            Val::I32(h),
                            Val::I32(i),
                            Val::I32(j),
                        ]
                    },
                    $ret_fn,
                )
            }
            other => Err(component_err(ComponentError::link(format!(
                "unsupported async host lowered parameter signature: {other:?}"
            )))),
        }
    }};
}

fn lower_async_callback_to_core_func<T: Send + 'static>(
    engine: &Engine,
    store: &mut StoreContextMut<'_, T>,
    func_ty: ComponentFuncType,
    runtime_opts: NativeCanonOptions,
    resources: NativeResources<T>,
    callback: NativeAsyncHostCallback<T>,
) -> Result<Func> {
    let core_sig = core_func_type_for_lower(&func_ty);
    let params = core_sig.params.as_slice();
    match core_sig.results.as_slice() {
        [] => dispatch_async_lower_for_ret!(
            engine,
            store,
            func_ty,
            runtime_opts,
            resources,
            callback,
            params,
            (),
            ret_unit
        ),
        [CoreValType::I32] => dispatch_async_lower_for_ret!(
            engine,
            store,
            func_ty,
            runtime_opts,
            resources,
            callback,
            params,
            i32,
            ret_i32
        ),
        [CoreValType::I64] => dispatch_async_lower_for_ret!(
            engine,
            store,
            func_ty,
            runtime_opts,
            resources,
            callback,
            params,
            i64,
            ret_i64
        ),
        [CoreValType::F32] => dispatch_async_lower_for_ret!(
            engine,
            store,
            func_ty,
            runtime_opts,
            resources,
            callback,
            params,
            f32,
            ret_f32
        ),
        [CoreValType::F64] => dispatch_async_lower_for_ret!(
            engine,
            store,
            func_ty,
            runtime_opts,
            resources,
            callback,
            params,
            f64,
            ret_f64
        ),
        other => Err(component_err(ComponentError::link(format!(
            "unsupported async host lowered result signature: {other:?}"
        )))),
    }
}

// -----------------------------------------------------------------------------
// Dynamic Core `Func` Async Dispatch (on Managed Guest Fibers)
// -----------------------------------------------------------------------------

async fn call_typed_async_with_result<T, P, R>(
    store: &mut Store<T>,
    func: Func,
    params: P,
    encode_ret: fn(R) -> Vec<Val>,
) -> Result<Vec<Val>>
where
    T: Send + 'static,
    P: WasmParams,
    R: WasmResults,
{
    let typed = func.typed::<P, R>(&*store)?;
    let out = typed
        .call_async(store, params)
        .await
        .map_err(trap_uncaught_wasm_exception)?;
    Ok(encode_ret(out))
}

fn enc_unit(_: ()) -> Vec<Val> {
    Vec::new()
}
fn enc_i32(v: i32) -> Vec<Val> {
    vec![Val::I32(v)]
}
fn enc_i64(v: i64) -> Vec<Val> {
    vec![Val::I64(v)]
}
fn enc_f32(v: f32) -> Vec<Val> {
    vec![Val::F32(v.to_bits())]
}
fn enc_f64(v: f64) -> Vec<Val> {
    vec![Val::F64(v.to_bits())]
}

macro_rules! dispatch_core_async_params {
    ($store:expr, $func:expr, $args:expr, $param_tys:expr, $ret_ty:ty, $enc:expr) => {{
        use AotValType::{F32, F64, I32, I64};
        match $param_tys {
            [] => call_typed_async_with_result::<T, (), $ret_ty>($store, $func, (), $enc).await,
            [I32] => {
                call_typed_async_with_result::<T, i32, $ret_ty>(
                    $store,
                    $func,
                    expect_i32($args[0])?,
                    $enc,
                )
                .await
            }
            [I64] => {
                call_typed_async_with_result::<T, i64, $ret_ty>(
                    $store,
                    $func,
                    expect_i64($args[0])?,
                    $enc,
                )
                .await
            }
            [F32] => {
                call_typed_async_with_result::<T, f32, $ret_ty>(
                    $store,
                    $func,
                    f32::from_bits(expect_f32($args[0])?),
                    $enc,
                )
                .await
            }
            [F64] => {
                call_typed_async_with_result::<T, f64, $ret_ty>(
                    $store,
                    $func,
                    f64::from_bits(expect_f64($args[0])?),
                    $enc,
                )
                .await
            }
            [I32, I32] => {
                call_typed_async_with_result::<T, (i32, i32), $ret_ty>(
                    $store,
                    $func,
                    (expect_i32($args[0])?, expect_i32($args[1])?),
                    $enc,
                )
                .await
            }
            [I32, I64] => {
                call_typed_async_with_result::<T, (i32, i64), $ret_ty>(
                    $store,
                    $func,
                    (expect_i32($args[0])?, expect_i64($args[1])?),
                    $enc,
                )
                .await
            }
            [I32, F32] => {
                call_typed_async_with_result::<T, (i32, f32), $ret_ty>(
                    $store,
                    $func,
                    (expect_i32($args[0])?, f32::from_bits(expect_f32($args[1])?)),
                    $enc,
                )
                .await
            }
            [I32, F64] => {
                call_typed_async_with_result::<T, (i32, f64), $ret_ty>(
                    $store,
                    $func,
                    (expect_i32($args[0])?, f64::from_bits(expect_f64($args[1])?)),
                    $enc,
                )
                .await
            }
            [I64, I32] => {
                call_typed_async_with_result::<T, (i64, i32), $ret_ty>(
                    $store,
                    $func,
                    (expect_i64($args[0])?, expect_i32($args[1])?),
                    $enc,
                )
                .await
            }
            [I64, I64] => {
                call_typed_async_with_result::<T, (i64, i64), $ret_ty>(
                    $store,
                    $func,
                    (expect_i64($args[0])?, expect_i64($args[1])?),
                    $enc,
                )
                .await
            }
            [F32, F32] => {
                call_typed_async_with_result::<T, (f32, f32), $ret_ty>(
                    $store,
                    $func,
                    (
                        f32::from_bits(expect_f32($args[0])?),
                        f32::from_bits(expect_f32($args[1])?),
                    ),
                    $enc,
                )
                .await
            }
            [F64, F64] => {
                call_typed_async_with_result::<T, (f64, f64), $ret_ty>(
                    $store,
                    $func,
                    (
                        f64::from_bits(expect_f64($args[0])?),
                        f64::from_bits(expect_f64($args[1])?),
                    ),
                    $enc,
                )
                .await
            }
            [I32, I32, I32] => {
                call_typed_async_with_result::<T, (i32, i32, i32), $ret_ty>(
                    $store,
                    $func,
                    (
                        expect_i32($args[0])?,
                        expect_i32($args[1])?,
                        expect_i32($args[2])?,
                    ),
                    $enc,
                )
                .await
            }
            [I32, I32, I64] => {
                call_typed_async_with_result::<T, (i32, i32, i64), $ret_ty>(
                    $store,
                    $func,
                    (
                        expect_i32($args[0])?,
                        expect_i32($args[1])?,
                        expect_i64($args[2])?,
                    ),
                    $enc,
                )
                .await
            }
            [I32, I64, I32] => {
                call_typed_async_with_result::<T, (i32, i64, i32), $ret_ty>(
                    $store,
                    $func,
                    (
                        expect_i32($args[0])?,
                        expect_i64($args[1])?,
                        expect_i32($args[2])?,
                    ),
                    $enc,
                )
                .await
            }
            [I32, I32, I32, I32] => {
                call_typed_async_with_result::<T, (i32, i32, i32, i32), $ret_ty>(
                    $store,
                    $func,
                    (
                        expect_i32($args[0])?,
                        expect_i32($args[1])?,
                        expect_i32($args[2])?,
                        expect_i32($args[3])?,
                    ),
                    $enc,
                )
                .await
            }
            [I32, I32, I32, I32, I32] => {
                call_typed_async_with_result::<T, (i32, i32, i32, i32, i32), $ret_ty>(
                    $store,
                    $func,
                    (
                        expect_i32($args[0])?,
                        expect_i32($args[1])?,
                        expect_i32($args[2])?,
                        expect_i32($args[3])?,
                        expect_i32($args[4])?,
                    ),
                    $enc,
                )
                .await
            }
            [I32, I32, I32, I32, I32, I32] => {
                call_typed_async_with_result::<T, (i32, i32, i32, i32, i32, i32), $ret_ty>(
                    $store,
                    $func,
                    (
                        expect_i32($args[0])?,
                        expect_i32($args[1])?,
                        expect_i32($args[2])?,
                        expect_i32($args[3])?,
                        expect_i32($args[4])?,
                        expect_i32($args[5])?,
                    ),
                    $enc,
                )
                .await
            }
            [I32, I32, I32, I32, I32, I32, I32] => {
                call_typed_async_with_result::<T, (i32, i32, i32, i32, i32, i32, i32), $ret_ty>(
                    $store,
                    $func,
                    (
                        expect_i32($args[0])?,
                        expect_i32($args[1])?,
                        expect_i32($args[2])?,
                        expect_i32($args[3])?,
                        expect_i32($args[4])?,
                        expect_i32($args[5])?,
                        expect_i32($args[6])?,
                    ),
                    $enc,
                )
                .await
            }
            [I32, I32, I32, I32, I32, I32, I32, I32] => call_typed_async_with_result::<
                T,
                (i32, i32, i32, i32, i32, i32, i32, i32),
                $ret_ty,
            >(
                $store,
                $func,
                (
                    expect_i32($args[0])?,
                    expect_i32($args[1])?,
                    expect_i32($args[2])?,
                    expect_i32($args[3])?,
                    expect_i32($args[4])?,
                    expect_i32($args[5])?,
                    expect_i32($args[6])?,
                    expect_i32($args[7])?,
                ),
                $enc,
            )
            .await,
            [I32, I32, I32, I32, I32, I32, I32, I32, I32] => {
                call_typed_async_with_result::<
                    T,
                    (i32, i32, i32, i32, i32, i32, i32, i32, i32),
                    $ret_ty,
                >(
                    $store,
                    $func,
                    (
                        expect_i32($args[0])?,
                        expect_i32($args[1])?,
                        expect_i32($args[2])?,
                        expect_i32($args[3])?,
                        expect_i32($args[4])?,
                        expect_i32($args[5])?,
                        expect_i32($args[6])?,
                        expect_i32($args[7])?,
                        expect_i32($args[8])?,
                    ),
                    $enc,
                )
                .await
            }
            [I32, I32, I32, I32, I32, I32, I32, I32, I32, I32] => {
                call_typed_async_with_result::<
                    T,
                    (i32, i32, i32, i32, i32, i32, i32, i32, i32, i32),
                    $ret_ty,
                >(
                    $store,
                    $func,
                    (
                        expect_i32($args[0])?,
                        expect_i32($args[1])?,
                        expect_i32($args[2])?,
                        expect_i32($args[3])?,
                        expect_i32($args[4])?,
                        expect_i32($args[5])?,
                        expect_i32($args[6])?,
                        expect_i32($args[7])?,
                        expect_i32($args[8])?,
                        expect_i32($args[9])?,
                    ),
                    $enc,
                )
                .await
            }
            [I64, I64, I64] => {
                call_typed_async_with_result::<T, (i64, i64, i64), $ret_ty>(
                    $store,
                    $func,
                    (
                        expect_i64($args[0])?,
                        expect_i64($args[1])?,
                        expect_i64($args[2])?,
                    ),
                    $enc,
                )
                .await
            }
            [I64, I64, I64, I64] => {
                call_typed_async_with_result::<T, (i64, i64, i64, i64), $ret_ty>(
                    $store,
                    $func,
                    (
                        expect_i64($args[0])?,
                        expect_i64($args[1])?,
                        expect_i64($args[2])?,
                        expect_i64($args[3])?,
                    ),
                    $enc,
                )
                .await
            }
            [I64, I64, I64, I64, I64] => {
                call_typed_async_with_result::<T, (i64, i64, i64, i64, i64), $ret_ty>(
                    $store,
                    $func,
                    (
                        expect_i64($args[0])?,
                        expect_i64($args[1])?,
                        expect_i64($args[2])?,
                        expect_i64($args[3])?,
                        expect_i64($args[4])?,
                    ),
                    $enc,
                )
                .await
            }
            [I64, I64, I64, I64, I64, I64] => {
                call_typed_async_with_result::<T, (i64, i64, i64, i64, i64, i64), $ret_ty>(
                    $store,
                    $func,
                    (
                        expect_i64($args[0])?,
                        expect_i64($args[1])?,
                        expect_i64($args[2])?,
                        expect_i64($args[3])?,
                        expect_i64($args[4])?,
                        expect_i64($args[5])?,
                    ),
                    $enc,
                )
                .await
            }
            [I64, I64, I64, I64, I64, I64, I64] => {
                call_typed_async_with_result::<T, (i64, i64, i64, i64, i64, i64, i64), $ret_ty>(
                    $store,
                    $func,
                    (
                        expect_i64($args[0])?,
                        expect_i64($args[1])?,
                        expect_i64($args[2])?,
                        expect_i64($args[3])?,
                        expect_i64($args[4])?,
                        expect_i64($args[5])?,
                        expect_i64($args[6])?,
                    ),
                    $enc,
                )
                .await
            }
            [I64, I64, I64, I64, I64, I64, I64, I64] => call_typed_async_with_result::<
                T,
                (i64, i64, i64, i64, i64, i64, i64, i64),
                $ret_ty,
            >(
                $store,
                $func,
                (
                    expect_i64($args[0])?,
                    expect_i64($args[1])?,
                    expect_i64($args[2])?,
                    expect_i64($args[3])?,
                    expect_i64($args[4])?,
                    expect_i64($args[5])?,
                    expect_i64($args[6])?,
                    expect_i64($args[7])?,
                ),
                $enc,
            )
            .await,
            [I64, I64, I64, I64, I64, I64, I64, I64, I64] => {
                call_typed_async_with_result::<
                    T,
                    (i64, i64, i64, i64, i64, i64, i64, i64, i64),
                    $ret_ty,
                >(
                    $store,
                    $func,
                    (
                        expect_i64($args[0])?,
                        expect_i64($args[1])?,
                        expect_i64($args[2])?,
                        expect_i64($args[3])?,
                        expect_i64($args[4])?,
                        expect_i64($args[5])?,
                        expect_i64($args[6])?,
                        expect_i64($args[7])?,
                        expect_i64($args[8])?,
                    ),
                    $enc,
                )
                .await
            }
            [I64, I64, I64, I64, I64, I64, I64, I64, I64, I64] => {
                call_typed_async_with_result::<
                    T,
                    (i64, i64, i64, i64, i64, i64, i64, i64, i64, i64),
                    $ret_ty,
                >(
                    $store,
                    $func,
                    (
                        expect_i64($args[0])?,
                        expect_i64($args[1])?,
                        expect_i64($args[2])?,
                        expect_i64($args[3])?,
                        expect_i64($args[4])?,
                        expect_i64($args[5])?,
                        expect_i64($args[6])?,
                        expect_i64($args[7])?,
                        expect_i64($args[8])?,
                        expect_i64($args[9])?,
                    ),
                    $enc,
                )
                .await
            }
            [I64, I32, I32] => {
                call_typed_async_with_result::<T, (i64, i32, i32), $ret_ty>(
                    $store,
                    $func,
                    (
                        expect_i64($args[0])?,
                        expect_i32($args[1])?,
                        expect_i32($args[2])?,
                    ),
                    $enc,
                )
                .await
            }
            [I32, I64, I64] => {
                call_typed_async_with_result::<T, (i32, i64, i64), $ret_ty>(
                    $store,
                    $func,
                    (
                        expect_i32($args[0])?,
                        expect_i64($args[1])?,
                        expect_i64($args[2])?,
                    ),
                    $enc,
                )
                .await
            }
            [I64, I64, I32] => {
                call_typed_async_with_result::<T, (i64, i64, i32), $ret_ty>(
                    $store,
                    $func,
                    (
                        expect_i64($args[0])?,
                        expect_i64($args[1])?,
                        expect_i32($args[2])?,
                    ),
                    $enc,
                )
                .await
            }
            [I32, I32, I32, I64] => {
                call_typed_async_with_result::<T, (i32, i32, i32, i64), $ret_ty>(
                    $store,
                    $func,
                    (
                        expect_i32($args[0])?,
                        expect_i32($args[1])?,
                        expect_i32($args[2])?,
                        expect_i64($args[3])?,
                    ),
                    $enc,
                )
                .await
            }
            [I32, I32, I64, I32] => {
                call_typed_async_with_result::<T, (i32, i32, i64, i32), $ret_ty>(
                    $store,
                    $func,
                    (
                        expect_i32($args[0])?,
                        expect_i32($args[1])?,
                        expect_i64($args[2])?,
                        expect_i32($args[3])?,
                    ),
                    $enc,
                )
                .await
            }
            [I32, I64, I32, I32] => {
                call_typed_async_with_result::<T, (i32, i64, i32, i32), $ret_ty>(
                    $store,
                    $func,
                    (
                        expect_i32($args[0])?,
                        expect_i64($args[1])?,
                        expect_i32($args[2])?,
                        expect_i32($args[3])?,
                    ),
                    $enc,
                )
                .await
            }
            [I32, I32, I32, I32, I64] => {
                call_typed_async_with_result::<T, (i32, i32, i32, i32, i64), $ret_ty>(
                    $store,
                    $func,
                    (
                        expect_i32($args[0])?,
                        expect_i32($args[1])?,
                        expect_i32($args[2])?,
                        expect_i32($args[3])?,
                        expect_i64($args[4])?,
                    ),
                    $enc,
                )
                .await
            }
            [I32, I32, I32, I32, I32, I64] => {
                call_typed_async_with_result::<T, (i32, i32, i32, i32, i32, i64), $ret_ty>(
                    $store,
                    $func,
                    (
                        expect_i32($args[0])?,
                        expect_i32($args[1])?,
                        expect_i32($args[2])?,
                        expect_i32($args[3])?,
                        expect_i32($args[4])?,
                        expect_i64($args[5])?,
                    ),
                    $enc,
                )
                .await
            }
            [I32, I32, I32, I32, I32, I32, I64] => {
                call_typed_async_with_result::<T, (i32, i32, i32, i32, i32, i32, i64), $ret_ty>(
                    $store,
                    $func,
                    (
                        expect_i32($args[0])?,
                        expect_i32($args[1])?,
                        expect_i32($args[2])?,
                        expect_i32($args[3])?,
                        expect_i32($args[4])?,
                        expect_i32($args[5])?,
                        expect_i64($args[6])?,
                    ),
                    $enc,
                )
                .await
            }
            // Signature-independent dynamic async dispatch via `Func::call_async` for >10 flat
            // params or uncommon mixed-type flat shapes so every signature runs on a managed
            // guard-page-protected OS fiber with zero synchronous fallback.
            _ => {
                let ft = $func.ty(&*$store);
                let mut rets: Vec<Val> = ft
                    .results()
                    .map(|vt| match vt {
                        AotValType::I32 => Val::I32(0),
                        AotValType::I64 => Val::I64(0),
                        AotValType::F32 => Val::F32(0),
                        AotValType::F64 => Val::F64(0),
                        AotValType::V128 => Val::V128(0),
                        AotValType::Ref(_) => Val::AnyRef(None),
                    })
                    .collect();
                $func
                    .call_async($store.as_context_mut(), $args, &mut rets)
                    .await
                    .map_err(trap_uncaught_wasm_exception)?;
                Ok(rets)
            }
        }
    }};
}

/// Invokes a core WebAssembly [`Func`] asynchronously on a managed guest fiber via
/// [`wtime_aot_host::TypedFunc::call_async`].
pub(crate) async fn call_core_func_async_typed<T: Send + 'static>(
    store: &mut Store<T>,
    func: Func,
    args: &[Val],
) -> Result<Vec<Val>> {
    let ft = func.ty(&*store);
    let param_tys: Vec<AotValType> = ft.params().collect();
    let result_tys: Vec<AotValType> = ft.results().collect();
    match result_tys.as_slice() {
        [] => {
            dispatch_core_async_params!(store, func, args, param_tys.as_slice(), (), enc_unit)
        }
        [AotValType::I32] => {
            dispatch_core_async_params!(store, func, args, param_tys.as_slice(), i32, enc_i32)
        }
        [AotValType::I64] => {
            dispatch_core_async_params!(store, func, args, param_tys.as_slice(), i64, enc_i64)
        }
        [AotValType::F32] => {
            dispatch_core_async_params!(store, func, args, param_tys.as_slice(), f32, enc_f32)
        }
        [AotValType::F64] => {
            dispatch_core_async_params!(store, func, args, param_tys.as_slice(), f64, enc_f64)
        }
        _ => {
            let mut rets: Vec<Val> = result_tys
                .into_iter()
                .map(|vt| match vt {
                    AotValType::I32 => Val::I32(0),
                    AotValType::I64 => Val::I64(0),
                    AotValType::F32 => Val::F32(0),
                    AotValType::F64 => Val::F64(0),
                    AotValType::V128 => Val::V128(0),
                    AotValType::Ref(_) => Val::AnyRef(None),
                })
                .collect();
            func.call_async(store.as_context_mut(), args, &mut rets)
                .await
                .map_err(trap_uncaught_wasm_exception)?;
            Ok(rets)
        }
    }
}

/// Executes a batch of `(align, size)` `cabi_realloc` allocations asynchronously on managed guest
/// fibers while holding [`MayLeaveGuard`], validating each returned pointer against linear memory.
pub(crate) async fn prealloc_guest_ptrs_async<T: Send + 'static>(
    store: &mut Store<T>,
    opts: &NativeCanonOptions,
    realloc_typed: Option<TypedFunc<(i32, i32, i32, i32), i32>>,
    allocs: &[(u32, u32)],
) -> Result<VecDeque<(u32, u32, u32)>> {
    if allocs.is_empty() {
        return Ok(VecDeque::new());
    }
    let mem = require_memory(&*store, opts)?;
    let realloc = match realloc_typed {
        Some(tf) => tf,
        None => {
            let rf = opts.realloc.ok_or_else(|| {
                component_err(ComponentError::canon(
                    "canonical realloc function is required to allocate guest memory",
                ))
            })?;
            rf.typed::<(i32, i32, i32, i32), i32>(&*store)?
        }
    };
    let mut out = VecDeque::with_capacity(allocs.len());
    let _may_leave = MayLeaveGuard::enter(opts.may_leave.as_ref());
    for &(align, size) in allocs {
        if size == 0 {
            continue;
        }
        let ptr = realloc
            .call_async(&mut *store, (0, 0, align as i32, size as i32))
            .await
            .map_err(trap_uncaught_wasm_exception)? as u32;
        check_aligned_range(&*store, mem, ptr, align, size)?;
        out.push_back((align, size, ptr));
    }
    Ok(out)
}

/// Invokes a `canon lift`-ed native component function asynchronously on a managed guest fiber.
pub(crate) fn invoke_lifted_async<'a, T: Send + 'static>(
    store: &'a mut Store<T>,
    core_func: Func,
    func_ty: Arc<ComponentFuncType>,
    opts: NativeCanonOptions,
    resources: NativeResources<T>,
    args: Vec<ComponentVal>,
) -> ComponentCallAsync<'a, Option<ComponentVal>> {
    ComponentCallAsync::new(async move {
        let mut allocs = Vec::new();
        collect_lifted_arg_allocs(&func_ty, &opts, &args, &mut allocs)?;
        let prealloc = prealloc_guest_ptrs_async(&mut *store, &opts, None, &allocs).await?;
        let (core_args, borrow_guard, arg_transfers) = {
            let _prealloc_guard = PreallocGuestGuard::enter(prealloc);
            let mut ctx = store.as_context_mut();
            prepare_lifted_args(&mut ctx, &func_ty, &opts, resources.table(), &args)?
        };
        let mut arg_guard =
            AsyncTransferRollbackGuard::new(resources.clone(), borrow_guard, arg_transfers);
        let raw_results = call_core_func_async_typed(&mut *store, core_func, &core_args).await?;
        // Guest core function has run and taken ownership of any transferred `own<R>` arguments.
        arg_guard.disarm_transfers();
        let lifted = {
            let ctx = store.as_context_mut();
            match lift_lifted_results(&ctx, &func_ty, &opts, &resources, &raw_results) {
                Ok(v) => v,
                Err(err) => {
                    arg_guard.release_borrows();
                    return Err(err);
                }
            }
        };
        if let Some(post_return) = opts.post_return {
            let pr_res = {
                let _may_leave = MayLeaveGuard::enter(opts.may_leave.as_ref());
                call_core_func_async_typed(&mut *store, post_return, &raw_results)
                    .await
                    .and_then(|pr_results| {
                        if !pr_results.is_empty() {
                            Err(component_err(ComponentError::canon(
                                "post-return function must return 0 values",
                            )))
                        } else {
                            Ok(())
                        }
                    })
            };
            if let Err(err) = pr_res {
                if let Some(val) = lifted.as_ref() {
                    let mut ctx = store.as_context_mut();
                    resources.drop_owned_handles_in_val(&mut ctx, val);
                }
                arg_guard.release_borrows();
                return Err(err);
            }
        }
        arg_guard.release_borrows();
        Ok(lifted)
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{Read, Write};
    use std::net::{TcpListener, TcpStream};
    use std::sync::atomic::AtomicUsize;

    fn connected_nonblocking_pair() -> (TcpStream, TcpStream) {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind loopback");
        let addr = listener.local_addr().expect("local addr");
        let client = TcpStream::connect(addr).expect("connect client");
        let (server, _) = listener.accept().expect("accept server");
        client.set_nonblocking(true).expect("client nonblocking");
        server.set_nonblocking(true).expect("server nonblocking");
        (client, server)
    }

    struct ChildFlagWaker {
        ready: Arc<AtomicBool>,
        wake_count: Arc<AtomicUsize>,
        parent: Waker,
    }

    impl Wake for ChildFlagWaker {
        fn wake(self: Arc<Self>) {
            self.ready.store(true, Ordering::Release);
            self.wake_count.fetch_add(1, Ordering::AcqRel);
            self.parent.wake_by_ref();
        }

        fn wake_by_ref(self: &Arc<Self>) {
            self.ready.store(true, Ordering::Release);
            self.wake_count.fetch_add(1, Ordering::AcqRel);
            self.parent.wake_by_ref();
        }
    }

    struct WaitReadableFuture {
        stream: TcpStream,
        io_guard: Option<ReactorIoGuard>,
    }

    impl Future for WaitReadableFuture {
        type Output = io::Result<Vec<u8>>;

        fn poll(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
            self.io_guard = None;
            let mut buf = [0u8; 64];
            match self.stream.read(&mut buf) {
                Ok(n) => Poll::Ready(Ok(buf[..n].to_vec())),
                Err(e) if e.kind() == io::ErrorKind::WouldBlock => {
                    match register_current_tcp_stream(&self.stream, ReactorInterest::READABLE, cx) {
                        Some(Ok(guard)) => {
                            self.io_guard = Some(guard);
                            Poll::Pending
                        }
                        Some(Err(err)) => Poll::Ready(Err(err)),
                        None => Poll::Ready(Err(io::Error::other("no active reactor"))),
                    }
                }
                Err(e) => Poll::Ready(Err(e)),
            }
        }
    }

    #[test]
    fn self_waking_task_does_not_starve_ready_sockets_in_run_concurrent_and_block_on() {
        // 1. run_concurrent: task 0 continuously self-wakes while task 1 awaits TCP data.
        let (mut writer, reader) = connected_nonblocking_pair();
        let stop = Arc::new(AtomicBool::new(false));
        let stop_spinner = Arc::clone(&stop);
        let stop_reader = Arc::clone(&stop);
        let spin_polls = Arc::new(AtomicUsize::new(0));
        let spin_polls_bg = Arc::clone(&spin_polls);

        let writer_thread = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(15));
            writer.write_all(b"unstarved").expect("write unstarved");
        });

        struct Spinner {
            stop: Arc<AtomicBool>,
            polls: Arc<AtomicUsize>,
        }
        impl Future for Spinner {
            type Output = Vec<u8>;
            fn poll(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
                self.polls.fetch_add(1, Ordering::Relaxed);
                if self.stop.load(Ordering::Acquire) {
                    return Poll::Ready(b"spun".to_vec());
                }
                cx.waker().wake_by_ref();
                Poll::Pending
            }
        }

        let start = Instant::now();
        let outs = run_concurrent(vec![
            Box::pin(Spinner {
                stop: stop_spinner,
                polls: spin_polls_bg,
            }),
            Box::pin(async move {
                let data = WaitReadableFuture {
                    stream: reader,
                    io_guard: None,
                }
                .await
                .expect("socket read must not starve");
                stop_reader.store(true, Ordering::Release);
                data
            }),
        ]);
        writer_thread.join().unwrap();
        assert_eq!(outs[0], b"spun");
        assert_eq!(outs[1], b"unstarved");
        assert!(spin_polls.load(Ordering::Relaxed) >= 1);
        assert!(
            start.elapsed() < Duration::from_secs(2),
            "socket starved behind self-waking task: {:?}",
            start.elapsed()
        );

        // 2. block_on: single future that self-wakes on every poll while awaiting a socket.
        let (mut writer2, reader2) = connected_nonblocking_pair();
        let writer2_thread = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(15));
            writer2.write_all(b"block-on-ok").expect("write block-on");
        });

        struct SelfWakingSelect {
            io_fut: WaitReadableFuture,
        }
        impl Future for SelfWakingSelect {
            type Output = Vec<u8>;
            fn poll(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
                if let Poll::Ready(res) = Pin::new(&mut self.io_fut).poll(cx) {
                    return Poll::Ready(res.unwrap());
                }
                cx.waker().wake_by_ref();
                Poll::Pending
            }
        }

        let start2 = Instant::now();
        let got2 = block_on(SelfWakingSelect {
            io_fut: WaitReadableFuture {
                stream: reader2,
                io_guard: None,
            },
        });
        writer2_thread.join().unwrap();
        assert_eq!(got2, b"block-on-ok");
        assert!(start2.elapsed() < Duration::from_secs(2));
    }

    #[test]
    fn custom_combinator_waker_wakes_for_both_sockets_and_timers() {
        let (mut writer, reader) = connected_nonblocking_pair();
        let writer_thread = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(15));
            writer.write_all(b"combo-io").expect("write combo-io");
        });

        // Combinator that ONLY polls a child future when its dedicated sub-waker fired!
        struct GatedCombinator<F> {
            child: Pin<Box<F>>,
            child_ready: Arc<AtomicBool>,
            wake_count: Arc<AtomicUsize>,
        }
        impl<F: Future> Future for GatedCombinator<F> {
            type Output = (F::Output, usize);
            fn poll(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
                if !self.child_ready.swap(false, Ordering::AcqRel) {
                    return Poll::Pending;
                }
                let sub_waker = Waker::from(Arc::new(ChildFlagWaker {
                    ready: Arc::clone(&self.child_ready),
                    wake_count: Arc::clone(&self.wake_count),
                    parent: cx.waker().clone(),
                }));
                let mut sub_cx = Context::from_waker(&sub_waker);
                match self.child.as_mut().poll(&mut sub_cx) {
                    Poll::Ready(out) => Poll::Ready((out, self.wake_count.load(Ordering::Acquire))),
                    Poll::Pending => Poll::Pending,
                }
            }
        }

        // Socket wait under custom combinator waker.
        let (io_res, io_wakes) = block_on(GatedCombinator {
            child: Box::pin(WaitReadableFuture {
                stream: reader,
                io_guard: None,
            }),
            child_ready: Arc::new(AtomicBool::new(true)),
            wake_count: Arc::new(AtomicUsize::new(0)),
        });
        writer_thread.join().unwrap();
        assert_eq!(io_res.unwrap(), b"combo-io");
        assert!(io_wakes >= 1, "expected sub-waker to fire on socket event");

        // Timer wait under custom combinator waker.
        let ((), timer_wakes) = block_on(GatedCombinator {
            child: Box::pin(sleep_until(Instant::now() + Duration::from_millis(15))),
            child_ready: Arc::new(AtomicBool::new(true)),
            wake_count: Arc::new(AtomicUsize::new(0)),
        });
        assert!(
            timer_wakes >= 1,
            "expected sub-waker to fire on timer expiry"
        );
    }

    #[test]
    fn cancellable_timer_registration_compacts_heap_and_prevents_stale_wakeups() {
        let hub = ReactorHub::new(1);
        let rt = AsyncComponentRuntime::new();

        let hub_check = Arc::clone(&hub);
        let results = rt.run_concurrent_with_hub(
            Arc::clone(&hub),
            vec![Box::pin(async move {
                // Repeatedly re-arm a single TimerRegistration with 500 distinct deadlines:
                // live active_timers must stay 1 and heap length must stay compacted (<= 65).
                struct RepollTimerTest {
                    hub: Arc<ReactorHub>,
                    reg: TimerRegistration,
                    step: usize,
                }
                impl Future for RepollTimerTest {
                    type Output = (usize, usize);
                    fn poll(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
                        if self.step < 500 {
                            self.step += 1;
                            let dl = Instant::now()
                                + Duration::from_secs(60)
                                + Duration::from_millis(self.step as u64);
                            self.reg.arm(cx, dl);
                            cx.waker().wake_by_ref();
                            return Poll::Pending;
                        }
                        let (live, heap_len) = {
                            let g = self.hub.state.lock().unwrap();
                            (g.active_timers.len(), g.timers.len())
                        };
                        self.reg.cancel();
                        Poll::Ready((live, heap_len))
                    }
                }

                let (live, heap_len) = RepollTimerTest {
                    hub: Arc::clone(&hub_check),
                    reg: TimerRegistration::new(),
                    step: 0,
                }
                .await;
                assert_eq!(live, 1);
                assert!(
                    heap_len <= 65,
                    "timer heap grew unbounded across repolls: {heap_len}"
                );

                // Arm a short 10ms timer with a probe waker, then drop/cancel it immediately.
                // After sleeping 30ms, the cancelled timer MUST NOT wake the probe waker.
                let stale_wakes = Arc::new(AtomicUsize::new(0));
                struct CountingWaker(Arc<AtomicUsize>);
                impl Wake for CountingWaker {
                    fn wake(self: Arc<Self>) {
                        self.0.fetch_add(1, Ordering::AcqRel);
                    }
                    fn wake_by_ref(self: &Arc<Self>) {
                        self.0.fetch_add(1, Ordering::AcqRel);
                    }
                }
                let probe_waker = Waker::from(Arc::new(CountingWaker(Arc::clone(&stale_wakes))));
                let probe_cx = Context::from_waker(&probe_waker);
                let mut reg = TimerRegistration::new();
                reg.arm(&probe_cx, Instant::now() + Duration::from_millis(10));
                drop(reg);

                sleep_until(Instant::now() + Duration::from_millis(30)).await;
                assert_eq!(
                    stale_wakes.load(Ordering::Acquire),
                    0,
                    "cancelled TimerRegistration delivered stale wakeup"
                );
                let live_after = hub_check.state.lock().unwrap().active_timers.len();
                assert_eq!(live_after, 0);
            })],
        );
        assert_eq!(results.len(), 1);
    }

    #[test]
    fn retained_task_waker_holds_weak_hub_and_does_not_keep_reactor_alive() {
        let weak_hub: Arc<Mutex<Option<Weak<ReactorHub>>>> = Arc::new(Mutex::new(None));
        let weak_capture = Arc::clone(&weak_hub);

        let retained_waker = block_on(std::future::poll_fn(move |cx| {
            ACTIVE_REACTOR.with(|cell| {
                if let Some(hub) = cell.borrow().as_ref() {
                    *weak_capture.lock().unwrap() = Some(Arc::downgrade(hub));
                }
            });
            Poll::Ready(cx.waker().clone())
        }));

        let weak = weak_hub
            .lock()
            .unwrap()
            .take()
            .expect("captured active ReactorHub");
        assert_eq!(
            weak.strong_count(),
            0,
            "retained external TaskWaker must not keep ReactorHub / OsReactor alive"
        );
        assert!(weak.upgrade().is_none());

        // Waking after executor exit must remain a completely safe no-op.
        retained_waker.wake_by_ref();
        retained_waker.wake();
    }

    #[test]
    fn fallback_scheduler_runs_timers_and_returns_io_error_for_socket_waits_without_panicking() {
        let hub = ReactorHub::new_fallback(
            1,
            io::Error::new(io::ErrorKind::Unsupported, "simulated reactor unavailable"),
        );
        let rt = AsyncComponentRuntime::new();
        let (_peer, stream) = connected_nonblocking_pair();

        let results = rt.run_concurrent_with_hub(
            hub,
            vec![Box::pin(async move {
                // Timers work smoothly on the Condvar fallback scheduler without panicking.
                let t0 = Instant::now();
                sleep_until(t0 + Duration::from_millis(15)).await;
                assert!(t0.elapsed() >= Duration::from_millis(10));

                // Socket I/O wait returns clean io::Error instead of panicking.
                let err = WaitReadableFuture {
                    stream,
                    io_guard: None,
                }
                .await
                .unwrap_err();
                assert_eq!(err.kind(), io::ErrorKind::Unsupported);
                42u32
            })],
        );
        assert_eq!(results, vec![42]);
    }
}
