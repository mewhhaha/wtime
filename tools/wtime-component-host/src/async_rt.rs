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
use std::sync::{Arc, Mutex};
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

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
enum IoHandleKey {
    #[cfg(unix)]
    Fd(std::os::fd::RawFd),
    #[cfg(windows)]
    Socket(std::os::windows::io::RawSocket),
    #[cfg(not(any(unix, windows)))]
    Unsupported(u64),
}

impl IoHandleKey {
    fn from_tcp_stream(stream: &TcpStream) -> Self {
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

    fn from_tcp_listener(listener: &TcpListener) -> Self {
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

    fn from_udp_socket(socket: &UdpSocket) -> Self {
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

#[derive(Clone, Copy, Debug)]
struct IoWaiterEntry {
    waiter_id: u64,
    task_id: usize,
    generation: u64,
}

struct HandleWaiters {
    token: ReactorToken,
    waiters: Vec<IoWaiterEntry>,
    registered_interest: ReactorInterest,
}

struct ReactorState {
    ready: VecDeque<usize>,
    queued: Vec<bool>,
    alive: Vec<bool>,
    generations: Vec<u64>,
    free_ids: Vec<usize>,
    /// Binary-heap timer wheel: `Reverse((deadline, seq, task_id, generation))`.
    timers: BinaryHeap<Reverse<(Instant, u64, usize, u64)>>,
    next_timer_seq: u64,
    /// Active OS reactor registrations keyed by OS handle.
    by_handle: HashMap<IoHandleKey, HandleWaiters>,
    /// Reverse lookup from `ReactorToken` to `IoHandleKey`.
    by_token: HashMap<ReactorToken, IoHandleKey>,
    next_token: u64,
    next_waiter_id: u64,
}

struct ReactorHub {
    reactor: OsReactor,
    waker: ReactorWaker,
    state: Mutex<ReactorState>,
}

impl ReactorHub {
    fn new(initial_tasks: usize) -> Arc<Self> {
        let reactor = OsReactor::new().expect("failed to initialize cross-platform OS reactor");
        let waker = reactor.waker();
        let mut ready = VecDeque::with_capacity(initial_tasks);
        for i in 0..initial_tasks {
            ready.push_back(i);
        }
        Arc::new(Self {
            reactor,
            waker,
            state: Mutex::new(ReactorState {
                ready,
                queued: vec![true; initial_tasks],
                alive: vec![true; initial_tasks],
                generations: vec![0; initial_tasks],
                free_ids: Vec::new(),
                timers: BinaryHeap::new(),
                next_timer_seq: 0,
                by_handle: HashMap::new(),
                by_token: HashMap::new(),
                next_token: 1,
                next_waiter_id: 1,
            }),
        })
    }

    fn alloc_task(&self) -> (usize, u64) {
        let (task_id, generation) = {
            let mut guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
            if let Some(id) = guard.free_ids.pop() {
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
            }
        };
        let _ = self.waker.wake();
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
        let should_wake = {
            let mut guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
            if guard.alive.get(task_id).copied().unwrap_or(false)
                && guard.generations.get(task_id).copied() == Some(generation)
                && !guard.queued[task_id]
            {
                guard.queued[task_id] = true;
                guard.ready.push_back(task_id);
                true
            } else {
                false
            }
        };
        if should_wake {
            let _ = self.waker.wake();
        }
    }

    fn register_deadline(&self, task_id: usize, generation: u64, deadline: Instant) {
        let now = Instant::now();
        if deadline <= now {
            self.mark_ready(task_id, generation);
            return;
        }
        let should_wake = {
            let mut guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
            if !guard.alive.get(task_id).copied().unwrap_or(false)
                || guard.generations.get(task_id).copied() != Some(generation)
            {
                return;
            }
            let earlier_than_head = guard
                .timers
                .peek()
                .is_none_or(|Reverse((head, _, _, _))| deadline < *head);
            let seq = guard.next_timer_seq;
            guard.next_timer_seq = seq.wrapping_add(1);
            guard
                .timers
                .push(Reverse((deadline, seq, task_id, generation)));
            earlier_than_head
        };
        if should_wake {
            let _ = self.waker.wake();
        }
    }

    fn register_io<FReg, FRereg>(
        self: &Arc<Self>,
        key: IoHandleKey,
        task_id: usize,
        generation: u64,
        interest: ReactorInterest,
        register_fn: FReg,
        reregister_fn: FRereg,
    ) -> io::Result<ReactorIoGuard>
    where
        FReg: Fn(&OsReactor, ReactorToken, ReactorInterest) -> io::Result<()>,
        FRereg: Fn(&OsReactor, ReactorToken, ReactorInterest) -> io::Result<()>,
    {
        let mut guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
        let waiter_id = guard.next_waiter_id;
        guard.next_waiter_id = waiter_id.wrapping_add(1);

        if let Some(entry) = guard.by_handle.get_mut(&key) {
            let combined = entry.registered_interest | interest;
            if combined != entry.registered_interest {
                reregister_fn(&self.reactor, entry.token, combined)?;
                entry.registered_interest = combined;
            }
            entry.waiters.push(IoWaiterEntry {
                waiter_id,
                task_id,
                generation,
            });
            let token = entry.token;
            return Ok(ReactorIoGuard {
                hub: Arc::clone(self),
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

        if let Err(err) = register_fn(&self.reactor, token, interest) {
            if err.kind() == io::ErrorKind::AlreadyExists {
                reregister_fn(&self.reactor, token, interest)?;
            } else {
                return Err(err);
            }
        }

        guard.by_token.insert(token, key);
        guard.by_handle.insert(
            key,
            HandleWaiters {
                token,
                waiters: vec![IoWaiterEntry {
                    waiter_id,
                    task_id,
                    generation,
                }],
                registered_interest: interest,
            },
        );

        Ok(ReactorIoGuard {
            hub: Arc::clone(self),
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
            let _ = self.reactor.deregister_token(token);
        }
    }

    fn drain_ready_and_expired(&self, batch: &mut Vec<(usize, u64)>) {
        batch.clear();
        let mut guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
        let now = Instant::now();
        while let Some(&Reverse((deadline, _, task_id, generation))) = guard.timers.peek() {
            if deadline > now {
                break;
            }
            let _ = guard.timers.pop();
            if guard.alive.get(task_id).copied().unwrap_or(false)
                && guard.generations.get(task_id).copied() == Some(generation)
                && !guard.queued[task_id]
            {
                guard.queued[task_id] = true;
                guard.ready.push_back(task_id);
            }
        }
        while let Some(id) = guard.ready.pop_front() {
            guard.queued[id] = false;
            if guard.alive.get(id).copied().unwrap_or(false) {
                let generation = guard.generations[id];
                batch.push((id, generation));
            }
        }
    }

    /// Computes how long to park in `OsReactor::poll`, or returns `None` when runnable tasks or
    /// expired timers are already pending.
    fn next_poll_timeout(&self, fallback: Duration) -> Option<Option<Duration>> {
        let mut guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
        if !guard.ready.is_empty() {
            return None;
        }
        let now = Instant::now();
        while let Some(&Reverse((deadline, _, task_id, generation))) = guard.timers.peek() {
            if !guard.alive.get(task_id).copied().unwrap_or(false)
                || guard.generations.get(task_id).copied() != Some(generation)
            {
                let _ = guard.timers.pop();
                continue;
            }
            if deadline <= now {
                return None;
            }
            return Some(Some(deadline.saturating_duration_since(now)));
        }
        Some(Some(fallback))
    }

    fn dispatch_io_events(&self, events: &[ReactorEvent]) {
        if events.is_empty() {
            return;
        }
        let mut guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
        for ev in events {
            let Some(key) = guard.by_token.remove(&ev.token) else {
                let _ = self.reactor.deregister_token(ev.token);
                continue;
            };
            let _ = self.reactor.deregister_token(ev.token);
            if let Some(entry) = guard.by_handle.remove(&key) {
                for w in entry.waiters {
                    if guard.alive.get(w.task_id).copied().unwrap_or(false)
                        && guard.generations.get(w.task_id).copied() == Some(w.generation)
                        && !guard.queued[w.task_id]
                    {
                        guard.queued[w.task_id] = true;
                        guard.ready.push_back(w.task_id);
                    }
                }
            }
        }
    }
}

/// RAII guard deregistering an OS socket interest from the active [`AsyncComponentRuntime`]
/// [`OsReactor`] when dropped or cancelled so tokens never leak.
pub(crate) struct ReactorIoGuard {
    hub: Arc<ReactorHub>,
    key: IoHandleKey,
    token: ReactorToken,
    waiter_id: u64,
}

impl Drop for ReactorIoGuard {
    fn drop(&mut self) {
        self.hub
            .deregister_waiter(self.key, self.token, self.waiter_id);
    }
}

const _: () = {
    const fn assert_send_sync<T: Send + Sync>() {}
    assert_send_sync::<ReactorIoGuard>();
};

struct TaskWaker {
    task_id: usize,
    generation: u64,
    hub: Arc<ReactorHub>,
}

impl Wake for TaskWaker {
    fn wake(self: Arc<Self>) {
        self.hub.mark_ready(self.task_id, self.generation);
    }

    fn wake_by_ref(self: &Arc<Self>) {
        self.hub.mark_ready(self.task_id, self.generation);
    }
}

thread_local! {
    static ACTIVE_REACTOR: RefCell<Option<(Arc<ReactorHub>, usize, u64)>> = const { RefCell::new(None) };
}

struct ReactorScopeGuard {
    prev: Option<(Arc<ReactorHub>, usize, u64)>,
}

impl ReactorScopeGuard {
    fn enter(hub: Arc<ReactorHub>, task_id: usize, generation: u64) -> Self {
        let prev =
            ACTIVE_REACTOR.with(|cell| cell.borrow_mut().replace((hub, task_id, generation)));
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

/// Registers an interest deadline on the currently active single-threaded
/// [`AsyncComponentRuntime`] reactor's binary-heap timer wheel, if one is driving this thread.
///
/// Returns `true` when registered with [`AsyncComponentRuntime`] (zero spawned timer threads),
/// or `false` when polled by an external async executor.
pub(crate) fn register_reactor_deadline(deadline: Instant) -> bool {
    ACTIVE_REACTOR.with(|cell| {
        if let Some((hub, task_id, generation)) = cell.borrow().as_ref() {
            hub.register_deadline(*task_id, *generation, deadline);
            true
        } else {
            false
        }
    })
}

/// Schedules a wakeup for `cx` at `deadline` using [`AsyncComponentRuntime`]'s binary-heap timer
/// wheel when active (zero spawned threads), or falling back to a detached timer wake only when
/// polled outside [`AsyncComponentRuntime`].
pub(crate) fn schedule_poll_deadline(cx: &Context<'_>, deadline: Instant) {
    if !register_reactor_deadline(deadline) {
        let now = Instant::now();
        if deadline <= now {
            cx.waker().wake_by_ref();
        } else {
            let waker = cx.waker().clone();
            let wait = deadline.saturating_duration_since(now);
            std::thread::spawn(move || {
                std::thread::sleep(wait);
                waker.wake();
            });
        }
    }
}

/// Registers `stream` with the currently active [`AsyncComponentRuntime`]'s [`OsReactor`] for
/// kernel readiness notifications, returning `None` if called outside [`AsyncComponentRuntime`].
pub(crate) fn register_current_tcp_stream(
    stream: &TcpStream,
    interest: ReactorInterest,
) -> Option<io::Result<ReactorIoGuard>> {
    ACTIVE_REACTOR.with(|cell| {
        let borrow = cell.borrow();
        let (hub, task_id, generation) = borrow.as_ref()?;
        let key = IoHandleKey::from_tcp_stream(stream);
        Some(hub.register_io(
            key,
            *task_id,
            *generation,
            interest,
            |r, tok, i| r.register_tcp_stream(stream, tok, i),
            |r, tok, i| r.reregister_tcp_stream(stream, tok, i),
        ))
    })
}

/// Registers `listener` with the currently active [`AsyncComponentRuntime`]'s [`OsReactor`] for
/// incoming connection readiness notifications, returning `None` if called outside
/// [`AsyncComponentRuntime`].
pub(crate) fn register_current_tcp_listener(
    listener: &TcpListener,
    interest: ReactorInterest,
) -> Option<io::Result<ReactorIoGuard>> {
    ACTIVE_REACTOR.with(|cell| {
        let borrow = cell.borrow();
        let (hub, task_id, generation) = borrow.as_ref()?;
        let key = IoHandleKey::from_tcp_listener(listener);
        Some(hub.register_io(
            key,
            *task_id,
            *generation,
            interest,
            |r, tok, i| r.register_tcp_listener(listener, tok, i),
            |r, tok, i| r.reregister_tcp_listener(listener, tok, i),
        ))
    })
}

/// Registers `socket` with the currently active [`AsyncComponentRuntime`]'s [`OsReactor`] for
/// UDP readiness notifications, returning `None` if called outside [`AsyncComponentRuntime`].
pub(crate) fn register_current_udp_socket(
    socket: &UdpSocket,
    interest: ReactorInterest,
) -> Option<io::Result<ReactorIoGuard>> {
    ACTIVE_REACTOR.with(|cell| {
        let borrow = cell.borrow();
        let (hub, task_id, generation) = borrow.as_ref()?;
        let key = IoHandleKey::from_udp_socket(socket);
        Some(hub.register_io(
            key,
            *task_id,
            *generation,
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
        let n = futures.len();
        if n == 0 {
            return Vec::new();
        }
        let hub = ReactorHub::new(n);
        let mut slots: Vec<Option<Pin<Box<dyn Future<Output = R> + 'a>>>> =
            futures.into_iter().map(Some).collect();
        let mut results: Vec<Option<R>> = (0..n).map(|_| None).collect();
        let wakers: Vec<Waker> = (0..n)
            .map(|task_id| {
                Waker::from(Arc::new(TaskWaker {
                    task_id,
                    generation: 0,
                    hub: Arc::clone(&hub),
                }))
            })
            .collect();

        let mut remaining = n;
        let mut batch = Vec::with_capacity(n);
        let mut io_events = Vec::with_capacity(64);

        while remaining > 0 {
            hub.drain_ready_and_expired(&mut batch);

            if batch.is_empty() {
                if let Some(wait) = hub.next_poll_timeout(self.fallback_park_slice) {
                    let _ = hub.reactor.poll(&mut io_events, wait);
                    hub.dispatch_io_events(&io_events);
                }
                continue;
            }

            for (task_id, generation) in batch.iter().copied() {
                let Some(mut fut) = slots[task_id].take() else {
                    continue;
                };
                let mut cx = Context::from_waker(&wakers[task_id]);
                let _guard = ReactorScopeGuard::enter(Arc::clone(&hub), task_id, generation);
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
            hub: Arc::clone(&hub),
        }));

        let mut bg_slots: Vec<LocalTaskSlot<'a>> = vec![None];
        let mut batch = Vec::with_capacity(64);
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
                    hub: Arc::clone(hub),
                }));
                bg_slots[task_id] = Some((generation, fut, waker));
            }
        };

        loop {
            drain_spawns(&pending, &mut bg_slots, &hub);
            hub.drain_ready_and_expired(&mut batch);

            if batch.is_empty() {
                if let Some(wait) = hub.next_poll_timeout(self.fallback_park_slice) {
                    let _ = hub.reactor.poll(&mut io_events, wait);
                    hub.dispatch_io_events(&io_events);
                }
                continue;
            }

            for (task_id, generation) in batch.iter().copied() {
                if task_id == 0 {
                    let Some(mut fut) = root_fut.take() else {
                        continue;
                    };
                    let mut cx = Context::from_waker(&root_waker);
                    let _guard = ReactorScopeGuard::enter(Arc::clone(&hub), 0, 0);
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
                    let _guard = ReactorScopeGuard::enter(Arc::clone(&hub), task_id, generation);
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
    func_ty: ComponentFuncType,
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
