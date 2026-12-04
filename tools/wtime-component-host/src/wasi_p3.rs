//! Native WASI Preview 3 (`0.3.0`) host interface implementations built directly on
//! [`wtime_wasi_host::WasiHostCtx`], [`crate::AsyncComponentRuntime`] / [`OsReactor`], and
//! Component Model Async (`0.3`) native `stream<T>` / `future<T>` handles ([`AsyncStateTable`]).
//!
//! Wires real WASI `0.3.0` host interfaces onto a [`NativeComponentLinker`]:
//! - `wasi:clocks/types@0.3.0`
//! - `wasi:clocks/monotonic-clock@0.3.0` (cooperative `wait-for` / `wait-until` on the
//!   `BinaryHeap` timer wheel with zero spawned threads)
//! - `wasi:clocks/wall-clock@0.3.0`
//! - `wasi:random/random@0.3.0`, `wasi:random/insecure@0.3.0`, `wasi:random/insecure-seed@0.3.0`
//! - `wasi:cli/types@0.3.0`, `wasi:cli/environment@0.3.0`, `wasi:cli/exit@0.3.0`,
//!   `wasi:cli/stdin@0.3.0`, `wasi:cli/stdout@0.3.0`, `wasi:cli/stderr@0.3.0` (native WASI 0.3
//!   `stream<u8>` + `future<result<_, error-code>>` stdio streaming)
//! - `wasi:filesystem/types@0.3.0`, `wasi:filesystem/preopens@0.3.0` (OS handle-relative confined
//!   preopens via [`WasiHostCtx`] with native `stream<u8>` and `stream<directory-entry>`)
//! - `wasi:sockets/types@0.3.0`, `wasi:sockets/ip-name-lookup@0.3.0` (capability-gated via
//!   [`WasiNetPolicy`], cooperative TCP `connect`/`send`/`receive`/`listen` over [`OsReactor`])
//! - `wasi:http/types@0.3.0`, `wasi:http/client@0.3.0` (capability-gated HTTP/1.1 + optional TLS
//!   outbound client delivering response bodies over native WASI 0.3 `stream<u8>`)
//!
//! Security invariants:
//! - 100% `#![forbid(unsafe_code)]` with zero external production dependencies (optional `tls`
//!   feature enables HTTPS via `rustls`).
//! - Default-deny networking ([`WasiNetPolicy::DenyAll`]); explicit loopback/allowlist policies
//!   enforced before dialing and on resolved IP addresses (DNS rebinding protection).
//! - OS handle-relative filesystem confinement inherited directly from [`WasiHostCtx`].
//! - All Component Model Async stream/future handles and host resources are cleaned up with RAII
//!   guards so cancelled or errored calls never leak handles or OS file descriptors.

use std::collections::VecDeque;
use std::future::Future;
use std::io::{self, Cursor, Read, Write};
use std::net::{
    IpAddr, Ipv4Addr, Ipv6Addr, Shutdown, SocketAddr, TcpListener, TcpStream, ToSocketAddrs,
};
use std::pin::Pin;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Condvar, Mutex, Weak};
use std::task::{Context, Poll, Wake, Waker};
use std::thread;
use std::time::{Duration, Instant};

use wtime_aot_host::{
    Extern, Func, Linker as CoreLinker, Memory, MemoryType, Result, Store, StoreContextMut, Val,
};
use wtime_component::{
    AsyncEventCode, AsyncResultCode, AsyncStateTable, ComponentError, ComponentFuncType,
    ComponentType, ComponentVal, HOST_ASYNC_INSTANCE_ID, ResourceHandle, ResourceTable,
    ResourceTypeId, ValType, VariantCase, WaitableEvent, fresh_resource_type_id,
};
use wtime_wasi_host::{
    ClockId, DirReadCursor, Errno, OsReactor, ReactorEvent, ReactorInterest, ReactorToken,
    WASI_SNAPSHOT_PREVIEW1, WasiExit, WasiHostCtx, add_to_linker as add_wasi_p1_to_linker, fdflags,
    lookupflags, rights,
};

use crate::async_rt::{
    ComponentCallAsync, ReactorIoGuard, TimerRegistration, register_current_tcp_stream, sleep_until,
};
use crate::canon::{async_state_for_resources, register_resource_async_state};
use crate::instance::NativeComponentInstance;
use crate::linker::{NativeComponentLinker, NativeHostCallContext};
use crate::resource::{NativeResourceDestructor, component_err};
use crate::wasi_http::{
    HttpErrorCode, HttpResponse, http_error_code_type, is_valid_http_header_name,
    is_valid_http_header_value, parse_http1_response, serialize_http1_request,
};
use crate::wasi_net::{
    NetErrorCode, SocketQuota, SocketSlotGuard, WasiNetPolicy, WasiP2Config, net_error_code_type,
};

// -----------------------------------------------------------------------------
// Canonical WASI Preview 3 (`0.3.0`) Interface Name Constants
// -----------------------------------------------------------------------------

/// Interface name for `wasi:clocks/types@0.3.0`.
pub const WASI_P3_CLOCKS_TYPES: &str = "wasi:clocks/types@0.3.0";
/// Interface name for `wasi:clocks/monotonic-clock@0.3.0`.
pub const WASI_P3_CLOCKS_MONOTONIC: &str = "wasi:clocks/monotonic-clock@0.3.0";
/// Interface name for `wasi:clocks/wall-clock@0.3.0`.
pub const WASI_P3_CLOCKS_WALL: &str = "wasi:clocks/wall-clock@0.3.0";
/// Interface name for `wasi:random/random@0.3.0`.
pub const WASI_P3_RANDOM: &str = "wasi:random/random@0.3.0";
/// Interface name for `wasi:random/insecure@0.3.0`.
pub const WASI_P3_RANDOM_INSECURE: &str = "wasi:random/insecure@0.3.0";
/// Interface name for `wasi:random/insecure-seed@0.3.0`.
pub const WASI_P3_RANDOM_INSECURE_SEED: &str = "wasi:random/insecure-seed@0.3.0";
/// Interface name for `wasi:cli/types@0.3.0`.
pub const WASI_P3_CLI_TYPES: &str = "wasi:cli/types@0.3.0";
/// Interface name for `wasi:cli/environment@0.3.0`.
pub const WASI_P3_CLI_ENVIRONMENT: &str = "wasi:cli/environment@0.3.0";
/// Interface name for `wasi:cli/exit@0.3.0`.
pub const WASI_P3_CLI_EXIT: &str = "wasi:cli/exit@0.3.0";
/// Interface name for `wasi:cli/stdin@0.3.0`.
pub const WASI_P3_CLI_STDIN: &str = "wasi:cli/stdin@0.3.0";
/// Interface name for `wasi:cli/stdout@0.3.0`.
pub const WASI_P3_CLI_STDOUT: &str = "wasi:cli/stdout@0.3.0";
/// Interface name for `wasi:cli/stderr@0.3.0`.
pub const WASI_P3_CLI_STDERR: &str = "wasi:cli/stderr@0.3.0";
/// Interface name for `wasi:cli/run@0.3.0`.
pub const WASI_P3_CLI_RUN: &str = "wasi:cli/run@0.3.0";
/// Interface name for `wasi:filesystem/types@0.3.0`.
pub const WASI_P3_FILESYSTEM_TYPES: &str = "wasi:filesystem/types@0.3.0";
/// Interface name for `wasi:filesystem/preopens@0.3.0`.
pub const WASI_P3_FILESYSTEM_PREOPENS: &str = "wasi:filesystem/preopens@0.3.0";
/// Interface name for `wasi:sockets/types@0.3.0`.
pub const WASI_P3_SOCKETS_TYPES: &str = "wasi:sockets/types@0.3.0";
/// Interface name for `wasi:sockets/ip-name-lookup@0.3.0`.
pub const WASI_P3_SOCKETS_IP_NAME_LOOKUP: &str = "wasi:sockets/ip-name-lookup@0.3.0";
/// Interface name for `wasi:http/types@0.3.0`.
pub const WASI_P3_HTTP_TYPES: &str = "wasi:http/types@0.3.0";
/// Interface name for `wasi:http/client@0.3.0`.
pub const WASI_P3_HTTP_CLIENT: &str = "wasi:http/client@0.3.0";

const IO_CHUNK_BYTES: usize = 64 * 1024;
const STREAM_CHUNK_ITEMS: usize = 16 * 1024;
const MAX_STREAM_DRAIN_BYTES: usize = 16 * 1024 * 1024;
const MAX_RANDOM_BYTES: usize = 16 * 1024 * 1024;
const DIR_READDIR_CHUNK_BYTES: usize = 4 * 1024;
const DIR_READDIR_MAX_ENTRIES: usize = 64;
const INITIAL_SCRATCH_PAGES: u32 = 4;
const MAX_SCRATCH_PAGES: u32 = 16;
const MAX_SCRATCH_BYTES: usize = (MAX_SCRATCH_PAGES as usize) * 65_536;

type GetWasiCtx<T> = Arc<dyn Fn(&mut T) -> &mut WasiHostCtx + Send + Sync>;

/// Nominal resource type IDs allocated and registered for WASI Preview 3 (`0.3.0`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct WasiP3Types {
    /// `wasi:filesystem/types@0.3.0::descriptor`
    pub descriptor: ResourceTypeId,
    /// `wasi:sockets/types@0.3.0::tcp-socket`
    pub tcp_socket: ResourceTypeId,
    /// `wasi:http/types@0.3.0::fields`
    pub http_fields: ResourceTypeId,
    /// `wasi:http/types@0.3.0::request`
    pub http_request: ResourceTypeId,
    /// `wasi:http/types@0.3.0::request-options`
    pub http_request_options: ResourceTypeId,
    /// `wasi:http/types@0.3.0::response`
    pub http_response: ResourceTypeId,
}

impl WasiP3Types {
    fn fresh() -> Self {
        Self {
            descriptor: fresh_resource_type_id(),
            tcp_socket: fresh_resource_type_id(),
            http_fields: fresh_resource_type_id(),
            http_request: fresh_resource_type_id(),
            http_request_options: fresh_resource_type_id(),
            http_response: fresh_resource_type_id(),
        }
    }
}

/// Explicitly binds `instance`'s [`ResourceTable`] to its [`AsyncStateTable`] for WASI 0.3
/// host stream/future callbacks.
///
/// Calls routed through core WebAssembly `canon lower` trampolines register this association
/// automatically; call this helper when invoking a re-exported WASI 0.3 host function directly via
/// [`NativeComponentInstance::call_async`].
pub fn attach_wasi_p3_instance<T>(instance: &NativeComponentInstance<T>) {
    register_resource_async_state(instance.resources(), instance.async_state());
}

trait ResourceTableP3Ext {
    fn get_host_payload<P: std::any::Any + Send + Sync + 'static>(
        &self,
        handle: ResourceHandle,
    ) -> wtime_component::ComponentResult<&P>;
    fn get_host_payload_mut<P: std::any::Any + Send + Sync + 'static>(
        &mut self,
        handle: ResourceHandle,
    ) -> wtime_component::ComponentResult<&mut P>;
}

impl ResourceTableP3Ext for ResourceTable {
    fn get_host_payload<P: std::any::Any + Send + Sync + 'static>(
        &self,
        handle: ResourceHandle,
    ) -> wtime_component::ComponentResult<&P> {
        self.get_payload::<P>(handle.type_id, handle.table_id)
    }

    fn get_host_payload_mut<P: std::any::Any + Send + Sync + 'static>(
        &mut self,
        handle: ResourceHandle,
    ) -> wtime_component::ComponentResult<&mut P> {
        self.get_payload_mut::<P>(handle.type_id, handle.table_id)
    }
}

fn require_async_state(
    resources: &Arc<Mutex<ResourceTable>>,
) -> Result<Arc<Mutex<AsyncStateTable>>> {
    async_state_for_resources(resources).ok_or_else(|| {
        component_err(ComponentError::resource(
            "WASI 0.3 async state table is not bound to this component instance",
        ))
    })
}

// -----------------------------------------------------------------------------
// Native Component Model Async (`0.3`) Stream & Future Helpers
// -----------------------------------------------------------------------------

struct HostWaitableReadyFuture {
    async_state: Arc<Mutex<AsyncStateTable>>,
    set: u32,
    waker_token: Option<u64>,
}

impl HostWaitableReadyFuture {
    fn new(async_state: Arc<Mutex<AsyncStateTable>>, set: u32) -> Self {
        Self {
            async_state,
            set,
            waker_token: None,
        }
    }
}

impl Future for HostWaitableReadyFuture {
    type Output = Result<WaitableEvent>;

    fn poll(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
        let this = self.get_mut();
        let mut guard = match this.async_state.lock() {
            Ok(g) => g,
            Err(_) => {
                return Poll::Ready(Err(component_err(ComponentError::resource(
                    "async state lock poisoned",
                ))));
            }
        };
        if let Some(tok) = this.waker_token.take() {
            guard.unregister_waitable_set_waker_in(HOST_ASYNC_INSTANCE_ID, this.set, tok);
        }
        match guard.waitable_set_poll(this.set) {
            Ok(Some(ev)) => Poll::Ready(Ok(ev)),
            Ok(None) => {
                match guard.waitable_set_can_make_progress_in(HOST_ASYNC_INSTANCE_ID, this.set) {
                    Ok(true) => match guard.register_waitable_set_waker_in(
                        HOST_ASYNC_INSTANCE_ID,
                        this.set,
                        cx.waker().clone(),
                    ) {
                        Ok(tok) => {
                            this.waker_token = Some(tok);
                            Poll::Pending
                        }
                        Err(e) => Poll::Ready(Err(component_err(e))),
                    },
                    Ok(false) => Poll::Ready(Err(component_err(ComponentError::canon(
                        "WASI 0.3 stream/future wait deadlocked with no pending progress",
                    )))),
                    Err(e) => Poll::Ready(Err(component_err(e))),
                }
            }
            Err(e) => Poll::Ready(Err(component_err(e))),
        }
    }
}

impl Drop for HostWaitableReadyFuture {
    fn drop(&mut self) {
        if let Some(tok) = self.waker_token.take()
            && let Ok(mut guard) = self.async_state.lock()
        {
            guard.unregister_waitable_set_waker_in(HOST_ASYNC_INSTANCE_ID, self.set, tok);
        }
    }
}

/// RAII cleanup guard for a host-owned readable stream handle and optional temporary waitable set.
struct HostStreamReaderGuard {
    async_state: Arc<Mutex<AsyncStateTable>>,
    readable: Option<u32>,
    waitable_set: Option<u32>,
    joined: bool,
    pending_read: bool,
}

impl HostStreamReaderGuard {
    fn new(async_state: Arc<Mutex<AsyncStateTable>>, readable: u32) -> Self {
        Self {
            async_state,
            readable: Some(readable),
            waitable_set: None,
            joined: false,
            pending_read: false,
        }
    }

    fn ensure_waitable_set(&mut self) -> Result<u32> {
        if let Some(set) = self.waitable_set {
            return Ok(set);
        }
        let mut guard = self
            .async_state
            .lock()
            .map_err(|_| component_err(ComponentError::resource("async state lock poisoned")))?;
        let set = guard.waitable_set_new().map_err(component_err)?;
        if let Some(r) = self.readable {
            guard.waitable_join(r, set).map_err(component_err)?;
            self.joined = true;
        }
        self.waitable_set = Some(set);
        Ok(set)
    }

    fn finish(mut self) {
        self.cleanup();
    }

    fn cleanup(&mut self) {
        let Ok(mut guard) = self.async_state.lock() else {
            self.readable = None;
            self.waitable_set = None;
            return;
        };
        if let Some(r) = self.readable.take() {
            if self.pending_read {
                let _ = guard.stream_cancel_read(r);
                self.pending_read = false;
            }
            if self.joined {
                let _ = guard.waitable_join(r, 0);
                self.joined = false;
            }
            let _ = guard.stream_drop_readable(r);
        }
        if let Some(set) = self.waitable_set.take() {
            let _ = guard.waitable_set_drop(set);
        }
    }
}

impl Drop for HostStreamReaderGuard {
    fn drop(&mut self) {
        self.cleanup();
    }
}

fn decode_u8_items(items: Vec<ComponentVal>, out: &mut Vec<u8>) -> Result<()> {
    out.reserve(items.len());
    for item in items {
        match item {
            ComponentVal::U8(b) => out.push(b),
            _ => {
                return Err(component_err(ComponentError::canon(
                    "WASI 0.3 stream<u8> yielded non-u8 element",
                )));
            }
        }
    }
    Ok(())
}

/// Cooperatively reads the next non-empty chunk of bytes from a host `stream<u8>` handle,
/// returning `Ok(None)` on EOF (`DROPPED`).
async fn read_next_byte_chunk_async(
    reader: &mut HostStreamReaderGuard,
    chunk_cap: usize,
) -> Result<Option<Vec<u8>>> {
    let Some(readable) = reader.readable else {
        return Ok(None);
    };
    let cap = chunk_cap.max(1);
    loop {
        let step = {
            let mut guard = reader.async_state.lock().map_err(|_| {
                component_err(ComponentError::resource("async state lock poisoned"))
            })?;
            guard.stream_read(readable, cap).map_err(component_err)?
        };
        let (code, items) = step;
        if AsyncResultCode::is_blocked(code) {
            reader.pending_read = true;
            let set = reader.ensure_waitable_set()?;
            let ev = HostWaitableReadyFuture::new(Arc::clone(&reader.async_state), set).await?;
            reader.pending_read = false;
            if ev.code == AsyncEventCode::StreamRead {
                let count = AsyncResultCode::count(ev.payload);
                if count > 0 {
                    let delivered = {
                        let mut guard = reader.async_state.lock().map_err(|_| {
                            component_err(ComponentError::resource("async state lock poisoned"))
                        })?;
                        guard
                            .stream_take_delivered(readable)
                            .map_err(component_err)?
                    };
                    let mut chunk = Vec::with_capacity(delivered.len());
                    decode_u8_items(delivered, &mut chunk)?;
                    return Ok(Some(chunk));
                }
                let status = AsyncResultCode::status(ev.payload);
                if status == AsyncResultCode::DROPPED || status == AsyncResultCode::CANCELLED {
                    return Ok(None);
                }
            }
            continue;
        }
        if !items.is_empty() {
            let mut chunk = Vec::with_capacity(items.len());
            decode_u8_items(items, &mut chunk)?;
            return Ok(Some(chunk));
        }
        let status = AsyncResultCode::status(code);
        if status == AsyncResultCode::DROPPED || status == AsyncResultCode::CANCELLED {
            return Ok(None);
        }
    }
}

/// Cooperatively drains a host `stream<u8>` handle into a bounded `Vec<u8>`, returning
/// `Ok(Err(max_bytes))` if the stream exceeds `max_bytes`.
async fn read_all_bytes_from_stream_async(
    async_state: Arc<Mutex<AsyncStateTable>>,
    readable: u32,
    max_bytes: usize,
) -> Result<std::result::Result<Vec<u8>, usize>> {
    let mut reader = HostStreamReaderGuard::new(async_state, readable);
    let mut out = Vec::new();
    while let Some(chunk) = read_next_byte_chunk_async(&mut reader, STREAM_CHUNK_ITEMS).await? {
        if out.len().saturating_add(chunk.len()) > max_bytes {
            reader.finish();
            return Ok(Err(max_bytes));
        }
        out.extend_from_slice(&chunk);
    }
    reader.finish();
    Ok(Ok(out))
}

struct CondvarWaker {
    notified: Mutex<bool>,
    cvar: Condvar,
}

impl CondvarWaker {
    fn new() -> Arc<Self> {
        Arc::new(Self {
            notified: Mutex::new(false),
            cvar: Condvar::new(),
        })
    }

    fn wait_timeout(&self, timeout: Duration) {
        let mut guard = self.notified.lock().unwrap_or_else(|e| e.into_inner());
        if !*guard {
            let (mut g, _) = self
                .cvar
                .wait_timeout(guard, timeout)
                .unwrap_or_else(|e| e.into_inner());
            *g = false;
        } else {
            *guard = false;
        }
    }
}

impl Wake for CondvarWaker {
    fn wake(self: Arc<Self>) {
        self.wake_by_ref();
    }

    fn wake_by_ref(self: &Arc<Self>) {
        let mut guard = self.notified.lock().unwrap_or_else(|e| e.into_inner());
        *guard = true;
        self.cvar.notify_all();
    }
}

/// Feeds a sequence of [`ComponentVal`] items into a newly allocated `(stream<T>, future<R>)` pair
/// in `async_state`. Small streams fit inline with zero threads; streams exceeding the table's
/// immediate buffer space continue streaming via a wake-driven feeder without busy-polling.
fn create_populated_stream_and_future(
    async_state: &Arc<Mutex<AsyncStateTable>>,
    elem_ty: ValType,
    future_ty: ValType,
    items: Vec<ComponentVal>,
    completion_val: ComponentVal,
) -> Result<(u32, u32)> {
    let (stream_r, stream_w, fut_r, fut_w) = {
        let mut guard = async_state
            .lock()
            .map_err(|_| component_err(ComponentError::resource("async state lock poisoned")))?;
        let (sr, sw) = guard.stream_new(Some(elem_ty)).map_err(component_err)?;
        let (fr, fw) = match guard.future_new(Some(future_ty)) {
            Ok(pair) => pair,
            Err(e) => {
                let _ = guard.stream_drop_writable(sw);
                let _ = guard.stream_drop_readable(sr);
                return Err(component_err(e));
            }
        };
        (sr, sw, fr, fw)
    };

    if items.is_empty() {
        let mut guard = async_state
            .lock()
            .map_err(|_| component_err(ComponentError::resource("async state lock poisoned")))?;
        let _ = guard.stream_drop_writable(stream_w);
        let _ = guard.future_write(fut_w, Some(completion_val));
        let _ = guard.future_drop_writable(fut_w);
        return Ok((stream_r, fut_r));
    }

    let total_len = items.len();
    let inline_fit = {
        let guard = async_state
            .lock()
            .map_err(|_| component_err(ComponentError::resource("async state lock poisoned")))?;
        let free = guard
            .max_buffered_items()
            .saturating_sub(guard.buffered_items());
        total_len <= STREAM_CHUNK_ITEMS && total_len <= free
    };

    if inline_fit {
        let mut guard = async_state
            .lock()
            .map_err(|_| component_err(ComponentError::resource("async state lock poisoned")))?;
        match guard.stream_write(stream_w, items) {
            Ok(code) if !AsyncResultCode::is_blocked(code) => {
                let _ = guard.stream_drop_writable(stream_w);
                let _ = guard.future_write(fut_w, Some(completion_val));
                let _ = guard.future_drop_writable(fut_w);
                return Ok((stream_r, fut_r));
            }
            Ok(_) => {
                let _ = guard.stream_cancel_write(stream_w);
                let _ = guard.stream_drop_writable(stream_w);
                let _ = guard.future_write(fut_w, Some(completion_val));
                let _ = guard.future_drop_writable(fut_w);
                return Ok((stream_r, fut_r));
            }
            Err(e) => {
                let _ = guard.stream_drop_writable(stream_w);
                let _ = guard.stream_drop_readable(stream_r);
                let _ = guard.future_drop_writable(fut_w);
                let _ = guard.future_drop_readable(fut_r);
                return Err(component_err(e));
            }
        }
    }

    // Large payload (> STREAM_CHUNK_ITEMS or currently constrained table budget): stream chunks
    // incrementally using a wake-driven feeder joined to `stream_w`'s waitable set.
    let weak_table = Arc::downgrade(async_state);
    thread::spawn(move || {
        let mut queue: VecDeque<ComponentVal> = items.into();
        let notify = CondvarWaker::new();
        let waker = Waker::from(Arc::clone(&notify));
        let mut set_opt: Option<u32> = None;

        'outer: while !queue.is_empty() {
            let Some(table) = weak_table.upgrade() else {
                return;
            };
            let wait_needed = {
                let Ok(mut guard) = table.lock() else {
                    return;
                };
                let free = guard
                    .max_buffered_items()
                    .saturating_sub(guard.buffered_items());
                let take_n = queue.len().min(STREAM_CHUNK_ITEMS).min(free);
                if take_n == 0 {
                    true
                } else {
                    let chunk: Vec<ComponentVal> = queue.drain(..take_n).collect();
                    match guard.stream_write(stream_w, chunk) {
                        Ok(code) if AsyncResultCode::is_blocked(code) => {
                            let set = match set_opt {
                                Some(s) => s,
                                None => match guard.waitable_set_new() {
                                    Ok(s) => {
                                        if guard.waitable_join(stream_w, s).is_ok() {
                                            set_opt = Some(s);
                                            s
                                        } else {
                                            let _ = guard.waitable_set_drop(s);
                                            let _ = guard.stream_cancel_write(stream_w);
                                            break 'outer;
                                        }
                                    }
                                    Err(_) => {
                                        let _ = guard.stream_cancel_write(stream_w);
                                        break 'outer;
                                    }
                                },
                            };
                            let _ = guard.register_waitable_set_waker_in(
                                HOST_ASYNC_INSTANCE_ID,
                                set,
                                waker.clone(),
                            );
                            true
                        }
                        Ok(code) => {
                            let status = AsyncResultCode::status(code);
                            if status == AsyncResultCode::DROPPED
                                || status == AsyncResultCode::CANCELLED
                            {
                                break 'outer;
                            }
                            false
                        }
                        Err(_) => break 'outer,
                    }
                }
            };
            if wait_needed {
                notify.wait_timeout(Duration::from_millis(20));
                if let Some(table) = weak_table.upgrade()
                    && let Ok(mut guard) = table.lock()
                    && let Some(set) = set_opt
                    && let Ok(Some(ev)) = guard.waitable_set_poll(set)
                    && ev.code == AsyncEventCode::StreamWrite
                {
                    let status = AsyncResultCode::status(ev.payload);
                    if status == AsyncResultCode::DROPPED || status == AsyncResultCode::CANCELLED {
                        break 'outer;
                    }
                }
            }
        }

        if let Some(table) = weak_table.upgrade()
            && let Ok(mut guard) = table.lock()
        {
            let _ = guard.stream_cancel_write(stream_w);
            if let Some(set) = set_opt {
                let _ = guard.waitable_join(stream_w, 0);
                let _ = guard.waitable_set_drop(set);
            }
            let _ = guard.stream_drop_writable(stream_w);
            let _ = guard.future_write(fut_w, Some(completion_val));
            let _ = guard.future_drop_writable(fut_w);
        }
    });

    Ok((stream_r, fut_r))
}

fn create_populated_byte_stream_and_future(
    async_state: &Arc<Mutex<AsyncStateTable>>,
    future_ty: ValType,
    bytes: Vec<u8>,
    completion_val: ComponentVal,
) -> Result<(u32, u32)> {
    let items: Vec<ComponentVal> = bytes.into_iter().map(ComponentVal::U8).collect();
    create_populated_stream_and_future(async_state, ValType::U8, future_ty, items, completion_val)
}

// -----------------------------------------------------------------------------
// Direct Native WASI Preview 1 Bridge on `wtime-wasi-host`
// -----------------------------------------------------------------------------

#[derive(Clone, Copy)]
struct P3BridgeHandles {
    mem: Memory,
    args_sizes_get: Func,
    args_get: Func,
    environ_sizes_get: Func,
    environ_get: Func,
    clock_res_get: Func,
    clock_time_get: Func,
    random_get: Func,
    proc_exit: Func,
    fd_close: Func,
    fd_datasync: Func,
    fd_fdstat_get: Func,
    fd_fdstat_set_flags: Func,
    fd_filestat_get: Func,
    fd_filestat_set_size: Func,
    fd_pread: Func,
    fd_prestat_get: Func,
    fd_prestat_dir_name: Func,
    fd_pwrite: Func,
    fd_read: Func,
    fd_sync: Func,
    fd_write: Func,
    path_create_directory: Func,
    path_filestat_get: Func,
    path_open: Func,
    path_remove_directory: Func,
    path_rename: Func,
    path_unlink_file: Func,
}

struct P3InsecureRandomState {
    prng_state: AtomicU64,
    seeded: Mutex<Option<(u64, u64)>>,
}

impl P3InsecureRandomState {
    fn new() -> Self {
        Self {
            prng_state: AtomicU64::new(0),
            seeded: Mutex::new(None),
        }
    }
}

struct P3BridgeCacheEntry {
    resources: Weak<Mutex<ResourceTable>>,
    handles: P3BridgeHandles,
    insecure_random: Arc<P3InsecureRandomState>,
}

struct P3BridgeFactory<T> {
    p1_linker: CoreLinker<T>,
    get_ctx: GetWasiCtx<T>,
    cache: Mutex<Vec<P3BridgeCacheEntry>>,
}

impl<T: 'static> P3BridgeFactory<T> {
    fn new(p1_linker: CoreLinker<T>, get_ctx: GetWasiCtx<T>) -> Self {
        Self {
            p1_linker,
            get_ctx,
            cache: Mutex::new(Vec::new()),
        }
    }

    fn entry_for(
        &self,
        store: &mut StoreContextMut<'_, T>,
        resources: &Arc<Mutex<ResourceTable>>,
    ) -> Result<(P3BridgeHandles, Arc<P3InsecureRandomState>)> {
        let target_ptr = Arc::as_ptr(resources);
        if let Ok(mut guard) = self.cache.lock() {
            guard.retain(|e| e.resources.strong_count() > 0);
            if let Some(e) = guard.iter().find(|e| e.resources.as_ptr() == target_ptr) {
                return Ok((e.handles, Arc::clone(&e.insecure_random)));
            }
        }
        let handles = P3BridgeHandles::create(&self.p1_linker, store)?;
        let insecure_random = Arc::new(P3InsecureRandomState::new());
        if let Ok(mut guard) = self.cache.lock() {
            guard.retain(|e| e.resources.strong_count() > 0);
            if let Some(e) = guard.iter().find(|e| e.resources.as_ptr() == target_ptr) {
                return Ok((e.handles, Arc::clone(&e.insecure_random)));
            }
            guard.push(P3BridgeCacheEntry {
                resources: Arc::downgrade(resources),
                handles,
                insecure_random: Arc::clone(&insecure_random),
            });
        }
        Ok((handles, insecure_random))
    }

    fn handles_for(
        &self,
        store: &mut StoreContextMut<'_, T>,
        resources: &Arc<Mutex<ResourceTable>>,
    ) -> Result<P3BridgeHandles> {
        self.entry_for(store, resources).map(|(h, _)| h)
    }
}

struct P3SharedFd {
    fd: u32,
    is_preopen: bool,
    fd_close_fn: Func,
    scratch_mem: Memory,
    refs: AtomicUsize,
}

impl P3SharedFd {
    fn new(fd: u32, is_preopen: bool, fd_close_fn: Func, scratch_mem: Memory) -> Arc<Self> {
        Arc::new(Self {
            fd,
            is_preopen,
            fd_close_fn,
            scratch_mem,
            refs: AtomicUsize::new(1),
        })
    }

    fn release<T>(&self, store: &mut StoreContextMut<'_, T>, get_ctx: &GetWasiCtx<T>) {
        let prev = self.refs.fetch_sub(1, Ordering::AcqRel);
        if prev == 1 && !self.is_preopen {
            (get_ctx)(store.data_mut()).set_memory(self.scratch_mem);
            let mut res = [Val::I32(0)];
            let _ = self
                .fd_close_fn
                .call(&mut *store, &[Val::I32(self.fd as i32)], &mut res);
        }
    }
}

struct P3Descriptor {
    shared: Arc<P3SharedFd>,
}

struct P3OwnedFdGuard<'a, T> {
    handles: P3BridgeHandles,
    get_ctx: &'a GetWasiCtx<T>,
    store: StoreContextMut<'a, T>,
    fd: Option<u32>,
}

impl<'a, T> P3OwnedFdGuard<'a, T> {
    fn new(
        handles: P3BridgeHandles,
        get_ctx: &'a GetWasiCtx<T>,
        store: StoreContextMut<'a, T>,
        fd: u32,
    ) -> Self {
        Self {
            handles,
            get_ctx,
            store,
            fd: Some(fd),
        }
    }

    fn disarm(&mut self) {
        self.fd = None;
    }
}

impl<T> Drop for P3OwnedFdGuard<'_, T> {
    fn drop(&mut self) {
        if let Some(fd) = self.fd.take() {
            let _ = self.handles.fd_close(&mut self.store, self.get_ctx, fd);
        }
    }
}

#[derive(Clone, Copy, Debug)]
struct P3FdStatInfo {
    filetype: u8,
    flags: u16,
    rights_base: u64,
}

#[derive(Clone, Copy, Debug)]
struct P3FileStatInfo {
    filetype: u8,
    nlink: u64,
    size: u64,
    atim: u64,
    mtim: u64,
    ctim: u64,
}

impl P3BridgeHandles {
    fn create<T: 'static>(
        p1_linker: &CoreLinker<T>,
        store: &mut StoreContextMut<'_, T>,
    ) -> Result<Self> {
        let mem = Memory::new(
            &mut *store,
            MemoryType::new(INITIAL_SCRATCH_PAGES, Some(MAX_SCRATCH_PAGES)),
        )?;
        let get_fn = |store: &mut StoreContextMut<'_, T>, name: &str| -> Result<Func> {
            match p1_linker.get(&mut *store, WASI_SNAPSHOT_PREVIEW1, name)? {
                Extern::Func(f) => Ok(f),
                _ => Err(component_err(ComponentError::link(format!(
                    "WASI P1 export '{name}' is not a function"
                )))),
            }
        };

        Ok(Self {
            args_sizes_get: get_fn(store, "args_sizes_get")?,
            args_get: get_fn(store, "args_get")?,
            environ_sizes_get: get_fn(store, "environ_sizes_get")?,
            environ_get: get_fn(store, "environ_get")?,
            clock_res_get: get_fn(store, "clock_res_get")?,
            clock_time_get: get_fn(store, "clock_time_get")?,
            random_get: get_fn(store, "random_get")?,
            proc_exit: get_fn(store, "proc_exit")?,
            fd_close: get_fn(store, "fd_close")?,
            fd_datasync: get_fn(store, "fd_datasync")?,
            fd_fdstat_get: get_fn(store, "fd_fdstat_get")?,
            fd_fdstat_set_flags: get_fn(store, "fd_fdstat_set_flags")?,
            fd_filestat_get: get_fn(store, "fd_filestat_get")?,
            fd_filestat_set_size: get_fn(store, "fd_filestat_set_size")?,
            fd_pread: get_fn(store, "fd_pread")?,
            fd_prestat_get: get_fn(store, "fd_prestat_get")?,
            fd_prestat_dir_name: get_fn(store, "fd_prestat_dir_name")?,
            fd_pwrite: get_fn(store, "fd_pwrite")?,
            fd_read: get_fn(store, "fd_read")?,
            fd_sync: get_fn(store, "fd_sync")?,
            fd_write: get_fn(store, "fd_write")?,
            path_create_directory: get_fn(store, "path_create_directory")?,
            path_filestat_get: get_fn(store, "path_filestat_get")?,
            path_open: get_fn(store, "path_open")?,
            path_remove_directory: get_fn(store, "path_remove_directory")?,
            path_rename: get_fn(store, "path_rename")?,
            path_unlink_file: get_fn(store, "path_unlink_file")?,
            mem,
        })
    }

    fn bind_scratch<T>(&self, store: &mut StoreContextMut<'_, T>, get_ctx: &GetWasiCtx<T>) {
        (get_ctx)(store.data_mut()).set_memory(self.mem);
    }

    fn ensure_scratch<T>(
        &self,
        store: &mut StoreContextMut<'_, T>,
        needed: usize,
    ) -> std::result::Result<(), Errno> {
        if needed > MAX_SCRATCH_BYTES {
            return Err(Errno::Overflow);
        }
        let cur = self.mem.data_size(&*store);
        if needed > cur {
            let cur_pages = (cur / 65_536) as u64;
            let want_pages = needed.div_ceil(65_536) as u64;
            if want_pages > cur_pages {
                self.mem
                    .grow(&mut *store, want_pages - cur_pages)
                    .map_err(|_| Errno::NoMem)?;
            }
        }
        Ok(())
    }

    fn call_errno<T>(
        &self,
        store: &mut StoreContextMut<'_, T>,
        get_ctx: &GetWasiCtx<T>,
        func: Func,
        args: &[Val],
    ) -> std::result::Result<(), Errno> {
        self.bind_scratch(store, get_ctx);
        let mut results = [Val::I32(0)];
        func.call(&mut *store, args, &mut results)
            .map_err(|_| Errno::Io)?;
        match results[0] {
            Val::I32(0) => Ok(()),
            Val::I32(code) => Err(errno_from_raw(code as u16)),
            _ => Err(Errno::Io),
        }
    }

    fn read_bytes<T>(
        &self,
        store: &StoreContextMut<'_, T>,
        off: u32,
        len: usize,
    ) -> std::result::Result<Vec<u8>, Errno> {
        let mut buf = vec![0u8; len];
        self.mem
            .read(store, off as usize, &mut buf)
            .map_err(|_| Errno::Io)?;
        Ok(buf)
    }

    fn write_bytes<T>(
        &self,
        store: &mut StoreContextMut<'_, T>,
        off: u32,
        data: &[u8],
    ) -> std::result::Result<(), Errno> {
        let end = (off as usize)
            .checked_add(data.len())
            .ok_or(Errno::Overflow)?;
        self.ensure_scratch(store, end)?;
        self.mem
            .write(&mut *store, off as usize, data)
            .map_err(|_| Errno::Io)
    }

    fn read_u16<T>(&self, store: &StoreContextMut<'_, T>, off: u32) -> u16 {
        let mut b = [0u8; 2];
        let _ = self.mem.read(store, off as usize, &mut b);
        u16::from_le_bytes(b)
    }

    fn read_u32<T>(&self, store: &StoreContextMut<'_, T>, off: u32) -> u32 {
        let mut b = [0u8; 4];
        let _ = self.mem.read(store, off as usize, &mut b);
        u32::from_le_bytes(b)
    }

    fn read_u64<T>(&self, store: &StoreContextMut<'_, T>, off: u32) -> u64 {
        let mut b = [0u8; 8];
        let _ = self.mem.read(store, off as usize, &mut b);
        u64::from_le_bytes(b)
    }

    fn get_string_table<T>(
        &self,
        store: &mut StoreContextMut<'_, T>,
        get_ctx: &GetWasiCtx<T>,
        sizes_fn: Func,
        get_fn: Func,
    ) -> Result<Vec<String>> {
        self.call_errno(store, get_ctx, sizes_fn, &[Val::I32(0), Val::I32(4)])
            .map_err(|e| {
                component_err(ComponentError::canon(format!(
                    "WASI string table sizes failed: {e}"
                )))
            })?;
        let count = self.read_u32(store, 0) as usize;
        let buf_size = self.read_u32(store, 4) as usize;
        if count == 0 {
            return Ok(Vec::new());
        }
        let ptrs_off = 16usize;
        let ptrs_bytes = count.checked_mul(4).ok_or_else(|| {
            component_err(ComponentError::limit("WASI string table pointer overflow"))
        })?;
        let buf_off = ptrs_off.checked_add(ptrs_bytes).ok_or_else(|| {
            component_err(ComponentError::limit("WASI string table offset overflow"))
        })?;
        let end = buf_off.checked_add(buf_size).ok_or_else(|| {
            component_err(ComponentError::limit("WASI string table size overflow"))
        })?;
        self.ensure_scratch(store, end).map_err(|_| {
            component_err(ComponentError::limit(
                "WASI args/env payload exceeds bridge scratch buffer",
            ))
        })?;
        self.call_errno(
            store,
            get_ctx,
            get_fn,
            &[Val::I32(ptrs_off as i32), Val::I32(buf_off as i32)],
        )
        .map_err(|e| {
            component_err(ComponentError::canon(format!(
                "WASI string table get failed: {e}"
            )))
        })?;
        let raw_buf = self
            .read_bytes(store, buf_off as u32, buf_size)
            .map_err(|e| {
                component_err(ComponentError::canon(format!("scratch read failed: {e}")))
            })?;
        let mut out = Vec::with_capacity(count);
        for slice in raw_buf.split(|&b| b == 0).take(count) {
            out.push(String::from_utf8_lossy(slice).into_owned());
        }
        Ok(out)
    }

    fn get_args<T>(
        &self,
        store: &mut StoreContextMut<'_, T>,
        get_ctx: &GetWasiCtx<T>,
    ) -> Result<Vec<String>> {
        self.get_string_table(store, get_ctx, self.args_sizes_get, self.args_get)
    }

    fn get_env<T>(
        &self,
        store: &mut StoreContextMut<'_, T>,
        get_ctx: &GetWasiCtx<T>,
    ) -> Result<Vec<(String, String)>> {
        let raw =
            self.get_string_table(store, get_ctx, self.environ_sizes_get, self.environ_get)?;
        Ok(raw
            .into_iter()
            .map(|entry| match entry.split_once('=') {
                Some((k, v)) => (k.to_owned(), v.to_owned()),
                None => (entry, String::new()),
            })
            .collect())
    }

    fn clock_time<T>(
        &self,
        store: &mut StoreContextMut<'_, T>,
        get_ctx: &GetWasiCtx<T>,
        id: ClockId,
    ) -> Result<u64> {
        self.call_errno(
            store,
            get_ctx,
            self.clock_time_get,
            &[Val::I32(id as i32), Val::I64(0), Val::I32(0)],
        )
        .map_err(|e| {
            component_err(ComponentError::canon(format!(
                "WASI clock_time_get failed: {e}"
            )))
        })?;
        Ok(self.read_u64(store, 0))
    }

    fn clock_res<T>(
        &self,
        store: &mut StoreContextMut<'_, T>,
        get_ctx: &GetWasiCtx<T>,
        id: ClockId,
    ) -> Result<u64> {
        self.call_errno(
            store,
            get_ctx,
            self.clock_res_get,
            &[Val::I32(id as i32), Val::I32(0)],
        )
        .map_err(|e| {
            component_err(ComponentError::canon(format!(
                "WASI clock_res_get failed: {e}"
            )))
        })?;
        Ok(self.read_u64(store, 0))
    }

    fn random_bytes<T>(
        &self,
        store: &mut StoreContextMut<'_, T>,
        get_ctx: &GetWasiCtx<T>,
        len: usize,
    ) -> Result<Vec<u8>> {
        if len > MAX_RANDOM_BYTES {
            return Err(component_err(ComponentError::limit(format!(
                "random byte request {len} exceeds maximum {MAX_RANDOM_BYTES}"
            ))));
        }
        let mut out = Vec::with_capacity(len);
        let mut remaining = len;
        while remaining > 0 {
            let chunk = remaining.min(IO_CHUNK_BYTES);
            self.ensure_scratch(store, chunk)
                .map_err(|e| component_err(ComponentError::limit(format!("scratch: {e}"))))?;
            self.call_errno(
                store,
                get_ctx,
                self.random_get,
                &[Val::I32(0), Val::I32(chunk as i32)],
            )
            .map_err(|e| {
                component_err(ComponentError::canon(format!(
                    "WASI random_get failed: {e}"
                )))
            })?;
            let bytes = self
                .read_bytes(store, 0, chunk)
                .map_err(|e| component_err(ComponentError::canon(format!("scratch: {e}"))))?;
            out.extend_from_slice(&bytes);
            remaining -= chunk;
        }
        Ok(out)
    }

    fn proc_exit<T>(
        &self,
        store: &mut StoreContextMut<'_, T>,
        get_ctx: &GetWasiCtx<T>,
        code: i32,
    ) -> Result<()> {
        self.bind_scratch(store, get_ctx);
        self.proc_exit
            .call(&mut *store, &[Val::I32(code)], &mut [])?;
        Err(wtime_aot_host::Error::new(WasiExit { code }))
    }

    fn fd_read<T>(
        &self,
        store: &mut StoreContextMut<'_, T>,
        get_ctx: &GetWasiCtx<T>,
        fd: u32,
        len: usize,
    ) -> std::result::Result<Vec<u8>, Errno> {
        let cap = len.min(IO_CHUNK_BYTES);
        let buf_off = 32u32;
        self.ensure_scratch(store, (buf_off as usize) + cap)?;
        let mut iov = [0u8; 8];
        iov[0..4].copy_from_slice(&buf_off.to_le_bytes());
        iov[4..8].copy_from_slice(&(cap as u32).to_le_bytes());
        self.write_bytes(store, 0, &iov)?;
        self.call_errno(
            store,
            get_ctx,
            self.fd_read,
            &[Val::I32(fd as i32), Val::I32(0), Val::I32(1), Val::I32(16)],
        )?;
        let nread = self.read_u32(store, 16) as usize;
        self.read_bytes(store, buf_off, nread.min(cap))
    }

    fn fd_pread<T>(
        &self,
        store: &mut StoreContextMut<'_, T>,
        get_ctx: &GetWasiCtx<T>,
        fd: u32,
        offset: u64,
        len: usize,
    ) -> std::result::Result<Vec<u8>, Errno> {
        let cap = len.min(IO_CHUNK_BYTES);
        let buf_off = 32u32;
        self.ensure_scratch(store, (buf_off as usize) + cap)?;
        let mut iov = [0u8; 8];
        iov[0..4].copy_from_slice(&buf_off.to_le_bytes());
        iov[4..8].copy_from_slice(&(cap as u32).to_le_bytes());
        self.write_bytes(store, 0, &iov)?;
        self.call_errno(
            store,
            get_ctx,
            self.fd_pread,
            &[
                Val::I32(fd as i32),
                Val::I32(0),
                Val::I32(1),
                Val::I64(offset as i64),
                Val::I32(16),
            ],
        )?;
        let nread = self.read_u32(store, 16) as usize;
        self.read_bytes(store, buf_off, nread.min(cap))
    }

    fn fd_write<T>(
        &self,
        store: &mut StoreContextMut<'_, T>,
        get_ctx: &GetWasiCtx<T>,
        fd: u32,
        data: &[u8],
    ) -> std::result::Result<usize, Errno> {
        let mut written = 0usize;
        while written < data.len() {
            let chunk = &data[written..(written + IO_CHUNK_BYTES).min(data.len())];
            let buf_off = 32u32;
            self.write_bytes(store, buf_off, chunk)?;
            let mut iov = [0u8; 8];
            iov[0..4].copy_from_slice(&buf_off.to_le_bytes());
            iov[4..8].copy_from_slice(&(chunk.len() as u32).to_le_bytes());
            self.write_bytes(store, 0, &iov)?;
            self.call_errno(
                store,
                get_ctx,
                self.fd_write,
                &[Val::I32(fd as i32), Val::I32(0), Val::I32(1), Val::I32(16)],
            )?;
            let n = self.read_u32(store, 16) as usize;
            if n == 0 {
                return Err(Errno::Pipe);
            }
            written += n;
        }
        Ok(written)
    }

    fn fd_pwrite<T>(
        &self,
        store: &mut StoreContextMut<'_, T>,
        get_ctx: &GetWasiCtx<T>,
        fd: u32,
        offset: u64,
        data: &[u8],
    ) -> std::result::Result<usize, Errno> {
        let mut written = 0usize;
        while written < data.len() {
            let chunk = &data[written..(written + IO_CHUNK_BYTES).min(data.len())];
            let buf_off = 32u32;
            self.write_bytes(store, buf_off, chunk)?;
            let mut iov = [0u8; 8];
            iov[0..4].copy_from_slice(&buf_off.to_le_bytes());
            iov[4..8].copy_from_slice(&(chunk.len() as u32).to_le_bytes());
            self.write_bytes(store, 0, &iov)?;
            let cur_off = offset.checked_add(written as u64).ok_or(Errno::Overflow)?;
            self.call_errno(
                store,
                get_ctx,
                self.fd_pwrite,
                &[
                    Val::I32(fd as i32),
                    Val::I32(0),
                    Val::I32(1),
                    Val::I64(cur_off as i64),
                    Val::I32(16),
                ],
            )?;
            let n = self.read_u32(store, 16) as usize;
            if n == 0 {
                return Err(Errno::Io);
            }
            written += n;
        }
        Ok(written)
    }

    fn fd_close<T>(
        &self,
        store: &mut StoreContextMut<'_, T>,
        get_ctx: &GetWasiCtx<T>,
        fd: u32,
    ) -> std::result::Result<(), Errno> {
        self.call_errno(store, get_ctx, self.fd_close, &[Val::I32(fd as i32)])
    }

    fn fd_fdstat_get<T>(
        &self,
        store: &mut StoreContextMut<'_, T>,
        get_ctx: &GetWasiCtx<T>,
        fd: u32,
    ) -> std::result::Result<P3FdStatInfo, Errno> {
        self.call_errno(
            store,
            get_ctx,
            self.fd_fdstat_get,
            &[Val::I32(fd as i32), Val::I32(0)],
        )?;
        let raw = self.read_bytes(store, 0, 24)?;
        Ok(P3FdStatInfo {
            filetype: raw[0],
            flags: u16::from_le_bytes([raw[2], raw[3]]),
            rights_base: u64::from_le_bytes(raw[8..16].try_into().unwrap_or([0; 8])),
        })
    }

    fn fd_fdstat_set_flags<T>(
        &self,
        store: &mut StoreContextMut<'_, T>,
        get_ctx: &GetWasiCtx<T>,
        fd: u32,
        flags: u16,
    ) -> std::result::Result<(), Errno> {
        self.call_errno(
            store,
            get_ctx,
            self.fd_fdstat_set_flags,
            &[Val::I32(fd as i32), Val::I32(flags as i32)],
        )
    }

    fn fd_filestat_get<T>(
        &self,
        store: &mut StoreContextMut<'_, T>,
        get_ctx: &GetWasiCtx<T>,
        fd: u32,
    ) -> std::result::Result<P3FileStatInfo, Errno> {
        self.call_errno(
            store,
            get_ctx,
            self.fd_filestat_get,
            &[Val::I32(fd as i32), Val::I32(0)],
        )?;
        self.read_filestat_at(store, 0)
    }

    fn path_filestat_get<T>(
        &self,
        store: &mut StoreContextMut<'_, T>,
        get_ctx: &GetWasiCtx<T>,
        dir_fd: u32,
        lookup_flags: u32,
        path: &str,
    ) -> std::result::Result<P3FileStatInfo, Errno> {
        let path_off = 128u32;
        self.write_bytes(store, path_off, path.as_bytes())?;
        self.call_errno(
            store,
            get_ctx,
            self.path_filestat_get,
            &[
                Val::I32(dir_fd as i32),
                Val::I32(lookup_flags as i32),
                Val::I32(path_off as i32),
                Val::I32(path.len() as i32),
                Val::I32(0),
            ],
        )?;
        self.read_filestat_at(store, 0)
    }

    fn read_filestat_at<T>(
        &self,
        store: &StoreContextMut<'_, T>,
        off: u32,
    ) -> std::result::Result<P3FileStatInfo, Errno> {
        let filetype = self.read_bytes(store, off + 16, 1)?[0];
        Ok(P3FileStatInfo {
            filetype,
            nlink: self.read_u64(store, off + 24),
            size: self.read_u64(store, off + 32),
            atim: self.read_u64(store, off + 40),
            mtim: self.read_u64(store, off + 48),
            ctim: self.read_u64(store, off + 56),
        })
    }

    fn preopens<T>(
        &self,
        store: &mut StoreContextMut<'_, T>,
        get_ctx: &GetWasiCtx<T>,
    ) -> Vec<(u32, String)> {
        let mut out = Vec::new();
        for fd in 3u32..1024u32 {
            if self
                .call_errno(
                    store,
                    get_ctx,
                    self.fd_prestat_get,
                    &[Val::I32(fd as i32), Val::I32(0)],
                )
                .is_err()
            {
                break;
            }
            let tag = self.read_u16(store, 0) & 0xff;
            if tag != 0 {
                continue;
            }
            let name_len = self.read_u32(store, 4) as usize;
            let name_off = 16u32;
            if self
                .ensure_scratch(store, (name_off as usize) + name_len)
                .is_err()
            {
                break;
            }
            if self
                .call_errno(
                    store,
                    get_ctx,
                    self.fd_prestat_dir_name,
                    &[
                        Val::I32(fd as i32),
                        Val::I32(name_off as i32),
                        Val::I32(name_len as i32),
                    ],
                )
                .is_ok()
                && let Ok(bytes) = self.read_bytes(store, name_off, name_len)
            {
                let name = String::from_utf8_lossy(&bytes).into_owned();
                out.push((fd, name));
            }
        }
        out
    }

    #[allow(clippy::too_many_arguments)]
    fn path_open<T>(
        &self,
        store: &mut StoreContextMut<'_, T>,
        get_ctx: &GetWasiCtx<T>,
        dir_fd: u32,
        dirflags: u32,
        path: &str,
        oflags: u32,
        rights_base: u64,
        rights_inheriting: u64,
        fd_flags: u32,
    ) -> std::result::Result<u32, Errno> {
        let path_off = 32u32;
        self.write_bytes(store, path_off, path.as_bytes())?;
        self.call_errno(
            store,
            get_ctx,
            self.path_open,
            &[
                Val::I32(dir_fd as i32),
                Val::I32(dirflags as i32),
                Val::I32(path_off as i32),
                Val::I32(path.len() as i32),
                Val::I32(oflags as i32),
                Val::I64(rights_base as i64),
                Val::I64(rights_inheriting as i64),
                Val::I32(fd_flags as i32),
                Val::I32(0),
            ],
        )?;
        Ok(self.read_u32(store, 0))
    }

    fn path_create_directory<T>(
        &self,
        store: &mut StoreContextMut<'_, T>,
        get_ctx: &GetWasiCtx<T>,
        dir_fd: u32,
        path: &str,
    ) -> std::result::Result<(), Errno> {
        let path_off = 32u32;
        self.write_bytes(store, path_off, path.as_bytes())?;
        self.call_errno(
            store,
            get_ctx,
            self.path_create_directory,
            &[
                Val::I32(dir_fd as i32),
                Val::I32(path_off as i32),
                Val::I32(path.len() as i32),
            ],
        )
    }

    fn path_unlink_file<T>(
        &self,
        store: &mut StoreContextMut<'_, T>,
        get_ctx: &GetWasiCtx<T>,
        dir_fd: u32,
        path: &str,
    ) -> std::result::Result<(), Errno> {
        let path_off = 32u32;
        self.write_bytes(store, path_off, path.as_bytes())?;
        self.call_errno(
            store,
            get_ctx,
            self.path_unlink_file,
            &[
                Val::I32(dir_fd as i32),
                Val::I32(path_off as i32),
                Val::I32(path.len() as i32),
            ],
        )
    }

    fn path_remove_directory<T>(
        &self,
        store: &mut StoreContextMut<'_, T>,
        get_ctx: &GetWasiCtx<T>,
        dir_fd: u32,
        path: &str,
    ) -> std::result::Result<(), Errno> {
        let path_off = 32u32;
        self.write_bytes(store, path_off, path.as_bytes())?;
        self.call_errno(
            store,
            get_ctx,
            self.path_remove_directory,
            &[
                Val::I32(dir_fd as i32),
                Val::I32(path_off as i32),
                Val::I32(path.len() as i32),
            ],
        )
    }

    fn path_rename<T>(
        &self,
        store: &mut StoreContextMut<'_, T>,
        get_ctx: &GetWasiCtx<T>,
        old_fd: u32,
        old_path: &str,
        new_fd: u32,
        new_path: &str,
    ) -> std::result::Result<(), Errno> {
        let old_off = 32u32;
        self.write_bytes(store, old_off, old_path.as_bytes())?;
        let new_off = old_off
            .checked_add(old_path.len() as u32)
            .and_then(|v| v.checked_add(16))
            .ok_or(Errno::Overflow)?;
        self.write_bytes(store, new_off, new_path.as_bytes())?;
        self.call_errno(
            store,
            get_ctx,
            self.path_rename,
            &[
                Val::I32(old_fd as i32),
                Val::I32(old_off as i32),
                Val::I32(old_path.len() as i32),
                Val::I32(new_fd as i32),
                Val::I32(new_off as i32),
                Val::I32(new_path.len() as i32),
            ],
        )
    }

    fn fd_filestat_set_size<T>(
        &self,
        store: &mut StoreContextMut<'_, T>,
        get_ctx: &GetWasiCtx<T>,
        fd: u32,
        size: u64,
    ) -> std::result::Result<(), Errno> {
        self.call_errno(
            store,
            get_ctx,
            self.fd_filestat_set_size,
            &[Val::I32(fd as i32), Val::I64(size as i64)],
        )
    }

    fn fd_sync<T>(
        &self,
        store: &mut StoreContextMut<'_, T>,
        get_ctx: &GetWasiCtx<T>,
        fd: u32,
    ) -> std::result::Result<(), Errno> {
        self.call_errno(store, get_ctx, self.fd_sync, &[Val::I32(fd as i32)])
    }

    fn fd_datasync<T>(
        &self,
        store: &mut StoreContextMut<'_, T>,
        get_ctx: &GetWasiCtx<T>,
        fd: u32,
    ) -> std::result::Result<(), Errno> {
        self.call_errno(store, get_ctx, self.fd_datasync, &[Val::I32(fd as i32)])
    }
}

// -----------------------------------------------------------------------------
// WASI 0.3 Shared Component Value Types & Error Conversions
// -----------------------------------------------------------------------------

fn datetime_type() -> ValType {
    ValType::Record(vec![
        ("seconds".into(), ValType::U64),
        ("nanoseconds".into(), ValType::U32),
    ])
}

fn ns_to_datetime_val(ns: u64) -> ComponentVal {
    ComponentVal::Record(vec![
        ("seconds".into(), ComponentVal::U64(ns / 1_000_000_000)),
        (
            "nanoseconds".into(),
            ComponentVal::U32((ns % 1_000_000_000) as u32),
        ),
    ])
}

fn cli_error_code_type() -> ValType {
    ValType::Enum(vec![
        "io".into(),
        "illegal-byte-sequence".into(),
        "pipe".into(),
    ])
}

fn errno_to_cli_error_val(errno: Errno) -> ComponentVal {
    match errno {
        Errno::Ilseq => ComponentVal::enum_val(1, "illegal-byte-sequence"),
        Errno::Pipe => ComponentVal::enum_val(2, "pipe"),
        _ => ComponentVal::enum_val(0, "io"),
    }
}

fn descriptor_type_enum() -> ValType {
    ValType::Enum(vec![
        "unknown".into(),
        "block-device".into(),
        "character-device".into(),
        "directory".into(),
        "fifo".into(),
        "symbolic-link".into(),
        "regular-file".into(),
        "socket".into(),
    ])
}

fn p1_filetype_to_val(ft: u8) -> ComponentVal {
    match ft {
        1 => ComponentVal::enum_val(1, "block-device"),
        2 => ComponentVal::enum_val(2, "character-device"),
        3 => ComponentVal::enum_val(3, "directory"),
        4 => ComponentVal::enum_val(6, "regular-file"),
        5 | 6 => ComponentVal::enum_val(7, "socket"),
        7 => ComponentVal::enum_val(5, "symbolic-link"),
        _ => ComponentVal::enum_val(0, "unknown"),
    }
}

fn descriptor_flags_type() -> ValType {
    ValType::Flags(vec![
        "read".into(),
        "write".into(),
        "file-integrity-sync".into(),
        "data-integrity-sync".into(),
        "requested-write-sync".into(),
        "mutate-directory".into(),
    ])
}

fn path_flags_type() -> ValType {
    ValType::Flags(vec!["symlink-follow".into()])
}

fn open_flags_type() -> ValType {
    ValType::Flags(vec![
        "create".into(),
        "directory".into(),
        "exclusive".into(),
        "truncate".into(),
    ])
}

fn fs_error_code_enum() -> ValType {
    ValType::Enum(vec![
        "access".into(),
        "would-block".into(),
        "already".into(),
        "bad-descriptor".into(),
        "busy".into(),
        "deadlock".into(),
        "quota".into(),
        "exist".into(),
        "file-too-large".into(),
        "illegal-byte-sequence".into(),
        "in-progress".into(),
        "interrupted".into(),
        "invalid".into(),
        "io".into(),
        "is-directory".into(),
        "loop".into(),
        "too-many-links".into(),
        "message-size".into(),
        "name-too-long".into(),
        "no-device".into(),
        "no-entry".into(),
        "no-lock".into(),
        "insufficient-memory".into(),
        "insufficient-space".into(),
        "not-directory".into(),
        "not-empty".into(),
        "not-recoverable".into(),
        "unsupported".into(),
        "no-tty".into(),
        "no-such-device".into(),
        "overflow".into(),
        "not-permitted".into(),
        "pipe".into(),
        "read-only".into(),
        "invalid-seek".into(),
        "text-file-busy".into(),
        "cross-device".into(),
    ])
}

fn descriptor_stat_type() -> ValType {
    ValType::Record(vec![
        ("type".into(), descriptor_type_enum()),
        ("link-count".into(), ValType::U64),
        ("size".into(), ValType::U64),
        (
            "data-access-timestamp".into(),
            ValType::option(datetime_type()),
        ),
        (
            "data-modification-timestamp".into(),
            ValType::option(datetime_type()),
        ),
        (
            "status-change-timestamp".into(),
            ValType::option(datetime_type()),
        ),
    ])
}

fn directory_entry_type() -> ValType {
    ValType::Record(vec![
        ("type".into(), descriptor_type_enum()),
        ("name".into(), ValType::String),
    ])
}

fn filestat_to_val(info: P3FileStatInfo) -> ComponentVal {
    let opt_ts = |ns: u64| {
        if ns == 0 {
            ComponentVal::none()
        } else {
            ComponentVal::some(ns_to_datetime_val(ns))
        }
    };
    ComponentVal::Record(vec![
        ("type".into(), p1_filetype_to_val(info.filetype)),
        ("link-count".into(), ComponentVal::U64(info.nlink)),
        ("size".into(), ComponentVal::U64(info.size)),
        ("data-access-timestamp".into(), opt_ts(info.atim)),
        ("data-modification-timestamp".into(), opt_ts(info.mtim)),
        ("status-change-timestamp".into(), opt_ts(info.ctim)),
    ])
}

fn errno_from_raw(code: u16) -> Errno {
    match code {
        2 => Errno::Acces,
        6 => Errno::Again,
        7 => Errno::Already,
        8 => Errno::Badf,
        10 => Errno::Busy,
        16 => Errno::Deadlk,
        19 => Errno::Dquot,
        20 => Errno::Exist,
        22 => Errno::FBig,
        25 => Errno::Ilseq,
        26 => Errno::InProgress,
        27 => Errno::Intr,
        28 => Errno::Inval,
        29 => Errno::Io,
        31 => Errno::IsDir,
        32 => Errno::Loop,
        34 => Errno::MLink,
        35 => Errno::MsgSize,
        37 => Errno::NameTooLong,
        43 => Errno::NoDev,
        44 => Errno::NoEnt,
        46 => Errno::NoLck,
        48 => Errno::NoMem,
        51 => Errno::NoSpc,
        52 => Errno::NoSys,
        54 => Errno::NotDir,
        55 => Errno::NotEmpty,
        56 => Errno::NotRecoverable,
        58 => Errno::NotSup,
        59 => Errno::Notty,
        60 => Errno::Nxio,
        61 => Errno::Overflow,
        63 => Errno::Perm,
        64 => Errno::Pipe,
        69 => Errno::Rofs,
        70 => Errno::SPipe,
        74 => Errno::TxtBsy,
        75 => Errno::Xdev,
        76 => Errno::NotCapable,
        _ => Errno::Io,
    }
}

fn errno_to_fs_error_val(errno: Errno) -> ComponentVal {
    let (disc, name) = match errno {
        Errno::Acces | Errno::NotCapable => (0, "access"),
        Errno::Again => (1, "would-block"),
        Errno::Already => (2, "already"),
        Errno::Badf => (3, "bad-descriptor"),
        Errno::Busy => (4, "busy"),
        Errno::Deadlk => (5, "deadlock"),
        Errno::Dquot => (6, "quota"),
        Errno::Exist => (7, "exist"),
        Errno::FBig => (8, "file-too-large"),
        Errno::Ilseq => (9, "illegal-byte-sequence"),
        Errno::InProgress => (10, "in-progress"),
        Errno::Intr => (11, "interrupted"),
        Errno::Inval => (12, "invalid"),
        Errno::IsDir => (14, "is-directory"),
        Errno::Loop => (15, "loop"),
        Errno::MLink => (16, "too-many-links"),
        Errno::MsgSize => (17, "message-size"),
        Errno::NameTooLong => (18, "name-too-long"),
        Errno::NoDev => (19, "no-device"),
        Errno::NoEnt => (20, "no-entry"),
        Errno::NoLck => (21, "no-lock"),
        Errno::NoMem => (22, "insufficient-memory"),
        Errno::NoSpc => (23, "insufficient-space"),
        Errno::NotDir => (24, "not-directory"),
        Errno::NotEmpty => (25, "not-empty"),
        Errno::NotRecoverable => (26, "not-recoverable"),
        Errno::NotSup | Errno::NoSys => (27, "unsupported"),
        Errno::Notty => (28, "no-tty"),
        Errno::Nxio => (29, "no-such-device"),
        Errno::Overflow => (30, "overflow"),
        Errno::Perm => (31, "not-permitted"),
        Errno::Pipe => (32, "pipe"),
        Errno::Rofs => (33, "read-only"),
        Errno::SPipe => (34, "invalid-seek"),
        Errno::TxtBsy => (35, "text-file-busy"),
        Errno::Xdev => (36, "cross-device"),
        _ => (13, "io"),
    };
    ComponentVal::enum_val(disc, name)
}

fn flags_word(v: Option<&ComponentVal>) -> Result<u32> {
    match v {
        Some(ComponentVal::Flags(words)) => Ok(words.first().copied().unwrap_or(0)),
        _ => Err(component_err(ComponentError::canon(
            "expected flags argument",
        ))),
    }
}

fn expect_u64(v: Option<&ComponentVal>, name: &str) -> Result<u64> {
    match v {
        Some(ComponentVal::U64(n)) => Ok(*n),
        _ => Err(component_err(ComponentError::canon(format!(
            "expected u64 argument '{name}'"
        )))),
    }
}

fn expect_u8(v: Option<&ComponentVal>, name: &str) -> Result<u8> {
    match v {
        Some(ComponentVal::U8(n)) => Ok(*n),
        _ => Err(component_err(ComponentError::canon(format!(
            "expected u8 argument '{name}'"
        )))),
    }
}

fn expect_u16(v: Option<&ComponentVal>, name: &str) -> Result<u16> {
    match v {
        Some(ComponentVal::U16(n)) => Ok(*n),
        _ => Err(component_err(ComponentError::canon(format!(
            "expected u16 argument '{name}'"
        )))),
    }
}

fn expect_string<'a>(v: Option<&'a ComponentVal>, name: &str) -> Result<&'a str> {
    match v {
        Some(ComponentVal::String(s)) => Ok(s.as_str()),
        _ => Err(component_err(ComponentError::canon(format!(
            "expected string argument '{name}'"
        )))),
    }
}

fn expect_stream(v: Option<&ComponentVal>, name: &str) -> Result<u32> {
    match v {
        Some(ComponentVal::Stream(h)) => Ok(*h),
        _ => Err(component_err(ComponentError::canon(format!(
            "expected stream handle for '{name}'"
        )))),
    }
}

fn expect_future(v: Option<&ComponentVal>, name: &str) -> Result<u32> {
    match v {
        Some(ComponentVal::Future(h)) => Ok(*h),
        _ => Err(component_err(ComponentError::canon(format!(
            "expected future handle for '{name}'"
        )))),
    }
}

fn expect_borrow_handle(
    v: Option<&ComponentVal>,
    expected_ty: ResourceTypeId,
    name: &str,
) -> Result<ResourceHandle> {
    match v {
        Some(ComponentVal::Borrow(h) | ComponentVal::Own(h)) if h.type_id == expected_ty => Ok(*h),
        _ => Err(component_err(ComponentError::resource(format!(
            "expected borrow<{name}> resource handle"
        )))),
    }
}

fn expect_own_handle(
    v: Option<&ComponentVal>,
    expected_ty: ResourceTypeId,
    name: &str,
) -> Result<ResourceHandle> {
    match v {
        Some(ComponentVal::Own(h)) if h.type_id == expected_ty => Ok(*h),
        _ => Err(component_err(ComponentError::resource(format!(
            "expected own<{name}> resource handle"
        )))),
    }
}

// -----------------------------------------------------------------------------
// SplitMix64 Per-Store Insecure PRNG (Isolated Per Store/Instance)
// -----------------------------------------------------------------------------

fn splitmix64_next(state: &AtomicU64) -> u64 {
    let prev = state.fetch_add(0x9e37_79b9_7f4a_7c15, Ordering::Relaxed);
    let mut z = prev.wrapping_add(0x9e37_79b9_7f4a_7c15);
    z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
    z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
    z ^ (z >> 31)
}

fn ensure_insecure_seed<T: 'static>(
    factory: &P3BridgeFactory<T>,
    store: &mut StoreContextMut<'_, T>,
    resources: &Arc<Mutex<ResourceTable>>,
) -> Result<((u64, u64), Arc<P3InsecureRandomState>)> {
    let (handles, state) = factory.entry_for(store, resources)?;
    if let Ok(guard) = state.seeded.lock()
        && let Some(seed) = *guard
    {
        return Ok((seed, Arc::clone(&state)));
    }
    let raw = handles.random_bytes(store, &factory.get_ctx, 16)?;
    let s0 = u64::from_le_bytes(raw[0..8].try_into().unwrap_or([0; 8]));
    let s1 = u64::from_le_bytes(raw[8..16].try_into().unwrap_or([0; 8]));
    let mut guard = state
        .seeded
        .lock()
        .map_err(|_| component_err(ComponentError::resource("random state lock poisoned")))?;
    if let Some(existing) = *guard {
        return Ok((existing, Arc::clone(&state)));
    }
    state.prng_state.store(s0 ^ s1, Ordering::Relaxed);
    *guard = Some((s0, s1));
    Ok(((s0, s1), Arc::clone(&state)))
}

// -----------------------------------------------------------------------------
// WASI 0.3 Sockets Types, Cooperative Futures & OsReactor Pumps
// -----------------------------------------------------------------------------

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum P3IpAddressFamily {
    Ipv4,
    Ipv6,
}

impl P3IpAddressFamily {
    fn matches_addr(self, addr: SocketAddr) -> bool {
        matches!(
            (self, addr),
            (Self::Ipv4, SocketAddr::V4(_)) | (Self::Ipv6, SocketAddr::V6(_))
        )
    }

    fn to_val(self) -> ComponentVal {
        match self {
            Self::Ipv4 => ComponentVal::enum_val(0, "ipv4"),
            Self::Ipv6 => ComponentVal::enum_val(1, "ipv6"),
        }
    }

    fn from_val(v: Option<&ComponentVal>) -> Result<Self> {
        match v {
            Some(ComponentVal::Enum {
                discriminant: 0, ..
            }) => Ok(Self::Ipv4),
            Some(ComponentVal::Enum {
                discriminant: 1, ..
            }) => Ok(Self::Ipv6),
            _ => Err(component_err(ComponentError::canon(
                "expected ip-address-family enum",
            ))),
        }
    }
}

fn net_error_to_val(code: NetErrorCode) -> ComponentVal {
    let name = match code {
        NetErrorCode::Unknown => "unknown",
        NetErrorCode::AccessDenied => "access-denied",
        NetErrorCode::NotSupported => "not-supported",
        NetErrorCode::InvalidArgument => "invalid-argument",
        NetErrorCode::OutOfMemory => "out-of-memory",
        NetErrorCode::Timeout => "timeout",
        NetErrorCode::ConcurrencyConflict => "concurrency-conflict",
        NetErrorCode::NotInProgress => "not-in-progress",
        NetErrorCode::WouldBlock => "would-block",
        NetErrorCode::InvalidState => "invalid-state",
        NetErrorCode::NewSocketLimit => "new-socket-limit",
        NetErrorCode::AddressNotBindable => "address-not-bindable",
        NetErrorCode::AddressInUse => "address-in-use",
        NetErrorCode::RemoteUnreachable => "remote-unreachable",
        NetErrorCode::ConnectionRefused => "connection-refused",
        NetErrorCode::ConnectionReset => "connection-reset",
        NetErrorCode::ConnectionAborted => "connection-aborted",
        NetErrorCode::DatagramTooLarge => "datagram-too-large",
        NetErrorCode::NameUnresolvable => "name-unresolvable",
        NetErrorCode::TemporaryResolverFailure => "temporary-resolver-failure",
        NetErrorCode::PermanentResolverFailure => "permanent-resolver-failure",
    };
    ComponentVal::enum_val(code as u32, name)
}

fn io_err_to_net_error(err: &io::Error) -> NetErrorCode {
    match err.kind() {
        io::ErrorKind::PermissionDenied => NetErrorCode::AccessDenied,
        io::ErrorKind::AddrInUse => NetErrorCode::AddressInUse,
        io::ErrorKind::AddrNotAvailable => NetErrorCode::AddressNotBindable,
        io::ErrorKind::ConnectionRefused => NetErrorCode::ConnectionRefused,
        io::ErrorKind::ConnectionReset => NetErrorCode::ConnectionReset,
        io::ErrorKind::ConnectionAborted => NetErrorCode::ConnectionAborted,
        io::ErrorKind::WouldBlock => NetErrorCode::WouldBlock,
        io::ErrorKind::TimedOut => NetErrorCode::Timeout,
        io::ErrorKind::InvalidInput => NetErrorCode::InvalidArgument,
        io::ErrorKind::Unsupported => NetErrorCode::NotSupported,
        io::ErrorKind::OutOfMemory => NetErrorCode::OutOfMemory,
        _ => NetErrorCode::Unknown,
    }
}

fn ip_address_family_type() -> ValType {
    ValType::Enum(vec!["ipv4".into(), "ipv6".into()])
}

fn ipv4_address_type() -> ValType {
    ValType::Tuple(vec![ValType::U8, ValType::U8, ValType::U8, ValType::U8])
}

fn ipv6_address_type() -> ValType {
    ValType::Tuple(vec![
        ValType::U16,
        ValType::U16,
        ValType::U16,
        ValType::U16,
        ValType::U16,
        ValType::U16,
        ValType::U16,
        ValType::U16,
    ])
}

fn ip_address_type() -> ValType {
    ValType::Variant(vec![
        VariantCase {
            name: "ipv4".into(),
            ty: Some(ipv4_address_type()),
        },
        VariantCase {
            name: "ipv6".into(),
            ty: Some(ipv6_address_type()),
        },
    ])
}

fn ipv4_socket_address_type() -> ValType {
    ValType::Record(vec![
        ("port".into(), ValType::U16),
        ("address".into(), ipv4_address_type()),
    ])
}

fn ipv6_socket_address_type() -> ValType {
    ValType::Record(vec![
        ("port".into(), ValType::U16),
        ("flow-info".into(), ValType::U32),
        ("address".into(), ipv6_address_type()),
        ("scope-id".into(), ValType::U32),
    ])
}

fn ip_socket_address_type() -> ValType {
    ValType::Variant(vec![
        VariantCase {
            name: "ipv4".into(),
            ty: Some(ipv4_socket_address_type()),
        },
        VariantCase {
            name: "ipv6".into(),
            ty: Some(ipv6_socket_address_type()),
        },
    ])
}

fn shutdown_type_enum() -> ValType {
    ValType::Enum(vec!["receive".into(), "send".into(), "both".into()])
}

fn ip_addr_to_val(ip: IpAddr) -> ComponentVal {
    match ip {
        IpAddr::V4(v4) => {
            let [a, b, c, d] = v4.octets();
            ComponentVal::variant(
                0,
                "ipv4",
                Some(ComponentVal::Tuple(vec![
                    ComponentVal::U8(a),
                    ComponentVal::U8(b),
                    ComponentVal::U8(c),
                    ComponentVal::U8(d),
                ])),
            )
        }
        IpAddr::V6(v6) => {
            let segs = v6.segments();
            ComponentVal::variant(
                1,
                "ipv6",
                Some(ComponentVal::Tuple(
                    segs.into_iter().map(ComponentVal::U16).collect(),
                )),
            )
        }
    }
}

fn socket_addr_to_val(addr: SocketAddr) -> ComponentVal {
    match addr {
        SocketAddr::V4(v4) => {
            let [a, b, c, d] = v4.ip().octets();
            ComponentVal::variant(
                0,
                "ipv4",
                Some(ComponentVal::Record(vec![
                    ("port".into(), ComponentVal::U16(v4.port())),
                    (
                        "address".into(),
                        ComponentVal::Tuple(vec![
                            ComponentVal::U8(a),
                            ComponentVal::U8(b),
                            ComponentVal::U8(c),
                            ComponentVal::U8(d),
                        ]),
                    ),
                ])),
            )
        }
        SocketAddr::V6(v6) => {
            let segs = v6.ip().segments();
            ComponentVal::variant(
                1,
                "ipv6",
                Some(ComponentVal::Record(vec![
                    ("port".into(), ComponentVal::U16(v6.port())),
                    ("flow-info".into(), ComponentVal::U32(v6.flowinfo())),
                    (
                        "address".into(),
                        ComponentVal::Tuple(segs.into_iter().map(ComponentVal::U16).collect()),
                    ),
                    ("scope-id".into(), ComponentVal::U32(v6.scope_id())),
                ])),
            )
        }
    }
}

fn val_to_socket_addr(v: Option<&ComponentVal>) -> Result<SocketAddr> {
    let Some(ComponentVal::Variant {
        discriminant,
        payload,
        ..
    }) = v
    else {
        return Err(component_err(ComponentError::canon(
            "expected ip-socket-address variant",
        )));
    };
    match (*discriminant, payload.as_deref()) {
        (0, Some(ComponentVal::Record(fields))) => {
            let mut port = None;
            let mut octets = None;
            for (k, fv) in fields {
                match (k.as_str(), fv) {
                    ("port", ComponentVal::U16(p)) => port = Some(*p),
                    ("address", ComponentVal::Tuple(items)) if items.len() == 4 => {
                        let mut b = [0u8; 4];
                        for (i, item) in items.iter().enumerate() {
                            let ComponentVal::U8(v) = item else {
                                return Err(component_err(ComponentError::canon(
                                    "expected u8 in ipv4-address",
                                )));
                            };
                            b[i] = *v;
                        }
                        octets = Some(b);
                    }
                    _ => {}
                }
            }
            let (Some(port), Some([a, b, c, d])) = (port, octets) else {
                return Err(component_err(ComponentError::canon(
                    "malformed ipv4-socket-address",
                )));
            };
            Ok(SocketAddr::new(IpAddr::V4(Ipv4Addr::new(a, b, c, d)), port))
        }
        (1, Some(ComponentVal::Record(fields))) => {
            let mut port = None;
            let mut flowinfo = 0u32;
            let mut scope_id = 0u32;
            let mut segs = None;
            for (k, fv) in fields {
                match (k.as_str(), fv) {
                    ("port", ComponentVal::U16(p)) => port = Some(*p),
                    ("flow-info", ComponentVal::U32(f)) => flowinfo = *f,
                    ("scope-id", ComponentVal::U32(s)) => scope_id = *s,
                    ("address", ComponentVal::Tuple(items)) if items.len() == 8 => {
                        let mut s = [0u16; 8];
                        for (i, item) in items.iter().enumerate() {
                            let ComponentVal::U16(v) = item else {
                                return Err(component_err(ComponentError::canon(
                                    "expected u16 in ipv6-address",
                                )));
                            };
                            s[i] = *v;
                        }
                        segs = Some(s);
                    }
                    _ => {}
                }
            }
            let (Some(port), Some([a, b, c, d, e, f, g, h])) = (port, segs) else {
                return Err(component_err(ComponentError::canon(
                    "malformed ipv6-socket-address",
                )));
            };
            let ip = Ipv6Addr::new(a, b, c, d, e, f, g, h);
            Ok(SocketAddr::V6(std::net::SocketAddrV6::new(
                ip, port, flowinfo, scope_id,
            )))
        }
        _ => Err(component_err(ComponentError::canon(
            "invalid ip-socket-address variant",
        ))),
    }
}

/// Cooperative async TCP connect future waking the active [`crate::AsyncComponentRuntime`]
/// without blocking the reactor thread.
struct AsyncTcpConnectFuture {
    done: Arc<AtomicBool>,
    result: Arc<Mutex<Option<std::result::Result<TcpStream, NetErrorCode>>>>,
    waker_slot: Arc<Mutex<Option<Waker>>>,
}

impl AsyncTcpConnectFuture {
    fn start(addr: SocketAddr, timeout: Duration) -> Self {
        let done = Arc::new(AtomicBool::new(false));
        let result = Arc::new(Mutex::new(None));
        let waker_slot: Arc<Mutex<Option<Waker>>> = Arc::new(Mutex::new(None));

        let d = Arc::clone(&done);
        let r = Arc::clone(&result);
        let w = Arc::clone(&waker_slot);
        thread::spawn(move || {
            let outcome = match TcpStream::connect_timeout(&addr, timeout) {
                Ok(stream) => match stream.set_nonblocking(true) {
                    Ok(()) => Ok(stream),
                    Err(e) => Err(io_err_to_net_error(&e)),
                },
                Err(e) => Err(io_err_to_net_error(&e)),
            };
            {
                let mut guard = r.lock().unwrap_or_else(|e| e.into_inner());
                *guard = Some(outcome);
                d.store(true, Ordering::Release);
            }
            if let Some(waker) = w.lock().unwrap_or_else(|e| e.into_inner()).take() {
                waker.wake();
            }
        });

        Self {
            done,
            result,
            waker_slot,
        }
    }
}

impl Future for AsyncTcpConnectFuture {
    type Output = std::result::Result<TcpStream, NetErrorCode>;

    fn poll(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
        if self.done.load(Ordering::Acquire) {
            let mut guard = self.result.lock().unwrap_or_else(|e| e.into_inner());
            if let Some(out) = guard.take() {
                return Poll::Ready(out);
            }
        }
        {
            let mut wg = self.waker_slot.lock().unwrap_or_else(|e| e.into_inner());
            *wg = Some(cx.waker().clone());
        }
        if self.done.load(Ordering::Acquire) {
            let mut guard = self.result.lock().unwrap_or_else(|e| e.into_inner());
            if let Some(out) = guard.take() {
                return Poll::Ready(out);
            }
        }
        Poll::Pending
    }
}

/// Cooperative nonblocking `TcpStream` write future multiplexed directly on the active
/// [`crate::AsyncComponentRuntime`]'s [`OsReactor`] + [`TimerRegistration`].
struct AsyncTcpWriteAllFuture<'a> {
    stream: &'a TcpStream,
    data: &'a [u8],
    pos: usize,
    deadline: Option<Instant>,
    io_guard: Option<ReactorIoGuard>,
    timer: TimerRegistration,
}

impl<'a> AsyncTcpWriteAllFuture<'a> {
    fn new(stream: &'a TcpStream, data: &'a [u8], deadline: Option<Instant>) -> Self {
        Self {
            stream,
            data,
            pos: 0,
            deadline,
            io_guard: None,
            timer: TimerRegistration::new(),
        }
    }
}

impl Future for AsyncTcpWriteAllFuture<'_> {
    type Output = std::result::Result<(), NetErrorCode>;

    fn poll(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
        let this = self.get_mut();
        while this.pos < this.data.len() {
            if let Some(dl) = this.deadline
                && Instant::now() >= dl
            {
                this.io_guard = None;
                this.timer.cancel();
                return Poll::Ready(Err(NetErrorCode::Timeout));
            }
            let mut s_ref = this.stream;
            match s_ref.write(&this.data[this.pos..]) {
                Ok(0) => {
                    this.io_guard = None;
                    this.timer.cancel();
                    return Poll::Ready(Err(NetErrorCode::ConnectionReset));
                }
                Ok(n) => {
                    this.pos += n;
                }
                Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
                Err(e) if e.kind() == io::ErrorKind::WouldBlock => {
                    this.io_guard = None;
                    if let Some(Ok(guard)) =
                        register_current_tcp_stream(this.stream, ReactorInterest::WRITABLE, cx)
                    {
                        this.io_guard = Some(guard);
                        if let Some(dl) = this.deadline {
                            this.timer.arm(cx, dl);
                        }
                    } else {
                        let next_wake = Instant::now() + Duration::from_millis(2);
                        let arm_at = this.deadline.map_or(next_wake, |dl| dl.min(next_wake));
                        this.timer.arm(cx, arm_at);
                    }
                    return Poll::Pending;
                }
                Err(e) => {
                    this.io_guard = None;
                    this.timer.cancel();
                    return Poll::Ready(Err(io_err_to_net_error(&e)));
                }
            }
        }
        this.io_guard = None;
        this.timer.cancel();
        Poll::Ready(Ok(()))
    }
}

/// Cooperative nonblocking `TcpStream` read-once future multiplexed directly on the active
/// [`crate::AsyncComponentRuntime`]'s [`OsReactor`] + [`TimerRegistration`].
struct AsyncTcpReadOnceFuture<'a> {
    stream: &'a TcpStream,
    buf: &'a mut [u8],
    deadline: Option<Instant>,
    io_guard: Option<ReactorIoGuard>,
    timer: TimerRegistration,
}

impl<'a> AsyncTcpReadOnceFuture<'a> {
    fn new(stream: &'a TcpStream, buf: &'a mut [u8], deadline: Option<Instant>) -> Self {
        Self {
            stream,
            buf,
            deadline,
            io_guard: None,
            timer: TimerRegistration::new(),
        }
    }
}

impl Future for AsyncTcpReadOnceFuture<'_> {
    type Output = io::Result<usize>;

    fn poll(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
        let this = self.get_mut();
        loop {
            if let Some(dl) = this.deadline
                && Instant::now() >= dl
            {
                this.io_guard = None;
                this.timer.cancel();
                return Poll::Ready(Err(io::Error::new(
                    io::ErrorKind::TimedOut,
                    "TCP read timeout",
                )));
            }
            let mut s_ref = this.stream;
            match s_ref.read(this.buf) {
                Ok(n) => {
                    this.io_guard = None;
                    this.timer.cancel();
                    return Poll::Ready(Ok(n));
                }
                Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
                Err(e) if e.kind() == io::ErrorKind::WouldBlock => {
                    this.io_guard = None;
                    if let Some(Ok(guard)) =
                        register_current_tcp_stream(this.stream, ReactorInterest::READABLE, cx)
                    {
                        this.io_guard = Some(guard);
                        if let Some(dl) = this.deadline {
                            this.timer.arm(cx, dl);
                        }
                    } else {
                        let next_wake = Instant::now() + Duration::from_millis(2);
                        let arm_at = this.deadline.map_or(next_wake, |dl| dl.min(next_wake));
                        this.timer.arm(cx, arm_at);
                    }
                    return Poll::Pending;
                }
                Err(e) => {
                    this.io_guard = None;
                    this.timer.cancel();
                    return Poll::Ready(Err(e));
                }
            }
        }
    }
}

enum P3TcpState {
    Unbound,
    Bound(TcpListener),
    Listening {
        listener: TcpListener,
        stop: Arc<AtomicBool>,
    },
    Connecting,
    Connected {
        stream: Arc<TcpStream>,
        receiving: bool,
        rx_stop: Option<Arc<AtomicBool>>,
    },
    Closed,
}

struct P3TcpSocketInner {
    family: P3IpAddressFamily,
    state: P3TcpState,
    _slot: SocketSlotGuard,
}

struct P3TcpSocket {
    inner: Arc<Mutex<P3TcpSocketInner>>,
}

impl Drop for P3TcpSocketInner {
    fn drop(&mut self) {
        match &self.state {
            P3TcpState::Listening { stop, .. } => {
                stop.store(true, Ordering::Release);
            }
            P3TcpState::Connected {
                rx_stop: Some(stop),
                ..
            } => {
                stop.store(true, Ordering::Release);
            }
            _ => {}
        }
    }
}

struct ReactorWakerAdapter(wtime_wasi_host::ReactorWaker);

impl Wake for ReactorWakerAdapter {
    fn wake(self: Arc<Self>) {
        let _ = self.0.wake();
    }

    fn wake_by_ref(self: &Arc<Self>) {
        let _ = self.0.wake();
    }
}

/// Pumps incoming bytes from a nonblocking `TcpStream` into a WASI 0.3 `stream<u8>` + completion
/// `future<result<_, error-code>>` driven by [`OsReactor`].
fn spawn_tcp_rx_pump(
    stream: Arc<TcpStream>,
    async_state: Arc<Mutex<AsyncStateTable>>,
    stream_w: u32,
    fut_w: u32,
    stop: Arc<AtomicBool>,
) {
    let weak_table = Arc::downgrade(&async_state);
    thread::spawn(move || {
        let reactor = OsReactor::new().ok();
        let reactor_waker = reactor
            .as_ref()
            .map(|r| Waker::from(Arc::new(ReactorWakerAdapter(r.waker()))));
        let token = ReactorToken(1);
        if let Some(r) = &reactor {
            let _ = r.register_tcp_stream(&stream, token, ReactorInterest::READABLE);
        }

        let mut events: Vec<ReactorEvent> = Vec::with_capacity(8);
        let mut buf = [0u8; 8192];
        let mut pending: VecDeque<u8> = VecDeque::new();
        let mut set_opt: Option<u32> = None;
        let mut completion: ComponentVal = ComponentVal::ok(None);

        'pump: loop {
            if stop.load(Ordering::Acquire) {
                break;
            }
            let Some(table) = weak_table.upgrade() else {
                return;
            };

            // 1) Flush any buffered bytes into `stream_w`.
            if !pending.is_empty() {
                let mut blocked_on_guest = false;
                {
                    let Ok(mut guard) = table.lock() else {
                        return;
                    };
                    let free = guard
                        .max_buffered_items()
                        .saturating_sub(guard.buffered_items());
                    let take_n = pending.len().min(STREAM_CHUNK_ITEMS).min(free);
                    if take_n > 0 {
                        let chunk: Vec<ComponentVal> =
                            pending.drain(..take_n).map(ComponentVal::U8).collect();
                        match guard.stream_write(stream_w, chunk) {
                            Ok(code) if AsyncResultCode::is_blocked(code) => {
                                blocked_on_guest = true;
                            }
                            Ok(code) => {
                                let status = AsyncResultCode::status(code);
                                if status == AsyncResultCode::DROPPED
                                    || status == AsyncResultCode::CANCELLED
                                {
                                    break 'pump;
                                }
                            }
                            Err(_) => break 'pump,
                        }
                    } else {
                        blocked_on_guest = true;
                    }
                    if blocked_on_guest && let Some(w) = &reactor_waker {
                        let set = match set_opt {
                            Some(s) => Some(s),
                            None => guard.waitable_set_new().ok().and_then(|s| {
                                if guard.waitable_join(stream_w, s).is_ok() {
                                    set_opt = Some(s);
                                    Some(s)
                                } else {
                                    let _ = guard.waitable_set_drop(s);
                                    None
                                }
                            }),
                        };
                        if let Some(s) = set {
                            let _ = guard.register_waitable_set_waker_in(
                                HOST_ASYNC_INSTANCE_ID,
                                s,
                                w.clone(),
                            );
                        }
                    }
                }
                if blocked_on_guest {
                    if let Some(r) = &reactor {
                        let _ = r.poll(&mut events, Some(Duration::from_millis(25)));
                    } else {
                        thread::sleep(Duration::from_millis(5));
                    }
                    if let Ok(mut guard) = table.lock()
                        && let Some(s) = set_opt
                        && let Ok(Some(ev)) = guard.waitable_set_poll(s)
                        && ev.code == AsyncEventCode::StreamWrite
                    {
                        let status = AsyncResultCode::status(ev.payload);
                        if status == AsyncResultCode::DROPPED
                            || status == AsyncResultCode::CANCELLED
                        {
                            break 'pump;
                        }
                    }
                    continue;
                }
            }

            // 2) Try nonblocking socket read.
            let mut s_ref: &TcpStream = &stream;
            match s_ref.read(&mut buf) {
                Ok(0) => {
                    completion = ComponentVal::ok(None);
                    break 'pump;
                }
                Ok(n) => {
                    pending.extend(&buf[..n]);
                }
                Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
                Err(e) if e.kind() == io::ErrorKind::WouldBlock => {
                    if let Some(r) = &reactor {
                        let _ = r.poll(&mut events, Some(Duration::from_millis(50)));
                    } else {
                        thread::sleep(Duration::from_millis(5));
                    }
                }
                Err(e) => {
                    completion = ComponentVal::err(Some(net_error_to_val(io_err_to_net_error(&e))));
                    break 'pump;
                }
            }
        }

        if let Some(r) = &reactor {
            let _ = r.deregister_token(token);
        }
        if let Some(table) = weak_table.upgrade()
            && let Ok(mut guard) = table.lock()
        {
            let _ = guard.stream_cancel_write(stream_w);
            if let Some(s) = set_opt {
                let _ = guard.waitable_join(stream_w, 0);
                let _ = guard.waitable_set_drop(s);
            }
            let _ = guard.stream_drop_writable(stream_w);
            let _ = guard.future_write(fut_w, Some(completion));
            let _ = guard.future_drop_writable(fut_w);
        }
    });
}

/// Pumps accepted TCP connections from a nonblocking `TcpListener` into a WASI 0.3
/// `stream<own<tcp-socket>>` driven by [`OsReactor`].
#[allow(clippy::too_many_arguments)]
fn spawn_tcp_accept_pump(
    listener: TcpListener,
    family: P3IpAddressFamily,
    quota: SocketQuota,
    tcp_socket_ty: ResourceTypeId,
    resources: Arc<Mutex<ResourceTable>>,
    async_state: Arc<Mutex<AsyncStateTable>>,
    stream_w: u32,
    stop: Arc<AtomicBool>,
) {
    let weak_res = Arc::downgrade(&resources);
    let weak_table = Arc::downgrade(&async_state);
    thread::spawn(move || {
        let reactor = OsReactor::new().ok();
        let token = ReactorToken(1);
        if let Some(r) = &reactor {
            let _ = r.register_tcp_listener(&listener, token, ReactorInterest::READABLE);
        }
        let mut events: Vec<ReactorEvent> = Vec::with_capacity(8);

        'accept: loop {
            if stop.load(Ordering::Acquire) {
                break;
            }
            let (Some(res_table), Some(table)) = (weak_res.upgrade(), weak_table.upgrade()) else {
                return;
            };
            match listener.accept() {
                Ok((stream, _peer)) => {
                    if stream.set_nonblocking(true).is_err() {
                        continue;
                    }
                    let Ok(slot) = quota.try_acquire() else {
                        continue;
                    };
                    let sock = P3TcpSocket {
                        inner: Arc::new(Mutex::new(P3TcpSocketInner {
                            family,
                            state: P3TcpState::Connected {
                                stream: Arc::new(stream),
                                receiving: false,
                                rx_stop: None,
                            },
                            _slot: slot,
                        })),
                    };
                    let handle = {
                        let Ok(mut rguard) = res_table.lock() else {
                            break 'accept;
                        };
                        match rguard.new_host_own(tcp_socket_ty, sock) {
                            Ok(h) => h,
                            Err(_) => continue,
                        }
                    };
                    let dropped = {
                        let Ok(mut aguard) = table.lock() else {
                            break 'accept;
                        };
                        match aguard.stream_write(stream_w, vec![ComponentVal::Own(handle)]) {
                            Ok(code) => {
                                let status = AsyncResultCode::status(code);
                                status == AsyncResultCode::DROPPED
                                    || status == AsyncResultCode::CANCELLED
                            }
                            Err(_) => true,
                        }
                    };
                    if dropped {
                        if let Ok(mut rguard) = res_table.lock() {
                            let _ = rguard.drop_handle(handle.type_id, handle.table_id);
                        }
                        break 'accept;
                    }
                }
                Err(e) if e.kind() == io::ErrorKind::WouldBlock => {
                    if let Some(r) = &reactor {
                        let _ = r.poll(&mut events, Some(Duration::from_millis(50)));
                    } else {
                        thread::sleep(Duration::from_millis(5));
                    }
                }
                Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
                Err(_) => break 'accept,
            }
        }

        if let Some(r) = &reactor {
            let _ = r.deregister_token(token);
        }
        if let Some(table) = weak_table.upgrade()
            && let Ok(mut guard) = table.lock()
        {
            let _ = guard.stream_cancel_write(stream_w);
            let _ = guard.stream_drop_writable(stream_w);
        }
    });
}

type ResolveOutcomeCell = Arc<Mutex<Option<std::result::Result<Vec<IpAddr>, NetErrorCode>>>>;

/// Cooperative async DNS resolution future enforcing [`WasiNetPolicy`] on both hostname and
/// resolved IP addresses.
struct AsyncResolveFuture {
    done: Arc<AtomicBool>,
    result: ResolveOutcomeCell,
    waker_slot: Arc<Mutex<Option<Waker>>>,
}

impl AsyncResolveFuture {
    fn start(name: String, policy: WasiNetPolicy) -> Self {
        let done = Arc::new(AtomicBool::new(false));
        let result = Arc::new(Mutex::new(None));
        let waker_slot: Arc<Mutex<Option<Waker>>> = Arc::new(Mutex::new(None));

        let d = Arc::clone(&done);
        let r = Arc::clone(&result);
        let w = Arc::clone(&waker_slot);
        thread::spawn(move || {
            let outcome = match (name.as_str(), 0u16).to_socket_addrs() {
                Ok(iter) => {
                    let mut ips = Vec::new();
                    for sa in iter {
                        let ip = sa.ip();
                        if policy.permits_socket_addr(SocketAddr::new(ip, 80)) && !ips.contains(&ip)
                        {
                            ips.push(ip);
                        }
                    }
                    if ips.is_empty() {
                        Err(NetErrorCode::NameUnresolvable)
                    } else {
                        Ok(ips)
                    }
                }
                Err(_) => Err(NetErrorCode::NameUnresolvable),
            };
            {
                let mut guard = r.lock().unwrap_or_else(|e| e.into_inner());
                *guard = Some(outcome);
                d.store(true, Ordering::Release);
            }
            if let Some(waker) = w.lock().unwrap_or_else(|e| e.into_inner()).take() {
                waker.wake();
            }
        });

        Self {
            done,
            result,
            waker_slot,
        }
    }
}

impl Future for AsyncResolveFuture {
    type Output = std::result::Result<Vec<IpAddr>, NetErrorCode>;

    fn poll(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
        if self.done.load(Ordering::Acquire) {
            let mut guard = self.result.lock().unwrap_or_else(|e| e.into_inner());
            if let Some(out) = guard.take() {
                return Poll::Ready(out);
            }
        }
        {
            let mut wg = self.waker_slot.lock().unwrap_or_else(|e| e.into_inner());
            *wg = Some(cx.waker().clone());
        }
        if self.done.load(Ordering::Acquire) {
            let mut guard = self.result.lock().unwrap_or_else(|e| e.into_inner());
            if let Some(out) = guard.take() {
                return Poll::Ready(out);
            }
        }
        Poll::Pending
    }
}

// -----------------------------------------------------------------------------
// WASI 0.3 HTTP Types, Resources & Cooperative HTTP/HTTPS Client
// -----------------------------------------------------------------------------

fn http_method_type() -> ValType {
    ValType::Variant(vec![
        VariantCase {
            name: "get".into(),
            ty: None,
        },
        VariantCase {
            name: "head".into(),
            ty: None,
        },
        VariantCase {
            name: "post".into(),
            ty: None,
        },
        VariantCase {
            name: "put".into(),
            ty: None,
        },
        VariantCase {
            name: "delete".into(),
            ty: None,
        },
        VariantCase {
            name: "connect".into(),
            ty: None,
        },
        VariantCase {
            name: "options".into(),
            ty: None,
        },
        VariantCase {
            name: "trace".into(),
            ty: None,
        },
        VariantCase {
            name: "patch".into(),
            ty: None,
        },
        VariantCase {
            name: "other".into(),
            ty: Some(ValType::String),
        },
    ])
}

fn http_scheme_type() -> ValType {
    ValType::Variant(vec![
        VariantCase {
            name: "HTTP".into(),
            ty: None,
        },
        VariantCase {
            name: "HTTPS".into(),
            ty: None,
        },
        VariantCase {
            name: "other".into(),
            ty: Some(ValType::String),
        },
    ])
}

fn http_header_error_type() -> ValType {
    ValType::Variant(vec![
        VariantCase {
            name: "invalid-syntax".into(),
            ty: None,
        },
        VariantCase {
            name: "forbidden".into(),
            ty: None,
        },
        VariantCase {
            name: "immutable".into(),
            ty: None,
        },
        VariantCase {
            name: "size-exceeded".into(),
            ty: None,
        },
        VariantCase {
            name: "other".into(),
            ty: Some(ValType::option(ValType::String)),
        },
    ])
}

fn header_err_invalid() -> ComponentVal {
    ComponentVal::variant(0, "invalid-syntax", None)
}

fn header_err_immutable() -> ComponentVal {
    ComponentVal::variant(2, "immutable", None)
}

fn header_err_size() -> ComponentVal {
    ComponentVal::variant(3, "size-exceeded", None)
}

fn method_str_to_val(method: &str) -> ComponentVal {
    match method {
        "GET" => ComponentVal::variant(0, "get", None),
        "HEAD" => ComponentVal::variant(1, "head", None),
        "POST" => ComponentVal::variant(2, "post", None),
        "PUT" => ComponentVal::variant(3, "put", None),
        "DELETE" => ComponentVal::variant(4, "delete", None),
        "CONNECT" => ComponentVal::variant(5, "connect", None),
        "OPTIONS" => ComponentVal::variant(6, "options", None),
        "TRACE" => ComponentVal::variant(7, "trace", None),
        "PATCH" => ComponentVal::variant(8, "patch", None),
        other => ComponentVal::variant(9, "other", Some(ComponentVal::String(other.to_owned()))),
    }
}

fn val_to_method_str(v: Option<&ComponentVal>) -> Result<String> {
    let Some(ComponentVal::Variant {
        discriminant,
        payload,
        ..
    }) = v
    else {
        return Err(component_err(ComponentError::canon(
            "expected http method variant",
        )));
    };
    Ok(match discriminant {
        0 => "GET".into(),
        1 => "HEAD".into(),
        2 => "POST".into(),
        3 => "PUT".into(),
        4 => "DELETE".into(),
        5 => "CONNECT".into(),
        6 => "OPTIONS".into(),
        7 => "TRACE".into(),
        8 => "PATCH".into(),
        9 => match payload.as_deref() {
            Some(ComponentVal::String(s)) => s.clone(),
            _ => {
                return Err(component_err(ComponentError::canon(
                    "expected string payload for method::other",
                )));
            }
        },
        _ => {
            return Err(component_err(ComponentError::canon(
                "invalid http method discriminant",
            )));
        }
    })
}

fn scheme_str_to_val(scheme: &str) -> ComponentVal {
    if scheme.eq_ignore_ascii_case("http") {
        ComponentVal::variant(0, "HTTP", None)
    } else if scheme.eq_ignore_ascii_case("https") {
        ComponentVal::variant(1, "HTTPS", None)
    } else {
        ComponentVal::variant(2, "other", Some(ComponentVal::String(scheme.to_owned())))
    }
}

fn val_to_scheme_str(v: &ComponentVal) -> Result<String> {
    let ComponentVal::Variant {
        discriminant,
        payload,
        ..
    } = v
    else {
        return Err(component_err(ComponentError::canon(
            "expected http scheme variant",
        )));
    };
    Ok(match discriminant {
        0 => "http".into(),
        1 => "https".into(),
        2 => match payload.as_deref() {
            Some(ComponentVal::String(s)) => s.clone(),
            _ => {
                return Err(component_err(ComponentError::canon(
                    "expected string payload for scheme::other",
                )));
            }
        },
        _ => {
            return Err(component_err(ComponentError::canon(
                "invalid http scheme discriminant",
            )));
        }
    })
}

fn is_valid_request_target(target: &str) -> bool {
    !target.is_empty() && target.len() <= 8192 && target.bytes().all(|b| (0x21..=0x7e).contains(&b))
}

fn is_valid_authority(auth: &str) -> bool {
    !auth.is_empty()
        && auth.len() <= 512
        && auth
            .bytes()
            .all(|b| (0x21..=0x7e).contains(&b) && !matches!(b, b'/' | b'?' | b'#' | b'\\'))
}

fn parse_authority(
    auth: &str,
    default_port: u16,
) -> std::result::Result<(String, u16), HttpErrorCode> {
    if !is_valid_authority(auth) {
        return Err(HttpErrorCode::HttpProtocolError);
    }
    if let Some(rest) = auth.strip_prefix('[') {
        let Some((host, tail)) = rest.split_once(']') else {
            return Err(HttpErrorCode::HttpProtocolError);
        };
        if host.is_empty() {
            return Err(HttpErrorCode::HttpProtocolError);
        }
        if tail.is_empty() {
            return Ok((host.to_owned(), default_port));
        }
        let Some(port_str) = tail.strip_prefix(':') else {
            return Err(HttpErrorCode::HttpProtocolError);
        };
        let port: u16 = port_str
            .parse()
            .map_err(|_| HttpErrorCode::HttpProtocolError)?;
        if port == 0 {
            return Err(HttpErrorCode::HttpProtocolError);
        }
        return Ok((host.to_owned(), port));
    }
    if let Some((host, port_str)) = auth.rsplit_once(':') {
        if host.is_empty() || host.contains(':') {
            return Err(HttpErrorCode::HttpProtocolError);
        }
        let port: u16 = port_str
            .parse()
            .map_err(|_| HttpErrorCode::HttpProtocolError)?;
        if port == 0 {
            return Err(HttpErrorCode::HttpProtocolError);
        }
        Ok((host.to_owned(), port))
    } else {
        Ok((auth.to_owned(), default_port))
    }
}

#[derive(Clone, Debug)]
struct P3HttpFields {
    entries: Vec<(String, Vec<u8>)>,
    immutable: bool,
    max_headers: usize,
    max_header_bytes: usize,
}

impl P3HttpFields {
    fn new(max_headers: usize, max_header_bytes: usize) -> Self {
        Self {
            entries: Vec::new(),
            immutable: false,
            max_headers,
            max_header_bytes,
        }
    }

    fn total_bytes(&self) -> usize {
        self.entries
            .iter()
            .map(|(k, v)| k.len() + v.len() + 4)
            .sum()
    }

    fn validate_and_push(
        &mut self,
        name: &str,
        value: Vec<u8>,
    ) -> std::result::Result<(), ComponentVal> {
        if self.immutable {
            return Err(header_err_immutable());
        }
        if !is_valid_http_header_name(name) || !is_valid_http_header_value(&value) {
            return Err(header_err_invalid());
        }
        let lower = name.to_ascii_lowercase();
        let added = lower.len() + value.len() + 4;
        if self.entries.len() >= self.max_headers
            || self.total_bytes() + added > self.max_header_bytes
        {
            return Err(header_err_size());
        }
        self.entries.push((lower, value));
        Ok(())
    }
}

#[derive(Clone, Debug, Default)]
struct P3HttpRequestOptions {
    connect_timeout_ns: Option<u64>,
    first_byte_timeout_ns: Option<u64>,
    between_bytes_timeout_ns: Option<u64>,
}

struct P3HttpRequest {
    method: String,
    scheme: Option<String>,
    authority: Option<String>,
    path_with_query: Option<String>,
    headers: Vec<(String, Vec<u8>)>,
    contents: Option<u32>,
    trailers: Option<u32>,
    done_w: Option<u32>,
    options: P3HttpRequestOptions,
    async_state: Option<Weak<Mutex<AsyncStateTable>>>,
}

impl Drop for P3HttpRequest {
    fn drop(&mut self) {
        if let Some(table) = self.async_state.as_ref().and_then(Weak::upgrade)
            && let Ok(mut guard) = table.lock()
        {
            if let Some(s) = self.contents.take() {
                let _ = guard.stream_drop_readable(s);
            }
            if let Some(t) = self.trailers.take() {
                let _ = guard.future_drop_readable(t);
            }
            if let Some(dw) = self.done_w.take() {
                let _ = guard.future_write(dw, Some(ComponentVal::ok(None)));
                let _ = guard.future_drop_writable(dw);
            }
        }
    }
}

struct P3HttpResponse {
    status: u16,
    headers: Vec<(String, Vec<u8>)>,
    body_bytes: Option<Vec<u8>>,
    body_stream: Option<u32>,
    trailers_data: Option<Vec<(String, Vec<u8>)>>,
    trailers_future: Option<u32>,
    done_w: Option<u32>,
    async_state: Option<Weak<Mutex<AsyncStateTable>>>,
}

impl Drop for P3HttpResponse {
    fn drop(&mut self) {
        if let Some(table) = self.async_state.as_ref().and_then(Weak::upgrade)
            && let Ok(mut guard) = table.lock()
        {
            if let Some(s) = self.body_stream.take() {
                let _ = guard.stream_drop_readable(s);
            }
            if let Some(t) = self.trailers_future.take() {
                let _ = guard.future_drop_readable(t);
            }
            if let Some(dw) = self.done_w.take() {
                let _ = guard.future_write(dw, Some(ComponentVal::ok(None)));
                let _ = guard.future_drop_writable(dw);
            }
        }
    }
}

struct P3InflightGuard {
    active: Arc<AtomicUsize>,
}

impl Drop for P3InflightGuard {
    fn drop(&mut self) {
        self.active.fetch_sub(1, Ordering::AcqRel);
    }
}

fn try_acquire_inflight(active: &Arc<AtomicUsize>, max: usize) -> Option<P3InflightGuard> {
    loop {
        let cur = active.load(Ordering::Acquire);
        if cur >= max {
            return None;
        }
        if active
            .compare_exchange_weak(cur, cur + 1, Ordering::AcqRel, Ordering::Acquire)
            .is_ok()
        {
            return Some(P3InflightGuard {
                active: Arc::clone(active),
            });
        }
    }
}

/// Checks if a buffered plain HTTP/1.1 response is already complete so keep-alive peers do not
/// stall waiting for EOF.
fn http1_buffer_looks_complete(buf: &[u8], is_head: bool) -> bool {
    let Some(header_end) = buf.windows(4).position(|w| w == b"\r\n\r\n") else {
        return false;
    };
    let head = &buf[..header_end];
    let body = &buf[header_end + 4..];
    let Ok(head_str) = std::str::from_utf8(head) else {
        return false;
    };
    let mut lines = head_str.split("\r\n");
    let Some(status_line) = lines.next() else {
        return false;
    };
    let status: u16 = status_line
        .split_whitespace()
        .nth(1)
        .and_then(|s| s.parse().ok())
        .unwrap_or(0);
    if (100..200).contains(&status) {
        return false;
    }
    if is_head || status == 204 || status == 304 {
        return true;
    }
    let mut content_length: Option<usize> = None;
    let mut is_chunked = false;
    for line in lines {
        if let Some((k, v)) = line.split_once(':') {
            let k = k.trim();
            let v = v.trim();
            if k.eq_ignore_ascii_case("content-length") {
                if let Ok(n) = v.parse::<usize>() {
                    content_length = Some(n);
                }
            } else if k.eq_ignore_ascii_case("transfer-encoding")
                && v.to_ascii_lowercase().contains("chunked")
            {
                is_chunked = true;
            }
        }
    }
    if let Some(cl) = content_length {
        return body.len() >= cl;
    }
    if is_chunked {
        return body.ends_with(b"0\r\n\r\n") || body.windows(5).any(|w| w == b"\r\n0\r\n");
    }
    false
}

type HttpClientOutcome =
    std::result::Result<(HttpResponse, Option<Vec<(String, Vec<u8>)>>), HttpErrorCode>;
#[cfg(feature = "tls")]
type HttpClientOutcomeCell = Arc<Mutex<Option<HttpClientOutcome>>>;

/// Executes a plain HTTP/1.1 outbound request cooperatively on [`crate::AsyncComponentRuntime`]'s
/// [`OsReactor`] + [`TimerRegistration`].
#[allow(clippy::too_many_arguments)]
async fn execute_http1_plain_async(
    addrs: Vec<SocketAddr>,
    wire_req: Vec<u8>,
    is_head: bool,
    connect_timeout: Duration,
    io_timeout: Duration,
    max_headers: usize,
    max_header_bytes: usize,
    max_body_bytes: usize,
) -> HttpClientOutcome {
    let mut stream_opt = None;
    let mut last_err = HttpErrorCode::ConnectionRefused;
    for addr in addrs {
        match AsyncTcpConnectFuture::start(addr, connect_timeout).await {
            Ok(s) => {
                stream_opt = Some(s);
                break;
            }
            Err(NetErrorCode::Timeout) => last_err = HttpErrorCode::ConnectionTimeout,
            Err(NetErrorCode::ConnectionRefused) => last_err = HttpErrorCode::ConnectionRefused,
            Err(_) => last_err = HttpErrorCode::ConnectionTerminated,
        }
    }
    let stream = stream_opt.ok_or(last_err)?;
    let deadline = Instant::now() + io_timeout;

    AsyncTcpWriteAllFuture::new(&stream, &wire_req, Some(deadline))
        .await
        .map_err(|e| match e {
            NetErrorCode::Timeout => HttpErrorCode::ConnectionWriteTimeout,
            _ => HttpErrorCode::ConnectionTerminated,
        })?;

    let max_raw = max_header_bytes
        .saturating_add(max_body_bytes)
        .saturating_add(64 * 1024);
    let mut raw_resp = Vec::new();
    let mut tmp = [0u8; 8192];
    loop {
        if http1_buffer_looks_complete(&raw_resp, is_head) {
            break;
        }
        match AsyncTcpReadOnceFuture::new(&stream, &mut tmp, Some(deadline)).await {
            Ok(0) => break,
            Ok(n) => {
                if raw_resp.len().saturating_add(n) > max_raw {
                    return Err(HttpErrorCode::HttpResponseBodySize(Some(
                        max_body_bytes as u64,
                    )));
                }
                raw_resp.extend_from_slice(&tmp[..n]);
            }
            Err(e) if e.kind() == io::ErrorKind::TimedOut => {
                return Err(HttpErrorCode::ConnectionReadTimeout);
            }
            Err(_) => return Err(HttpErrorCode::ConnectionTerminated),
        }
    }

    parse_http1_response(
        Cursor::new(&raw_resp),
        is_head,
        max_headers,
        max_header_bytes,
        max_body_bytes,
    )
}

#[cfg(feature = "tls")]
async fn execute_http1_tls_async(
    host: String,
    addrs: Vec<SocketAddr>,
    wire_req: Vec<u8>,
    is_head: bool,
    connect_timeout: Duration,
    io_timeout: Duration,
    config: WasiP2Config,
) -> HttpClientOutcome {
    let done = Arc::new(AtomicBool::new(false));
    let result: HttpClientOutcomeCell = Arc::new(Mutex::new(None));
    let waker_slot: Arc<Mutex<Option<Waker>>> = Arc::new(Mutex::new(None));

    let d = Arc::clone(&done);
    let r = Arc::clone(&result);
    let w = Arc::clone(&waker_slot);
    thread::spawn(move || {
        let outcome = (|| {
            let mut roots = rustls::RootCertStore::empty();
            if config.tls_use_webpki_roots {
                roots.extend(webpki_roots::TLS_SERVER_ROOTS.iter().cloned());
            }
            for pem in &config.extra_tls_root_ca_pems {
                let mut cur = Cursor::new(pem.as_slice());
                let mut any = false;
                for cert in rustls_pemfile::certs(&mut cur) {
                    let der = cert.map_err(|_| HttpErrorCode::ConfigurationError)?;
                    roots
                        .add(der)
                        .map_err(|_| HttpErrorCode::ConfigurationError)?;
                    any = true;
                }
                if !any {
                    return Err(HttpErrorCode::ConfigurationError);
                }
            }
            #[allow(deprecated)]
            let provider = Arc::new(rustls::crypto::ring::default_provider());
            let mut tls_cfg = rustls::ClientConfig::builder_with_provider(provider)
                .with_safe_default_protocol_versions()
                .map_err(|_| HttpErrorCode::TlsProtocolError)?
                .with_root_certificates(roots)
                .with_no_client_auth();
            tls_cfg.alpn_protocols = vec![b"http/1.1".to_vec()];
            let server_name = rustls_pki_types::ServerName::try_from(host)
                .map_err(|_| HttpErrorCode::TlsProtocolError)?;

            let mut tcp_opt = None;
            let mut last_err = HttpErrorCode::ConnectionRefused;
            for addr in addrs {
                match TcpStream::connect_timeout(&addr, connect_timeout) {
                    Ok(s) => {
                        tcp_opt = Some(s);
                        break;
                    }
                    Err(e) if e.kind() == io::ErrorKind::TimedOut => {
                        last_err = HttpErrorCode::ConnectionTimeout;
                    }
                    Err(e) if e.kind() == io::ErrorKind::ConnectionRefused => {
                        last_err = HttpErrorCode::ConnectionRefused;
                    }
                    Err(_) => last_err = HttpErrorCode::ConnectionTerminated,
                }
            }
            let tcp = tcp_opt.ok_or(last_err)?;
            let _ = tcp.set_read_timeout(Some(io_timeout));
            let _ = tcp.set_write_timeout(Some(io_timeout));

            let conn = rustls::ClientConnection::new(Arc::new(tls_cfg), server_name)
                .map_err(|_| HttpErrorCode::TlsProtocolError)?;
            let mut tls = rustls::StreamOwned::new(conn, tcp);
            tls.write_all(&wire_req)
                .map_err(|_| HttpErrorCode::TlsProtocolError)?;
            tls.flush().map_err(|_| HttpErrorCode::TlsProtocolError)?;
            parse_http1_response(
                &mut tls,
                is_head,
                config.max_http_headers,
                config.max_http_header_bytes,
                config.max_http_body_bytes,
            )
        })();
        {
            let mut guard = r.lock().unwrap_or_else(|e| e.into_inner());
            *guard = Some(outcome);
            d.store(true, Ordering::Release);
        }
        if let Some(waker) = w.lock().unwrap_or_else(|e| e.into_inner()).take() {
            waker.wake();
        }
    });

    struct TlsWaitFuture {
        done: Arc<AtomicBool>,
        result: HttpClientOutcomeCell,
        waker_slot: Arc<Mutex<Option<Waker>>>,
    }

    impl Future for TlsWaitFuture {
        type Output = HttpClientOutcome;

        fn poll(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
            if self.done.load(Ordering::Acquire)
                && let Some(out) = self.result.lock().unwrap_or_else(|e| e.into_inner()).take()
            {
                return Poll::Ready(out);
            }
            *self.waker_slot.lock().unwrap_or_else(|e| e.into_inner()) = Some(cx.waker().clone());
            if self.done.load(Ordering::Acquire)
                && let Some(out) = self.result.lock().unwrap_or_else(|e| e.into_inner()).take()
            {
                return Poll::Ready(out);
            }
            Poll::Pending
        }
    }

    TlsWaitFuture {
        done,
        result,
        waker_slot,
    }
    .await
}

// -----------------------------------------------------------------------------
// Registration Entry Points
// -----------------------------------------------------------------------------

/// Registers all WASI Preview 3 (`0.3.0`) host interfaces on `linker` backed by the
/// [`WasiHostCtx`] stored in the [`wtime_aot_host::Store`] user data `T`, with default-deny
/// networking ([`WasiNetPolicy::DenyAll`]).
pub fn add_wasi_p3_to_linker<T: Send + 'static>(
    linker: &mut NativeComponentLinker<T>,
    get_ctx: impl Fn(&mut T) -> &mut WasiHostCtx + Send + Sync + 'static,
) -> Result<WasiP3Types> {
    add_wasi_p3_with_config_to_linker(linker, WasiP2Config::default(), get_ctx)
}

/// Registers all WASI Preview 3 (`0.3.0`) host interfaces on `linker` with explicit networking,
/// HTTP, TLS, and resource limit configuration ([`WasiP2Config`]).
#[allow(clippy::too_many_lines)]
pub fn add_wasi_p3_with_config_to_linker<T: Send + 'static>(
    linker: &mut NativeComponentLinker<T>,
    config: WasiP2Config,
    get_ctx: impl Fn(&mut T) -> &mut WasiHostCtx + Send + Sync + 'static,
) -> Result<WasiP3Types> {
    let get_ctx: GetWasiCtx<T> = Arc::new(get_ctx);
    let mut p1_linker = CoreLinker::new(linker.engine());
    let get_for_p1 = Arc::clone(&get_ctx);
    add_wasi_p1_to_linker(&mut p1_linker, move |data| (get_for_p1)(data))?;
    let factory = Arc::new(P3BridgeFactory::new(p1_linker, Arc::clone(&get_ctx)));
    let types = WasiP3Types::fresh();

    register_clocks(linker, &factory)?;
    register_random(linker, &factory)?;
    register_cli(linker, &factory)?;
    register_filesystem(linker, &factory, types)?;
    register_sockets(linker, &config, types)?;
    register_http(linker, &config, types)?;

    Ok(types)
}

/// Invokes a WASI Preview 3 (`0.3.0`) command component's exported `wasi:cli/run@0.3.0::run`
/// function asynchronously on a managed guest fiber and returns its exit code.
pub fn run_wasi_p3_command_async<'a, T: Send + 'static>(
    store: &'a mut Store<T>,
    instance: &'a NativeComponentInstance<T>,
    get_ctx: impl Fn(&mut T) -> &mut WasiHostCtx + 'a,
) -> ComponentCallAsync<'a, i32> {
    attach_wasi_p3_instance(instance);
    ComponentCallAsync::new(async move {
        let run_func = instance
            .get_instance(WASI_P3_CLI_RUN)
            .ok()
            .and_then(|bag| bag.get_func("run"))
            .or_else(|| instance.get_func("run").ok())
            .ok_or_else(|| {
                component_err(ComponentError::link(
                    "component does not export 'wasi:cli/run@0.3.0::run'",
                ))
            })?
            .clone();

        get_ctx(store.data_mut()).clear_exit_code();
        let res = run_func
            .call_async(&mut *store, instance.native_resources(), &[])
            .await;
        match res {
            Ok(Some(ComponentVal::Result(Ok(_)))) | Ok(None) => {
                Ok(get_ctx(store.data_mut()).exit_code().unwrap_or(0))
            }
            Ok(Some(ComponentVal::Result(Err(_)))) => {
                Ok(get_ctx(store.data_mut()).exit_code().unwrap_or(1))
            }
            Ok(_) => Err(component_err(ComponentError::canon(
                "unexpected return value from wasi:cli/run@0.3.0::run",
            ))),
            Err(err) => {
                if let Some(exit) = WasiExit::from_error(&err) {
                    Ok(exit.code)
                } else {
                    Err(err)
                }
            }
        }
    })
}

// -----------------------------------------------------------------------------
// 1. `wasi:clocks/{types,monotonic-clock,wall-clock}@0.3.0`
// -----------------------------------------------------------------------------

fn register_clocks<T: Send + 'static>(
    linker: &mut NativeComponentLinker<T>,
    factory: &Arc<P3BridgeFactory<T>>,
) -> Result<()> {
    {
        let inst = linker.instance(WASI_P3_CLOCKS_TYPES);
        inst.ty("duration", ComponentType::Val(ValType::U64))
            .ty("instant", ComponentType::Val(ValType::U64))
            .ty("datetime", ComponentType::Val(datetime_type()));
    }

    {
        let inst = linker.instance(WASI_P3_CLOCKS_MONOTONIC);
        inst.ty("instant", ComponentType::Val(ValType::U64))
            .ty("duration", ComponentType::Val(ValType::U64));

        let f = Arc::clone(factory);
        inst.func(
            "now",
            ComponentFuncType::new(vec![], Some(ValType::U64)),
            move |ctx, _args| {
                let (mut store, resources) = ctx.split();
                let handles = f.handles_for(&mut store, resources)?;
                let ns = handles.clock_time(&mut store, &f.get_ctx, ClockId::Monotonic)?;
                Ok(Some(ComponentVal::U64(ns)))
            },
        )?;

        let f = Arc::clone(factory);
        inst.func(
            "get-resolution",
            ComponentFuncType::new(vec![], Some(ValType::U64)),
            move |ctx, _args| {
                let (mut store, resources) = ctx.split();
                let handles = f.handles_for(&mut store, resources)?;
                let ns = handles.clock_res(&mut store, &f.get_ctx, ClockId::Monotonic)?;
                Ok(Some(ComponentVal::U64(ns)))
            },
        )?;

        inst.func_async(
            "wait-for",
            ComponentFuncType::new_async(vec![("how-long".into(), ValType::U64)], None),
            move |ctx, args| {
                Box::pin(async move {
                    let how_long = expect_u64(args.first(), "how-long")?;
                    if how_long > 0 {
                        let wait = Duration::from_nanos(how_long);
                        let deadline = Instant::now()
                            .checked_add(wait)
                            .unwrap_or_else(|| Instant::now() + Duration::from_secs(3600));
                        sleep_until(deadline).await;
                    }
                    Ok((ctx, None))
                })
            },
        )?;

        let f = Arc::clone(factory);
        inst.func_async(
            "wait-until",
            ComponentFuncType::new_async(vec![("when".into(), ValType::U64)], None),
            move |mut ctx, args| {
                let f = Arc::clone(&f);
                Box::pin(async move {
                    let when = expect_u64(args.first(), "when")?;
                    let now_ns = {
                        let (mut store, resources) = ctx.split();
                        let handles = f.handles_for(&mut store, resources)?;
                        handles.clock_time(&mut store, &f.get_ctx, ClockId::Monotonic)?
                    };
                    if when > now_ns {
                        let delta = Duration::from_nanos(when - now_ns);
                        let deadline = Instant::now()
                            .checked_add(delta)
                            .unwrap_or_else(|| Instant::now() + Duration::from_secs(3600));
                        sleep_until(deadline).await;
                    }
                    Ok((ctx, None))
                })
            },
        )?;
    }

    {
        let inst = linker.instance(WASI_P3_CLOCKS_WALL);
        inst.ty("datetime", ComponentType::Val(datetime_type()));

        let f = Arc::clone(factory);
        inst.func(
            "now",
            ComponentFuncType::new(vec![], Some(datetime_type())),
            move |ctx, _args| {
                let (mut store, resources) = ctx.split();
                let handles = f.handles_for(&mut store, resources)?;
                let ns = handles.clock_time(&mut store, &f.get_ctx, ClockId::Realtime)?;
                Ok(Some(ns_to_datetime_val(ns)))
            },
        )?;

        let f = Arc::clone(factory);
        inst.func(
            "get-resolution",
            ComponentFuncType::new(vec![], Some(datetime_type())),
            move |ctx, _args| {
                let (mut store, resources) = ctx.split();
                let handles = f.handles_for(&mut store, resources)?;
                let ns = handles.clock_res(&mut store, &f.get_ctx, ClockId::Realtime)?;
                Ok(Some(ns_to_datetime_val(ns)))
            },
        )?;
    }

    Ok(())
}

// -----------------------------------------------------------------------------
// 2. `wasi:random/{random,insecure,insecure-seed}@0.3.0`
// -----------------------------------------------------------------------------

fn register_random<T: Send + 'static>(
    linker: &mut NativeComponentLinker<T>,
    factory: &Arc<P3BridgeFactory<T>>,
) -> Result<()> {
    {
        let inst = linker.instance(WASI_P3_RANDOM);
        let f = Arc::clone(factory);
        inst.func(
            "get-random-bytes",
            ComponentFuncType::new(
                vec![("len".into(), ValType::U64)],
                Some(ValType::list(ValType::U8)),
            ),
            move |ctx, args| {
                let len = expect_u64(args.first(), "len")?;
                let len_usize = usize::try_from(len).map_err(|_| {
                    component_err(ComponentError::limit("random byte length overflow"))
                })?;
                let (mut store, resources) = ctx.split();
                let handles = f.handles_for(&mut store, resources)?;
                let bytes = handles.random_bytes(&mut store, &f.get_ctx, len_usize)?;
                Ok(Some(ComponentVal::bytes(&bytes)))
            },
        )?;

        let f = Arc::clone(factory);
        inst.func(
            "get-random-u64",
            ComponentFuncType::new(vec![], Some(ValType::U64)),
            move |ctx, _args| {
                let (mut store, resources) = ctx.split();
                let handles = f.handles_for(&mut store, resources)?;
                let bytes = handles.random_bytes(&mut store, &f.get_ctx, 8)?;
                let val = u64::from_le_bytes(bytes.try_into().unwrap_or([0; 8]));
                Ok(Some(ComponentVal::U64(val)))
            },
        )?;
    }

    {
        let inst = linker.instance(WASI_P3_RANDOM_INSECURE);
        let f = Arc::clone(factory);
        inst.func(
            "get-insecure-random-bytes",
            ComponentFuncType::new(
                vec![("len".into(), ValType::U64)],
                Some(ValType::list(ValType::U8)),
            ),
            move |ctx, args| {
                let len = expect_u64(args.first(), "len")?;
                let len_usize = usize::try_from(len).map_err(|_| {
                    component_err(ComponentError::limit("random byte length overflow"))
                })?;
                if len_usize > MAX_RANDOM_BYTES {
                    return Err(component_err(ComponentError::limit(format!(
                        "random byte request {len_usize} exceeds maximum {MAX_RANDOM_BYTES}"
                    ))));
                }
                let (mut store, resources) = ctx.split();
                let (_, state) = ensure_insecure_seed(&f, &mut store, resources)?;
                let mut out = Vec::with_capacity(len_usize);
                while out.len() < len_usize {
                    let word = splitmix64_next(&state.prng_state).to_le_bytes();
                    let take = (len_usize - out.len()).min(8);
                    out.extend_from_slice(&word[..take]);
                }
                Ok(Some(ComponentVal::bytes(&out)))
            },
        )?;

        let f = Arc::clone(factory);
        inst.func(
            "get-insecure-random-u64",
            ComponentFuncType::new(vec![], Some(ValType::U64)),
            move |ctx, _args| {
                let (mut store, resources) = ctx.split();
                let (_, state) = ensure_insecure_seed(&f, &mut store, resources)?;
                Ok(Some(ComponentVal::U64(splitmix64_next(&state.prng_state))))
            },
        )?;
    }

    {
        let inst = linker.instance(WASI_P3_RANDOM_INSECURE_SEED);
        let f = Arc::clone(factory);
        inst.func(
            "get-insecure-seed",
            ComponentFuncType::new(
                vec![],
                Some(ValType::Tuple(vec![ValType::U64, ValType::U64])),
            ),
            move |ctx, _args| {
                let (mut store, resources) = ctx.split();
                let ((a, b), _) = ensure_insecure_seed(&f, &mut store, resources)?;
                Ok(Some(ComponentVal::Tuple(vec![
                    ComponentVal::U64(a),
                    ComponentVal::U64(b),
                ])))
            },
        )?;
    }

    Ok(())
}

// -----------------------------------------------------------------------------
// 3. `wasi:cli/{types,environment,exit,stdin,stdout,stderr}@0.3.0`
// -----------------------------------------------------------------------------

fn register_cli<T: Send + 'static>(
    linker: &mut NativeComponentLinker<T>,
    factory: &Arc<P3BridgeFactory<T>>,
) -> Result<()> {
    {
        let inst = linker.instance(WASI_P3_CLI_TYPES);
        inst.ty("error-code", ComponentType::Val(cli_error_code_type()));
    }

    {
        let inst = linker.instance(WASI_P3_CLI_ENVIRONMENT);
        let f = Arc::clone(factory);
        inst.func(
            "get-environment",
            ComponentFuncType::new(
                vec![],
                Some(ValType::list(ValType::Tuple(vec![
                    ValType::String,
                    ValType::String,
                ]))),
            ),
            move |ctx, _args| {
                let (mut store, resources) = ctx.split();
                let handles = f.handles_for(&mut store, resources)?;
                let pairs = handles.get_env(&mut store, &f.get_ctx)?;
                Ok(Some(ComponentVal::List(
                    pairs
                        .into_iter()
                        .map(|(k, v)| {
                            ComponentVal::Tuple(vec![
                                ComponentVal::String(k),
                                ComponentVal::String(v),
                            ])
                        })
                        .collect(),
                )))
            },
        )?;

        let f = Arc::clone(factory);
        inst.func(
            "get-arguments",
            ComponentFuncType::new(vec![], Some(ValType::list(ValType::String))),
            move |ctx, _args| {
                let (mut store, resources) = ctx.split();
                let handles = f.handles_for(&mut store, resources)?;
                let args = handles.get_args(&mut store, &f.get_ctx)?;
                Ok(Some(ComponentVal::List(
                    args.into_iter().map(ComponentVal::String).collect(),
                )))
            },
        )?;

        inst.func(
            "get-initial-cwd",
            ComponentFuncType::new(vec![], Some(ValType::option(ValType::String))),
            move |_ctx, _args| Ok(Some(ComponentVal::none())),
        )?;
    }

    {
        let inst = linker.instance(WASI_P3_CLI_EXIT);
        let f = Arc::clone(factory);
        inst.func(
            "exit",
            ComponentFuncType::new(vec![("status".into(), ValType::result(None, None))], None),
            move |ctx, args| {
                let code = match args.first() {
                    Some(ComponentVal::Result(Ok(_))) => 0,
                    Some(ComponentVal::Result(Err(_))) => 1,
                    _ => {
                        return Err(component_err(ComponentError::canon(
                            "expected result argument for wasi:cli/exit::exit",
                        )));
                    }
                };
                let (mut store, resources) = ctx.split();
                let handles = f.handles_for(&mut store, resources)?;
                handles.proc_exit(&mut store, &f.get_ctx, code)?;
                Ok(None)
            },
        )?;

        let f = Arc::clone(factory);
        inst.func(
            "exit-with-code",
            ComponentFuncType::new(vec![("status-code".into(), ValType::U8)], None),
            move |ctx, args| {
                let code = expect_u8(args.first(), "status-code")? as i32;
                let (mut store, resources) = ctx.split();
                let handles = f.handles_for(&mut store, resources)?;
                handles.proc_exit(&mut store, &f.get_ctx, code)?;
                Ok(None)
            },
        )?;
    }

    // `wasi:cli/stdin@0.3.0::read-via-stream`
    {
        let inst = linker.instance(WASI_P3_CLI_STDIN);
        inst.ty("error-code", ComponentType::Val(cli_error_code_type()));
        let f = Arc::clone(factory);
        let res_ty = ValType::result(None, Some(cli_error_code_type()));
        inst.func(
            "read-via-stream",
            ComponentFuncType::new(
                vec![],
                Some(ValType::Tuple(vec![
                    ValType::stream(Some(ValType::U8)),
                    ValType::future(Some(res_ty.clone())),
                ])),
            ),
            move |ctx, _args| {
                let (mut store, resources) = ctx.split();
                let async_state = require_async_state(resources)?;
                let handles = f.handles_for(&mut store, resources)?;

                let mut data = Vec::new();
                let mut completion = ComponentVal::ok(None);
                loop {
                    if data.len() >= MAX_STREAM_DRAIN_BYTES {
                        break;
                    }
                    let want = IO_CHUNK_BYTES.min(MAX_STREAM_DRAIN_BYTES - data.len());
                    match handles.fd_read(&mut store, &f.get_ctx, 0, want) {
                        Ok(chunk) if chunk.is_empty() => break,
                        Ok(chunk) => data.extend_from_slice(&chunk),
                        Err(e) => {
                            completion = ComponentVal::err(Some(errno_to_cli_error_val(e)));
                            break;
                        }
                    }
                }

                let (sr, fr) = create_populated_byte_stream_and_future(
                    &async_state,
                    res_ty.clone(),
                    data,
                    completion,
                )?;
                Ok(Some(ComponentVal::Tuple(vec![
                    ComponentVal::Stream(sr),
                    ComponentVal::Future(fr),
                ])))
            },
        )?;
    }

    // `wasi:cli/stdout@0.3.0::write-via-stream` and `wasi:cli/stderr@0.3.0::write-via-stream`
    for &(iface_name, fd) in &[(WASI_P3_CLI_STDOUT, 1u32), (WASI_P3_CLI_STDERR, 2u32)] {
        let inst = linker.instance(iface_name);
        inst.ty("error-code", ComponentType::Val(cli_error_code_type()));
        let f = Arc::clone(factory);
        inst.func_async(
            "write-via-stream",
            ComponentFuncType::new_async(
                vec![("data".into(), ValType::stream(Some(ValType::U8)))],
                Some(ValType::result(None, Some(cli_error_code_type()))),
            ),
            move |mut ctx, args| {
                let f = Arc::clone(&f);
                Box::pin(async move {
                    let readable = expect_stream(args.first(), "data")?;
                    let async_state = require_async_state(ctx.resources())?;
                    let mut reader = HostStreamReaderGuard::new(async_state, readable);
                    let mut total = 0usize;
                    while let Some(chunk) =
                        read_next_byte_chunk_async(&mut reader, STREAM_CHUNK_ITEMS).await?
                    {
                        total = total.saturating_add(chunk.len());
                        if total > MAX_STREAM_DRAIN_BYTES {
                            reader.finish();
                            return Ok((
                                ctx,
                                Some(ComponentVal::err(Some(errno_to_cli_error_val(Errno::Io)))),
                            ));
                        }
                        let (mut store, resources) = ctx.split();
                        let handles = f.handles_for(&mut store, resources)?;
                        if let Err(e) = handles.fd_write(&mut store, &f.get_ctx, fd, &chunk) {
                            reader.finish();
                            return Ok((
                                ctx,
                                Some(ComponentVal::err(Some(errno_to_cli_error_val(e)))),
                            ));
                        }
                    }
                    reader.finish();
                    Ok((ctx, Some(ComponentVal::ok(None))))
                })
            },
        )?;
    }

    Ok(())
}

// -----------------------------------------------------------------------------
// 4. `wasi:filesystem/{types,preopens}@0.3.0`
// -----------------------------------------------------------------------------

fn get_descriptor_shared(
    ctx: &NativeHostCallContext<'_, impl Sized>,
    handle: ResourceHandle,
) -> Result<Arc<P3SharedFd>> {
    ctx.with_resources(|table| {
        let d = table.get_host_payload::<P3Descriptor>(handle)?;
        Ok(Arc::clone(&d.shared))
    })
}

fn get_descriptor_shared_async<T>(
    ctx: &crate::NativeAsyncHostCallContext<'_, T>,
    handle: ResourceHandle,
) -> Result<Arc<P3SharedFd>> {
    ctx.with_resources(|table| {
        let d = table.get_host_payload::<P3Descriptor>(handle)?;
        Ok(Arc::clone(&d.shared))
    })
}

#[allow(clippy::too_many_lines)]
fn register_filesystem<T: Send + 'static>(
    linker: &mut NativeComponentLinker<T>,
    factory: &Arc<P3BridgeFactory<T>>,
    types: WasiP3Types,
) -> Result<()> {
    let get_for_dtor = Arc::clone(&factory.get_ctx);
    let descriptor_dtor = NativeResourceDestructor::host_with_store(move |store, _rep, payload| {
        if let Some(boxed) = payload
            && let Ok(desc) = boxed.downcast::<P3Descriptor>()
        {
            desc.shared.release(store, &get_for_dtor);
        }
        Ok(())
    });

    let err_ty = fs_error_code_enum();
    let res_void_err = ValType::result(None, Some(err_ty.clone()));
    let dir_entry_ty = directory_entry_type();

    {
        let inst = linker.instance(WASI_P3_FILESYSTEM_TYPES);
        inst.resource("descriptor", types.descriptor, descriptor_dtor)?;
        inst.ty("filesize", ComponentType::Val(ValType::U64))
            .ty(
                "descriptor-type",
                ComponentType::Val(descriptor_type_enum()),
            )
            .ty(
                "descriptor-flags",
                ComponentType::Val(descriptor_flags_type()),
            )
            .ty("path-flags", ComponentType::Val(path_flags_type()))
            .ty("open-flags", ComponentType::Val(open_flags_type()))
            .ty("error-code", ComponentType::Val(err_ty.clone()))
            .ty(
                "descriptor-stat",
                ComponentType::Val(descriptor_stat_type()),
            )
            .ty("directory-entry", ComponentType::Val(dir_entry_ty.clone()));

        // `[method]descriptor.read-via-stream`
        let f = Arc::clone(factory);
        let fut_res_ty = res_void_err.clone();
        inst.func(
            "[method]descriptor.read-via-stream",
            ComponentFuncType::new(
                vec![
                    ("self".into(), ValType::Borrow(types.descriptor)),
                    ("offset".into(), ValType::U64),
                ],
                Some(ValType::Tuple(vec![
                    ValType::stream(Some(ValType::U8)),
                    ValType::future(Some(fut_res_ty.clone())),
                ])),
            ),
            move |ctx, args| {
                let handle = expect_borrow_handle(args.first(), types.descriptor, "descriptor")?;
                let offset = expect_u64(args.get(1), "offset")?;
                let shared = get_descriptor_shared(ctx, handle)?;
                let (mut store, resources) = ctx.split();
                let async_state = require_async_state(resources)?;
                let handles = f.handles_for(&mut store, resources)?;

                let mut data = Vec::new();
                let mut cur_off = offset;
                let mut completion = ComponentVal::ok(None);
                loop {
                    if data.len() >= MAX_STREAM_DRAIN_BYTES {
                        break;
                    }
                    let want = IO_CHUNK_BYTES.min(MAX_STREAM_DRAIN_BYTES - data.len());
                    match handles.fd_pread(&mut store, &f.get_ctx, shared.fd, cur_off, want) {
                        Ok(chunk) if chunk.is_empty() => break,
                        Ok(chunk) => {
                            cur_off = cur_off.saturating_add(chunk.len() as u64);
                            data.extend_from_slice(&chunk);
                        }
                        Err(e) => {
                            completion = ComponentVal::err(Some(errno_to_fs_error_val(e)));
                            break;
                        }
                    }
                }
                let (sr, fr) = create_populated_byte_stream_and_future(
                    &async_state,
                    fut_res_ty.clone(),
                    data,
                    completion,
                )?;
                Ok(Some(ComponentVal::Tuple(vec![
                    ComponentVal::Stream(sr),
                    ComponentVal::Future(fr),
                ])))
            },
        )?;

        // `[method]descriptor.write-via-stream`
        let f = Arc::clone(factory);
        inst.func_async(
            "[method]descriptor.write-via-stream",
            ComponentFuncType::new_async(
                vec![
                    ("self".into(), ValType::Borrow(types.descriptor)),
                    ("data".into(), ValType::stream(Some(ValType::U8))),
                    ("offset".into(), ValType::U64),
                ],
                Some(res_void_err.clone()),
            ),
            move |mut ctx, args| {
                let f = Arc::clone(&f);
                Box::pin(async move {
                    let handle =
                        expect_borrow_handle(args.first(), types.descriptor, "descriptor")?;
                    let readable = expect_stream(args.get(1), "data")?;
                    let mut cur_off = expect_u64(args.get(2), "offset")?;
                    let shared = get_descriptor_shared_async(&ctx, handle)?;
                    let async_state = require_async_state(ctx.resources())?;

                    let mut reader = HostStreamReaderGuard::new(async_state, readable);
                    let mut total = 0usize;
                    while let Some(chunk) =
                        read_next_byte_chunk_async(&mut reader, STREAM_CHUNK_ITEMS).await?
                    {
                        total = total.saturating_add(chunk.len());
                        if total > MAX_STREAM_DRAIN_BYTES {
                            reader.finish();
                            return Ok((
                                ctx,
                                Some(ComponentVal::err(Some(errno_to_fs_error_val(Errno::FBig)))),
                            ));
                        }
                        let (mut store, resources) = ctx.split();
                        let handles = f.handles_for(&mut store, resources)?;
                        match handles.fd_pwrite(&mut store, &f.get_ctx, shared.fd, cur_off, &chunk)
                        {
                            Ok(n) => {
                                cur_off = cur_off.saturating_add(n as u64);
                            }
                            Err(e) => {
                                reader.finish();
                                return Ok((
                                    ctx,
                                    Some(ComponentVal::err(Some(errno_to_fs_error_val(e)))),
                                ));
                            }
                        }
                    }
                    reader.finish();
                    Ok((ctx, Some(ComponentVal::ok(None))))
                })
            },
        )?;

        // `[method]descriptor.append-via-stream`
        let f = Arc::clone(factory);
        inst.func_async(
            "[method]descriptor.append-via-stream",
            ComponentFuncType::new_async(
                vec![
                    ("self".into(), ValType::Borrow(types.descriptor)),
                    ("data".into(), ValType::stream(Some(ValType::U8))),
                ],
                Some(res_void_err.clone()),
            ),
            move |mut ctx, args| {
                let f = Arc::clone(&f);
                Box::pin(async move {
                    let handle =
                        expect_borrow_handle(args.first(), types.descriptor, "descriptor")?;
                    let readable = expect_stream(args.get(1), "data")?;
                    let shared = get_descriptor_shared_async(&ctx, handle)?;
                    let async_state = require_async_state(ctx.resources())?;

                    // Ensure O_APPEND flag is set atomically before writing.
                    {
                        let (mut store, resources) = ctx.split();
                        let handles = f.handles_for(&mut store, resources)?;
                        if let Ok(st) = handles.fd_fdstat_get(&mut store, &f.get_ctx, shared.fd)
                            && (st.flags & fdflags::APPEND) == 0
                        {
                            let _ = handles.fd_fdstat_set_flags(
                                &mut store,
                                &f.get_ctx,
                                shared.fd,
                                st.flags | fdflags::APPEND,
                            );
                        }
                    }

                    let mut reader = HostStreamReaderGuard::new(async_state, readable);
                    let mut total = 0usize;
                    while let Some(chunk) =
                        read_next_byte_chunk_async(&mut reader, STREAM_CHUNK_ITEMS).await?
                    {
                        total = total.saturating_add(chunk.len());
                        if total > MAX_STREAM_DRAIN_BYTES {
                            reader.finish();
                            return Ok((
                                ctx,
                                Some(ComponentVal::err(Some(errno_to_fs_error_val(Errno::FBig)))),
                            ));
                        }
                        let (mut store, resources) = ctx.split();
                        let handles = f.handles_for(&mut store, resources)?;
                        if let Err(e) = handles.fd_write(&mut store, &f.get_ctx, shared.fd, &chunk)
                        {
                            reader.finish();
                            return Ok((
                                ctx,
                                Some(ComponentVal::err(Some(errno_to_fs_error_val(e)))),
                            ));
                        }
                    }
                    reader.finish();
                    Ok((ctx, Some(ComponentVal::ok(None))))
                })
            },
        )?;

        // `[method]descriptor.read-directory`
        let f = Arc::clone(factory);
        let dir_fut_ty = res_void_err.clone();
        let dir_elem_ty = dir_entry_ty.clone();
        inst.func(
            "[method]descriptor.read-directory",
            ComponentFuncType::new(
                vec![("self".into(), ValType::Borrow(types.descriptor))],
                Some(ValType::Tuple(vec![
                    ValType::stream(Some(dir_elem_ty.clone())),
                    ValType::future(Some(dir_fut_ty.clone())),
                ])),
            ),
            move |ctx, args| {
                let handle = expect_borrow_handle(args.first(), types.descriptor, "descriptor")?;
                let shared = get_descriptor_shared(ctx, handle)?;
                let (mut store, resources) = ctx.split();
                let async_state = require_async_state(resources)?;

                let cursor_res: std::result::Result<DirReadCursor, Errno> =
                    (f.get_ctx)(store.data_mut()).open_dir_cursor(shared.fd);
                let mut entries = Vec::new();
                let mut completion = ComponentVal::ok(None);
                match cursor_res {
                    Ok(cursor) => loop {
                        match cursor.read_batch(DIR_READDIR_MAX_ENTRIES, DIR_READDIR_CHUNK_BYTES) {
                            Ok((batch, eof)) => {
                                for entry in batch {
                                    entries.push(ComponentVal::Record(vec![
                                        ("type".into(), p1_filetype_to_val(entry.filetype as u8)),
                                        ("name".into(), ComponentVal::String(entry.name)),
                                    ]));
                                }
                                if eof || entries.len() >= 16_384 {
                                    break;
                                }
                            }
                            Err(e) => {
                                completion = ComponentVal::err(Some(errno_to_fs_error_val(e)));
                                break;
                            }
                        }
                    },
                    Err(e) => {
                        completion = ComponentVal::err(Some(errno_to_fs_error_val(e)));
                    }
                }

                let (sr, fr) = create_populated_stream_and_future(
                    &async_state,
                    dir_elem_ty.clone(),
                    dir_fut_ty.clone(),
                    entries,
                    completion,
                )?;
                Ok(Some(ComponentVal::Tuple(vec![
                    ComponentVal::Stream(sr),
                    ComponentVal::Future(fr),
                ])))
            },
        )?;

        // `[method]descriptor.open-at`
        let f = Arc::clone(factory);
        inst.func_async(
            "[method]descriptor.open-at",
            ComponentFuncType::new_async(
                vec![
                    ("self".into(), ValType::Borrow(types.descriptor)),
                    ("path-flags".into(), path_flags_type()),
                    ("path".into(), ValType::String),
                    ("open-flags".into(), open_flags_type()),
                    ("flags".into(), descriptor_flags_type()),
                ],
                Some(ValType::result(
                    Some(ValType::Own(types.descriptor)),
                    Some(err_ty.clone()),
                )),
            ),
            move |mut ctx, args| {
                let f = Arc::clone(&f);
                Box::pin(async move {
                    let handle =
                        expect_borrow_handle(args.first(), types.descriptor, "descriptor")?;
                    let pflags = flags_word(args.get(1))?;
                    let path = expect_string(args.get(2), "path")?.to_owned();
                    let oflags = flags_word(args.get(3))?;
                    let dflags = flags_word(args.get(4))?;
                    let shared = get_descriptor_shared_async(&ctx, handle)?;

                    let dirflags = if (pflags & 1) != 0 {
                        lookupflags::SYMLINK_FOLLOW
                    } else {
                        0
                    };
                    let mut p1_rights: u64 = rights::FD_FILESTAT_GET
                        | rights::FD_FDSTAT_SET_FLAGS
                        | rights::FD_SYNC
                        | rights::FD_DATASYNC
                        | rights::FD_READDIR
                        | rights::PATH_OPEN
                        | rights::PATH_FILESTAT_GET;
                    if (dflags & 1) != 0 {
                        p1_rights |= rights::FD_READ | rights::FD_SEEK | rights::FD_TELL;
                    }
                    if (dflags & 2) != 0 {
                        p1_rights |= rights::FD_WRITE
                            | rights::FD_SEEK
                            | rights::FD_TELL
                            | rights::FD_FILESTAT_SET_SIZE
                            | rights::FD_FILESTAT_SET_TIMES;
                    }
                    if (dflags & 32) != 0 {
                        p1_rights |= rights::PATH_CREATE_DIRECTORY
                            | rights::PATH_CREATE_FILE
                            | rights::PATH_REMOVE_DIRECTORY
                            | rights::PATH_UNLINK_FILE
                            | rights::PATH_RENAME_SOURCE
                            | rights::PATH_RENAME_TARGET
                            | rights::PATH_LINK_SOURCE
                            | rights::PATH_LINK_TARGET
                            | rights::PATH_SYMLINK;
                    }
                    let mut p1_fdflags: u32 = 0;
                    if (dflags & 4) != 0 {
                        p1_fdflags |= u32::from(fdflags::SYNC);
                    }
                    if (dflags & 8) != 0 {
                        p1_fdflags |= u32::from(fdflags::DSYNC);
                    }
                    if (dflags & 16) != 0 {
                        p1_fdflags |= u32::from(fdflags::RSYNC);
                    }

                    let (mut store, resources) = ctx.split();
                    let handles = f.handles_for(&mut store, resources)?;
                    let fd = match handles.path_open(
                        &mut store, &f.get_ctx, shared.fd, dirflags, &path, oflags, p1_rights,
                        p1_rights, p1_fdflags,
                    ) {
                        Ok(fd) => fd,
                        Err(e) => {
                            return Ok((
                                ctx,
                                Some(ComponentVal::err(Some(errno_to_fs_error_val(e)))),
                            ));
                        }
                    };
                    let mut guard = P3OwnedFdGuard::new(handles, &f.get_ctx, store, fd);
                    let child_shared = P3SharedFd::new(fd, false, handles.fd_close, handles.mem);
                    let child_handle = {
                        let mut rguard = resources.lock().map_err(|_| {
                            component_err(ComponentError::resource("resource table lock poisoned"))
                        })?;
                        rguard
                            .new_host_own(
                                types.descriptor,
                                P3Descriptor {
                                    shared: child_shared,
                                },
                            )
                            .map_err(component_err)?
                    };
                    guard.disarm();
                    drop(guard);
                    Ok((
                        ctx,
                        Some(ComponentVal::ok(Some(ComponentVal::Own(child_handle)))),
                    ))
                })
            },
        )?;

        // `[method]descriptor.stat`
        let f = Arc::clone(factory);
        inst.func_async(
            "[method]descriptor.stat",
            ComponentFuncType::new_async(
                vec![("self".into(), ValType::Borrow(types.descriptor))],
                Some(ValType::result(
                    Some(descriptor_stat_type()),
                    Some(err_ty.clone()),
                )),
            ),
            move |mut ctx, args| {
                let f = Arc::clone(&f);
                Box::pin(async move {
                    let handle =
                        expect_borrow_handle(args.first(), types.descriptor, "descriptor")?;
                    let shared = get_descriptor_shared_async(&ctx, handle)?;
                    let (mut store, resources) = ctx.split();
                    let handles = f.handles_for(&mut store, resources)?;
                    let out = match handles.fd_filestat_get(&mut store, &f.get_ctx, shared.fd) {
                        Ok(info) => ComponentVal::ok(Some(filestat_to_val(info))),
                        Err(e) => ComponentVal::err(Some(errno_to_fs_error_val(e))),
                    };
                    Ok((ctx, Some(out)))
                })
            },
        )?;

        // `[method]descriptor.stat-at`
        let f = Arc::clone(factory);
        inst.func_async(
            "[method]descriptor.stat-at",
            ComponentFuncType::new_async(
                vec![
                    ("self".into(), ValType::Borrow(types.descriptor)),
                    ("path-flags".into(), path_flags_type()),
                    ("path".into(), ValType::String),
                ],
                Some(ValType::result(
                    Some(descriptor_stat_type()),
                    Some(err_ty.clone()),
                )),
            ),
            move |mut ctx, args| {
                let f = Arc::clone(&f);
                Box::pin(async move {
                    let handle =
                        expect_borrow_handle(args.first(), types.descriptor, "descriptor")?;
                    let pflags = flags_word(args.get(1))?;
                    let path = expect_string(args.get(2), "path")?.to_owned();
                    let shared = get_descriptor_shared_async(&ctx, handle)?;
                    let lookup = if (pflags & 1) != 0 {
                        lookupflags::SYMLINK_FOLLOW
                    } else {
                        0
                    };
                    let (mut store, resources) = ctx.split();
                    let handles = f.handles_for(&mut store, resources)?;
                    let out = match handles
                        .path_filestat_get(&mut store, &f.get_ctx, shared.fd, lookup, &path)
                    {
                        Ok(info) => ComponentVal::ok(Some(filestat_to_val(info))),
                        Err(e) => ComponentVal::err(Some(errno_to_fs_error_val(e))),
                    };
                    Ok((ctx, Some(out)))
                })
            },
        )?;

        // `[method]descriptor.get-type`
        let f = Arc::clone(factory);
        inst.func_async(
            "[method]descriptor.get-type",
            ComponentFuncType::new_async(
                vec![("self".into(), ValType::Borrow(types.descriptor))],
                Some(ValType::result(
                    Some(descriptor_type_enum()),
                    Some(err_ty.clone()),
                )),
            ),
            move |mut ctx, args| {
                let f = Arc::clone(&f);
                Box::pin(async move {
                    let handle =
                        expect_borrow_handle(args.first(), types.descriptor, "descriptor")?;
                    let shared = get_descriptor_shared_async(&ctx, handle)?;
                    let (mut store, resources) = ctx.split();
                    let handles = f.handles_for(&mut store, resources)?;
                    let out = match handles.fd_fdstat_get(&mut store, &f.get_ctx, shared.fd) {
                        Ok(st) => ComponentVal::ok(Some(p1_filetype_to_val(st.filetype))),
                        Err(e) => ComponentVal::err(Some(errno_to_fs_error_val(e))),
                    };
                    Ok((ctx, Some(out)))
                })
            },
        )?;

        // `[method]descriptor.get-flags`
        let f = Arc::clone(factory);
        inst.func_async(
            "[method]descriptor.get-flags",
            ComponentFuncType::new_async(
                vec![("self".into(), ValType::Borrow(types.descriptor))],
                Some(ValType::result(
                    Some(descriptor_flags_type()),
                    Some(err_ty.clone()),
                )),
            ),
            move |mut ctx, args| {
                let f = Arc::clone(&f);
                Box::pin(async move {
                    let handle =
                        expect_borrow_handle(args.first(), types.descriptor, "descriptor")?;
                    let shared = get_descriptor_shared_async(&ctx, handle)?;
                    let (mut store, resources) = ctx.split();
                    let handles = f.handles_for(&mut store, resources)?;
                    let out = match handles.fd_fdstat_get(&mut store, &f.get_ctx, shared.fd) {
                        Ok(st) => {
                            let mut bits = 0u32;
                            if (st.rights_base & rights::FD_READ) != 0 {
                                bits |= 1;
                            }
                            if (st.rights_base & rights::FD_WRITE) != 0 {
                                bits |= 2;
                            }
                            if (st.flags & fdflags::SYNC) != 0 {
                                bits |= 4;
                            }
                            if (st.flags & fdflags::DSYNC) != 0 {
                                bits |= 8;
                            }
                            if (st.flags & fdflags::RSYNC) != 0 {
                                bits |= 16;
                            }
                            if (st.rights_base
                                & (rights::PATH_CREATE_FILE
                                    | rights::PATH_CREATE_DIRECTORY
                                    | rights::PATH_UNLINK_FILE))
                                != 0
                            {
                                bits |= 32;
                            }
                            ComponentVal::ok(Some(ComponentVal::flags_u32(bits)))
                        }
                        Err(e) => ComponentVal::err(Some(errno_to_fs_error_val(e))),
                    };
                    Ok((ctx, Some(out)))
                })
            },
        )?;

        // `[method]descriptor.create-directory-at`
        let f = Arc::clone(factory);
        inst.func_async(
            "[method]descriptor.create-directory-at",
            ComponentFuncType::new_async(
                vec![
                    ("self".into(), ValType::Borrow(types.descriptor)),
                    ("path".into(), ValType::String),
                ],
                Some(res_void_err.clone()),
            ),
            move |mut ctx, args| {
                let f = Arc::clone(&f);
                Box::pin(async move {
                    let handle =
                        expect_borrow_handle(args.first(), types.descriptor, "descriptor")?;
                    let path = expect_string(args.get(1), "path")?.to_owned();
                    let shared = get_descriptor_shared_async(&ctx, handle)?;
                    let (mut store, resources) = ctx.split();
                    let handles = f.handles_for(&mut store, resources)?;
                    let out = match handles
                        .path_create_directory(&mut store, &f.get_ctx, shared.fd, &path)
                    {
                        Ok(()) => ComponentVal::ok(None),
                        Err(e) => ComponentVal::err(Some(errno_to_fs_error_val(e))),
                    };
                    Ok((ctx, Some(out)))
                })
            },
        )?;

        // `[method]descriptor.unlink-file-at`
        let f = Arc::clone(factory);
        inst.func_async(
            "[method]descriptor.unlink-file-at",
            ComponentFuncType::new_async(
                vec![
                    ("self".into(), ValType::Borrow(types.descriptor)),
                    ("path".into(), ValType::String),
                ],
                Some(res_void_err.clone()),
            ),
            move |mut ctx, args| {
                let f = Arc::clone(&f);
                Box::pin(async move {
                    let handle =
                        expect_borrow_handle(args.first(), types.descriptor, "descriptor")?;
                    let path = expect_string(args.get(1), "path")?.to_owned();
                    let shared = get_descriptor_shared_async(&ctx, handle)?;
                    let (mut store, resources) = ctx.split();
                    let handles = f.handles_for(&mut store, resources)?;
                    let out =
                        match handles.path_unlink_file(&mut store, &f.get_ctx, shared.fd, &path) {
                            Ok(()) => ComponentVal::ok(None),
                            Err(e) => ComponentVal::err(Some(errno_to_fs_error_val(e))),
                        };
                    Ok((ctx, Some(out)))
                })
            },
        )?;

        // `[method]descriptor.remove-directory-at`
        let f = Arc::clone(factory);
        inst.func_async(
            "[method]descriptor.remove-directory-at",
            ComponentFuncType::new_async(
                vec![
                    ("self".into(), ValType::Borrow(types.descriptor)),
                    ("path".into(), ValType::String),
                ],
                Some(res_void_err.clone()),
            ),
            move |mut ctx, args| {
                let f = Arc::clone(&f);
                Box::pin(async move {
                    let handle =
                        expect_borrow_handle(args.first(), types.descriptor, "descriptor")?;
                    let path = expect_string(args.get(1), "path")?.to_owned();
                    let shared = get_descriptor_shared_async(&ctx, handle)?;
                    let (mut store, resources) = ctx.split();
                    let handles = f.handles_for(&mut store, resources)?;
                    let out = match handles
                        .path_remove_directory(&mut store, &f.get_ctx, shared.fd, &path)
                    {
                        Ok(()) => ComponentVal::ok(None),
                        Err(e) => ComponentVal::err(Some(errno_to_fs_error_val(e))),
                    };
                    Ok((ctx, Some(out)))
                })
            },
        )?;

        // `[method]descriptor.rename-at`
        let f = Arc::clone(factory);
        inst.func_async(
            "[method]descriptor.rename-at",
            ComponentFuncType::new_async(
                vec![
                    ("self".into(), ValType::Borrow(types.descriptor)),
                    ("old-path".into(), ValType::String),
                    ("new-descriptor".into(), ValType::Borrow(types.descriptor)),
                    ("new-path".into(), ValType::String),
                ],
                Some(res_void_err.clone()),
            ),
            move |mut ctx, args| {
                let f = Arc::clone(&f);
                Box::pin(async move {
                    let old_h = expect_borrow_handle(args.first(), types.descriptor, "descriptor")?;
                    let old_path = expect_string(args.get(1), "old-path")?.to_owned();
                    let new_h = expect_borrow_handle(args.get(2), types.descriptor, "descriptor")?;
                    let new_path = expect_string(args.get(3), "new-path")?.to_owned();
                    let old_shared = get_descriptor_shared_async(&ctx, old_h)?;
                    let new_shared = get_descriptor_shared_async(&ctx, new_h)?;
                    let (mut store, resources) = ctx.split();
                    let handles = f.handles_for(&mut store, resources)?;
                    let out = match handles.path_rename(
                        &mut store,
                        &f.get_ctx,
                        old_shared.fd,
                        &old_path,
                        new_shared.fd,
                        &new_path,
                    ) {
                        Ok(()) => ComponentVal::ok(None),
                        Err(e) => ComponentVal::err(Some(errno_to_fs_error_val(e))),
                    };
                    Ok((ctx, Some(out)))
                })
            },
        )?;

        // `[method]descriptor.set-size`
        let f = Arc::clone(factory);
        inst.func_async(
            "[method]descriptor.set-size",
            ComponentFuncType::new_async(
                vec![
                    ("self".into(), ValType::Borrow(types.descriptor)),
                    ("size".into(), ValType::U64),
                ],
                Some(res_void_err.clone()),
            ),
            move |mut ctx, args| {
                let f = Arc::clone(&f);
                Box::pin(async move {
                    let handle =
                        expect_borrow_handle(args.first(), types.descriptor, "descriptor")?;
                    let size = expect_u64(args.get(1), "size")?;
                    let shared = get_descriptor_shared_async(&ctx, handle)?;
                    let (mut store, resources) = ctx.split();
                    let handles = f.handles_for(&mut store, resources)?;
                    let out = match handles
                        .fd_filestat_set_size(&mut store, &f.get_ctx, shared.fd, size)
                    {
                        Ok(()) => ComponentVal::ok(None),
                        Err(e) => ComponentVal::err(Some(errno_to_fs_error_val(e))),
                    };
                    Ok((ctx, Some(out)))
                })
            },
        )?;

        // `[method]descriptor.sync` and `sync-data`
        let f = Arc::clone(factory);
        inst.func_async(
            "[method]descriptor.sync",
            ComponentFuncType::new_async(
                vec![("self".into(), ValType::Borrow(types.descriptor))],
                Some(res_void_err.clone()),
            ),
            move |mut ctx, args| {
                let f = Arc::clone(&f);
                Box::pin(async move {
                    let handle =
                        expect_borrow_handle(args.first(), types.descriptor, "descriptor")?;
                    let shared = get_descriptor_shared_async(&ctx, handle)?;
                    let (mut store, resources) = ctx.split();
                    let handles = f.handles_for(&mut store, resources)?;
                    let out = match handles.fd_sync(&mut store, &f.get_ctx, shared.fd) {
                        Ok(()) => ComponentVal::ok(None),
                        Err(e) => ComponentVal::err(Some(errno_to_fs_error_val(e))),
                    };
                    Ok((ctx, Some(out)))
                })
            },
        )?;

        let f = Arc::clone(factory);
        inst.func_async(
            "[method]descriptor.sync-data",
            ComponentFuncType::new_async(
                vec![("self".into(), ValType::Borrow(types.descriptor))],
                Some(res_void_err),
            ),
            move |mut ctx, args| {
                let f = Arc::clone(&f);
                Box::pin(async move {
                    let handle =
                        expect_borrow_handle(args.first(), types.descriptor, "descriptor")?;
                    let shared = get_descriptor_shared_async(&ctx, handle)?;
                    let (mut store, resources) = ctx.split();
                    let handles = f.handles_for(&mut store, resources)?;
                    let out = match handles.fd_datasync(&mut store, &f.get_ctx, shared.fd) {
                        Ok(()) => ComponentVal::ok(None),
                        Err(e) => ComponentVal::err(Some(errno_to_fs_error_val(e))),
                    };
                    Ok((ctx, Some(out)))
                })
            },
        )?;
    }

    // `wasi:filesystem/preopens@0.3.0::get-directories`
    {
        let inst = linker.instance(WASI_P3_FILESYSTEM_PREOPENS);
        let f = Arc::clone(factory);
        inst.func(
            "get-directories",
            ComponentFuncType::new(
                vec![],
                Some(ValType::list(ValType::Tuple(vec![
                    ValType::Own(types.descriptor),
                    ValType::String,
                ]))),
            ),
            move |ctx, _args| {
                let (mut store, resources) = ctx.split();
                let handles = f.handles_for(&mut store, resources)?;
                let dirs = handles.preopens(&mut store, &f.get_ctx);
                let mut rguard = resources.lock().map_err(|_| {
                    component_err(ComponentError::resource("resource table lock poisoned"))
                })?;
                let mut out = Vec::with_capacity(dirs.len());
                for (fd, guest_path) in dirs {
                    let shared = P3SharedFd::new(fd, true, handles.fd_close, handles.mem);
                    let handle = rguard
                        .new_host_own(types.descriptor, P3Descriptor { shared })
                        .map_err(component_err)?;
                    out.push(ComponentVal::Tuple(vec![
                        ComponentVal::Own(handle),
                        ComponentVal::String(guest_path),
                    ]));
                }
                Ok(Some(ComponentVal::List(out)))
            },
        )?;
    }

    Ok(())
}

// -----------------------------------------------------------------------------
// 5. `wasi:sockets/{types,ip-name-lookup}@0.3.0`
// -----------------------------------------------------------------------------

#[allow(clippy::too_many_lines)]
fn register_sockets<T: Send + 'static>(
    linker: &mut NativeComponentLinker<T>,
    config: &WasiP2Config,
    types: WasiP3Types,
) -> Result<()> {
    let policy = config.net_policy.clone();
    let quota = SocketQuota::new(config.max_sockets);
    let connect_timeout = config.connect_timeout;
    let io_timeout = config.io_timeout;

    let net_err_ty = net_error_code_type();
    let res_void_net_err = ValType::result(None, Some(net_err_ty.clone()));
    let sock_addr_ty = ip_socket_address_type();

    {
        let inst = linker.instance(WASI_P3_SOCKETS_TYPES);
        inst.resource(
            "tcp-socket",
            types.tcp_socket,
            NativeResourceDestructor::None,
        )?;
        inst.ty("error-code", ComponentType::Val(net_err_ty.clone()))
            .ty(
                "ip-address-family",
                ComponentType::Val(ip_address_family_type()),
            )
            .ty("ipv4-address", ComponentType::Val(ipv4_address_type()))
            .ty("ipv6-address", ComponentType::Val(ipv6_address_type()))
            .ty("ip-address", ComponentType::Val(ip_address_type()))
            .ty(
                "ipv4-socket-address",
                ComponentType::Val(ipv4_socket_address_type()),
            )
            .ty(
                "ipv6-socket-address",
                ComponentType::Val(ipv6_socket_address_type()),
            )
            .ty(
                "ip-socket-address",
                ComponentType::Val(sock_addr_ty.clone()),
            )
            .ty("shutdown-type", ComponentType::Val(shutdown_type_enum()));

        // `[static]tcp-socket.create`
        let q = quota.clone();
        inst.func(
            "[static]tcp-socket.create",
            ComponentFuncType::new(
                vec![("address-family".into(), ip_address_family_type())],
                Some(ValType::result(
                    Some(ValType::Own(types.tcp_socket)),
                    Some(net_err_ty.clone()),
                )),
            ),
            move |ctx, args| {
                let family = P3IpAddressFamily::from_val(args.first())?;
                let slot = match q.try_acquire() {
                    Ok(s) => s,
                    Err(code) => {
                        return Ok(Some(ComponentVal::err(Some(net_error_to_val(code)))));
                    }
                };
                let sock = P3TcpSocket {
                    inner: Arc::new(Mutex::new(P3TcpSocketInner {
                        family,
                        state: P3TcpState::Unbound,
                        _slot: slot,
                    })),
                };
                let handle =
                    ctx.with_resources(|table| table.new_host_own(types.tcp_socket, sock))?;
                Ok(Some(ComponentVal::ok(Some(ComponentVal::Own(handle)))))
            },
        )?;

        // `[method]tcp-socket.bind`
        let pol = policy.clone();
        inst.func(
            "[method]tcp-socket.bind",
            ComponentFuncType::new(
                vec![
                    ("self".into(), ValType::Borrow(types.tcp_socket)),
                    ("local-address".into(), sock_addr_ty.clone()),
                ],
                Some(res_void_net_err.clone()),
            ),
            move |ctx, args| {
                let handle = expect_borrow_handle(args.first(), types.tcp_socket, "tcp-socket")?;
                let addr = val_to_socket_addr(args.get(1))?;
                let inner = ctx.with_resources(|table| {
                    Ok(Arc::clone(
                        &table.get_host_payload::<P3TcpSocket>(handle)?.inner,
                    ))
                })?;
                let mut guard = inner.lock().map_err(|_| {
                    component_err(ComponentError::resource("tcp-socket lock poisoned"))
                })?;
                if !matches!(guard.state, P3TcpState::Unbound) {
                    return Ok(Some(ComponentVal::err(Some(net_error_to_val(
                        NetErrorCode::InvalidState,
                    )))));
                }
                if !guard.family.matches_addr(addr) {
                    return Ok(Some(ComponentVal::err(Some(net_error_to_val(
                        NetErrorCode::InvalidArgument,
                    )))));
                }
                if !pol.permits_socket_addr(addr) {
                    return Ok(Some(ComponentVal::err(Some(net_error_to_val(
                        NetErrorCode::AccessDenied,
                    )))));
                }
                let listener = match TcpListener::bind(addr) {
                    Ok(l) => l,
                    Err(e) => {
                        return Ok(Some(ComponentVal::err(Some(net_error_to_val(
                            io_err_to_net_error(&e),
                        )))));
                    }
                };
                if let Err(e) = listener.set_nonblocking(true) {
                    return Ok(Some(ComponentVal::err(Some(net_error_to_val(
                        io_err_to_net_error(&e),
                    )))));
                }
                guard.state = P3TcpState::Bound(listener);
                Ok(Some(ComponentVal::ok(None)))
            },
        )?;

        // `[method]tcp-socket.listen`
        let q = quota.clone();
        inst.func(
            "[method]tcp-socket.listen",
            ComponentFuncType::new(
                vec![("self".into(), ValType::Borrow(types.tcp_socket))],
                Some(ValType::result(
                    Some(ValType::stream(Some(ValType::Own(types.tcp_socket)))),
                    Some(net_err_ty.clone()),
                )),
            ),
            move |ctx, args| {
                let handle = expect_borrow_handle(args.first(), types.tcp_socket, "tcp-socket")?;
                let async_state = require_async_state(ctx.resources())?;
                let inner = ctx.with_resources(|table| {
                    Ok(Arc::clone(
                        &table.get_host_payload::<P3TcpSocket>(handle)?.inner,
                    ))
                })?;
                let mut guard = inner.lock().map_err(|_| {
                    component_err(ComponentError::resource("tcp-socket lock poisoned"))
                })?;
                let prev = std::mem::replace(&mut guard.state, P3TcpState::Closed);
                let P3TcpState::Bound(listener) = prev else {
                    guard.state = prev;
                    return Ok(Some(ComponentVal::err(Some(net_error_to_val(
                        NetErrorCode::InvalidState,
                    )))));
                };
                let listener_clone = match listener.try_clone() {
                    Ok(c) => c,
                    Err(e) => {
                        guard.state = P3TcpState::Bound(listener);
                        return Ok(Some(ComponentVal::err(Some(net_error_to_val(
                            io_err_to_net_error(&e),
                        )))));
                    }
                };
                let (sr, sw) = async_state
                    .lock()
                    .map_err(|_| {
                        component_err(ComponentError::resource("async state lock poisoned"))
                    })?
                    .stream_new(Some(ValType::Own(types.tcp_socket)))
                    .map_err(component_err)?;
                let stop = Arc::new(AtomicBool::new(false));
                let family = guard.family;
                guard.state = P3TcpState::Listening {
                    listener,
                    stop: Arc::clone(&stop),
                };
                drop(guard);

                spawn_tcp_accept_pump(
                    listener_clone,
                    family,
                    q.clone(),
                    types.tcp_socket,
                    Arc::clone(ctx.resources()),
                    async_state,
                    sw,
                    stop,
                );
                Ok(Some(ComponentVal::ok(Some(ComponentVal::Stream(sr)))))
            },
        )?;

        // `[method]tcp-socket.connect`
        let pol = policy.clone();
        inst.func_async(
            "[method]tcp-socket.connect",
            ComponentFuncType::new_async(
                vec![
                    ("self".into(), ValType::Borrow(types.tcp_socket)),
                    ("remote-address".into(), sock_addr_ty.clone()),
                ],
                Some(res_void_net_err.clone()),
            ),
            move |ctx, args| {
                let pol = pol.clone();
                Box::pin(async move {
                    let handle =
                        expect_borrow_handle(args.first(), types.tcp_socket, "tcp-socket")?;
                    let addr = val_to_socket_addr(args.get(1))?;
                    let inner = ctx.with_resources(|table| {
                        Ok(Arc::clone(
                            &table.get_host_payload::<P3TcpSocket>(handle)?.inner,
                        ))
                    })?;

                    {
                        let mut guard = inner.lock().map_err(|_| {
                            component_err(ComponentError::resource("tcp-socket lock poisoned"))
                        })?;
                        if !matches!(guard.state, P3TcpState::Unbound) {
                            return Ok((
                                ctx,
                                Some(ComponentVal::err(Some(net_error_to_val(
                                    NetErrorCode::InvalidState,
                                )))),
                            ));
                        }
                        if !guard.family.matches_addr(addr) || addr.port() == 0 {
                            return Ok((
                                ctx,
                                Some(ComponentVal::err(Some(net_error_to_val(
                                    NetErrorCode::InvalidArgument,
                                )))),
                            ));
                        }
                        if !pol.permits_socket_addr(addr) {
                            return Ok((
                                ctx,
                                Some(ComponentVal::err(Some(net_error_to_val(
                                    NetErrorCode::AccessDenied,
                                )))),
                            ));
                        }
                        guard.state = P3TcpState::Connecting;
                    }

                    let outcome = AsyncTcpConnectFuture::start(addr, connect_timeout).await;
                    let mut guard = inner.lock().map_err(|_| {
                        component_err(ComponentError::resource("tcp-socket lock poisoned"))
                    })?;
                    match outcome {
                        Ok(stream) => {
                            guard.state = P3TcpState::Connected {
                                stream: Arc::new(stream),
                                receiving: false,
                                rx_stop: None,
                            };
                            Ok((ctx, Some(ComponentVal::ok(None))))
                        }
                        Err(code) => {
                            guard.state = P3TcpState::Closed;
                            Ok((ctx, Some(ComponentVal::err(Some(net_error_to_val(code))))))
                        }
                    }
                })
            },
        )?;

        // `[method]tcp-socket.send`
        inst.func_async(
            "[method]tcp-socket.send",
            ComponentFuncType::new_async(
                vec![
                    ("self".into(), ValType::Borrow(types.tcp_socket)),
                    ("data".into(), ValType::stream(Some(ValType::U8))),
                ],
                Some(res_void_net_err.clone()),
            ),
            move |ctx, args| {
                Box::pin(async move {
                    let handle =
                        expect_borrow_handle(args.first(), types.tcp_socket, "tcp-socket")?;
                    let readable = expect_stream(args.get(1), "data")?;
                    let async_state = require_async_state(ctx.resources())?;
                    let inner = ctx.with_resources(|table| {
                        Ok(Arc::clone(
                            &table.get_host_payload::<P3TcpSocket>(handle)?.inner,
                        ))
                    })?;
                    let stream = {
                        let guard = inner.lock().map_err(|_| {
                            component_err(ComponentError::resource("tcp-socket lock poisoned"))
                        })?;
                        match &guard.state {
                            P3TcpState::Connected { stream, .. } => Arc::clone(stream),
                            _ => {
                                if let Ok(mut ag) = async_state.lock() {
                                    let _ = ag.stream_drop_readable(readable);
                                }
                                return Ok((
                                    ctx,
                                    Some(ComponentVal::err(Some(net_error_to_val(
                                        NetErrorCode::InvalidState,
                                    )))),
                                ));
                            }
                        }
                    };

                    let mut reader = HostStreamReaderGuard::new(async_state, readable);
                    let deadline = Some(Instant::now() + io_timeout);
                    while let Some(chunk) =
                        read_next_byte_chunk_async(&mut reader, STREAM_CHUNK_ITEMS).await?
                    {
                        if let Err(code) =
                            AsyncTcpWriteAllFuture::new(&stream, &chunk, deadline).await
                        {
                            reader.finish();
                            return Ok((
                                ctx,
                                Some(ComponentVal::err(Some(net_error_to_val(code)))),
                            ));
                        }
                    }
                    reader.finish();
                    Ok((ctx, Some(ComponentVal::ok(None))))
                })
            },
        )?;

        // `[method]tcp-socket.receive`
        let rx_fut_ty = res_void_net_err.clone();
        inst.func(
            "[method]tcp-socket.receive",
            ComponentFuncType::new(
                vec![("self".into(), ValType::Borrow(types.tcp_socket))],
                Some(ValType::Tuple(vec![
                    ValType::stream(Some(ValType::U8)),
                    ValType::future(Some(rx_fut_ty.clone())),
                ])),
            ),
            move |ctx, args| {
                let handle = expect_borrow_handle(args.first(), types.tcp_socket, "tcp-socket")?;
                let async_state = require_async_state(ctx.resources())?;
                let inner = ctx.with_resources(|table| {
                    Ok(Arc::clone(
                        &table.get_host_payload::<P3TcpSocket>(handle)?.inner,
                    ))
                })?;

                let stream_opt = {
                    let mut guard = inner.lock().map_err(|_| {
                        component_err(ComponentError::resource("tcp-socket lock poisoned"))
                    })?;
                    match &mut guard.state {
                        P3TcpState::Connected {
                            stream,
                            receiving,
                            rx_stop,
                        } if !*receiving => {
                            *receiving = true;
                            let stop = Arc::new(AtomicBool::new(false));
                            *rx_stop = Some(Arc::clone(&stop));
                            Some((Arc::clone(stream), stop))
                        }
                        _ => None,
                    }
                };

                let Some((stream, stop)) = stream_opt else {
                    let (sr, fr) = create_populated_byte_stream_and_future(
                        &async_state,
                        rx_fut_ty.clone(),
                        Vec::new(),
                        ComponentVal::err(Some(net_error_to_val(NetErrorCode::InvalidState))),
                    )?;
                    return Ok(Some(ComponentVal::Tuple(vec![
                        ComponentVal::Stream(sr),
                        ComponentVal::Future(fr),
                    ])));
                };

                // Immediately attempt a nonblocking read before spawning a pump so small already-
                // buffered EOF responses complete with zero threads.
                let mut initial = Vec::new();
                let mut tmp = [0u8; 8192];
                let mut done_status: Option<ComponentVal> = None;
                loop {
                    let mut s_ref: &TcpStream = &stream;
                    match s_ref.read(&mut tmp) {
                        Ok(0) => {
                            done_status = Some(ComponentVal::ok(None));
                            break;
                        }
                        Ok(n) => {
                            initial.extend_from_slice(&tmp[..n]);
                            if initial.len() >= STREAM_CHUNK_ITEMS {
                                break;
                            }
                        }
                        Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
                        Err(e) if e.kind() == io::ErrorKind::WouldBlock => break,
                        Err(e) => {
                            done_status = Some(ComponentVal::err(Some(net_error_to_val(
                                io_err_to_net_error(&e),
                            ))));
                            break;
                        }
                    }
                }

                if let Some(completion) = done_status {
                    let (sr, fr) = create_populated_byte_stream_and_future(
                        &async_state,
                        rx_fut_ty.clone(),
                        initial,
                        completion,
                    )?;
                    return Ok(Some(ComponentVal::Tuple(vec![
                        ComponentVal::Stream(sr),
                        ComponentVal::Future(fr),
                    ])));
                }

                let (sr, sw, fr, fw) = {
                    let mut ag = async_state.lock().map_err(|_| {
                        component_err(ComponentError::resource("async state lock poisoned"))
                    })?;
                    let (sr, sw) = ag.stream_new(Some(ValType::U8)).map_err(component_err)?;
                    let (fr, fw) = match ag.future_new(Some(rx_fut_ty.clone())) {
                        Ok(pair) => pair,
                        Err(e) => {
                            let _ = ag.stream_drop_writable(sw);
                            let _ = ag.stream_drop_readable(sr);
                            return Err(component_err(e));
                        }
                    };
                    if !initial.is_empty() {
                        let items: Vec<ComponentVal> =
                            initial.into_iter().map(ComponentVal::U8).collect();
                        let _ = ag.stream_write(sw, items);
                    }
                    (sr, sw, fr, fw)
                };

                spawn_tcp_rx_pump(stream, async_state, sw, fw, stop);
                Ok(Some(ComponentVal::Tuple(vec![
                    ComponentVal::Stream(sr),
                    ComponentVal::Future(fr),
                ])))
            },
        )?;

        // `[method]tcp-socket.local-address`
        inst.func(
            "[method]tcp-socket.local-address",
            ComponentFuncType::new(
                vec![("self".into(), ValType::Borrow(types.tcp_socket))],
                Some(ValType::result(
                    Some(sock_addr_ty.clone()),
                    Some(net_err_ty.clone()),
                )),
            ),
            move |ctx, args| {
                let handle = expect_borrow_handle(args.first(), types.tcp_socket, "tcp-socket")?;
                let inner = ctx.with_resources(|table| {
                    Ok(Arc::clone(
                        &table.get_host_payload::<P3TcpSocket>(handle)?.inner,
                    ))
                })?;
                let guard = inner.lock().map_err(|_| {
                    component_err(ComponentError::resource("tcp-socket lock poisoned"))
                })?;
                let addr_res = match &guard.state {
                    P3TcpState::Bound(l) | P3TcpState::Listening { listener: l, .. } => {
                        l.local_addr().map_err(|e| io_err_to_net_error(&e))
                    }
                    P3TcpState::Connected { stream, .. } => {
                        stream.local_addr().map_err(|e| io_err_to_net_error(&e))
                    }
                    _ => Err(NetErrorCode::InvalidState),
                };
                Ok(Some(match addr_res {
                    Ok(a) => ComponentVal::ok(Some(socket_addr_to_val(a))),
                    Err(c) => ComponentVal::err(Some(net_error_to_val(c))),
                }))
            },
        )?;

        // `[method]tcp-socket.remote-address`
        inst.func(
            "[method]tcp-socket.remote-address",
            ComponentFuncType::new(
                vec![("self".into(), ValType::Borrow(types.tcp_socket))],
                Some(ValType::result(
                    Some(sock_addr_ty),
                    Some(net_err_ty.clone()),
                )),
            ),
            move |ctx, args| {
                let handle = expect_borrow_handle(args.first(), types.tcp_socket, "tcp-socket")?;
                let inner = ctx.with_resources(|table| {
                    Ok(Arc::clone(
                        &table.get_host_payload::<P3TcpSocket>(handle)?.inner,
                    ))
                })?;
                let guard = inner.lock().map_err(|_| {
                    component_err(ComponentError::resource("tcp-socket lock poisoned"))
                })?;
                let addr_res = match &guard.state {
                    P3TcpState::Connected { stream, .. } => {
                        stream.peer_addr().map_err(|e| io_err_to_net_error(&e))
                    }
                    _ => Err(NetErrorCode::InvalidState),
                };
                Ok(Some(match addr_res {
                    Ok(a) => ComponentVal::ok(Some(socket_addr_to_val(a))),
                    Err(c) => ComponentVal::err(Some(net_error_to_val(c))),
                }))
            },
        )?;

        // `[method]tcp-socket.address-family`
        inst.func(
            "[method]tcp-socket.address-family",
            ComponentFuncType::new(
                vec![("self".into(), ValType::Borrow(types.tcp_socket))],
                Some(ip_address_family_type()),
            ),
            move |ctx, args| {
                let handle = expect_borrow_handle(args.first(), types.tcp_socket, "tcp-socket")?;
                let inner = ctx.with_resources(|table| {
                    Ok(Arc::clone(
                        &table.get_host_payload::<P3TcpSocket>(handle)?.inner,
                    ))
                })?;
                let guard = inner.lock().map_err(|_| {
                    component_err(ComponentError::resource("tcp-socket lock poisoned"))
                })?;
                Ok(Some(guard.family.to_val()))
            },
        )?;

        // `[method]tcp-socket.shutdown`
        inst.func(
            "[method]tcp-socket.shutdown",
            ComponentFuncType::new(
                vec![
                    ("self".into(), ValType::Borrow(types.tcp_socket)),
                    ("shutdown-type".into(), shutdown_type_enum()),
                ],
                Some(res_void_net_err),
            ),
            move |ctx, args| {
                let handle = expect_borrow_handle(args.first(), types.tcp_socket, "tcp-socket")?;
                let how = match args.get(1) {
                    Some(ComponentVal::Enum {
                        discriminant: 0, ..
                    }) => Shutdown::Read,
                    Some(ComponentVal::Enum {
                        discriminant: 1, ..
                    }) => Shutdown::Write,
                    Some(ComponentVal::Enum {
                        discriminant: 2, ..
                    }) => Shutdown::Both,
                    _ => {
                        return Err(component_err(ComponentError::canon(
                            "expected shutdown-type enum",
                        )));
                    }
                };
                let inner = ctx.with_resources(|table| {
                    Ok(Arc::clone(
                        &table.get_host_payload::<P3TcpSocket>(handle)?.inner,
                    ))
                })?;
                let guard = inner.lock().map_err(|_| {
                    component_err(ComponentError::resource("tcp-socket lock poisoned"))
                })?;
                match &guard.state {
                    P3TcpState::Connected { stream, .. } => match stream.shutdown(how) {
                        Ok(()) => Ok(Some(ComponentVal::ok(None))),
                        Err(e) => Ok(Some(ComponentVal::err(Some(net_error_to_val(
                            io_err_to_net_error(&e),
                        ))))),
                    },
                    _ => Ok(Some(ComponentVal::err(Some(net_error_to_val(
                        NetErrorCode::InvalidState,
                    ))))),
                }
            },
        )?;
    }

    // `wasi:sockets/ip-name-lookup@0.3.0::resolve-addresses`
    {
        let inst = linker.instance(WASI_P3_SOCKETS_IP_NAME_LOOKUP);
        inst.ty("error-code", ComponentType::Val(net_err_ty.clone()))
            .ty("ip-address", ComponentType::Val(ip_address_type()));

        let pol = policy;
        inst.func_async(
            "resolve-addresses",
            ComponentFuncType::new_async(
                vec![("name".into(), ValType::String)],
                Some(ValType::result(
                    Some(ValType::list(ip_address_type())),
                    Some(net_err_ty),
                )),
            ),
            move |ctx, args| {
                let pol = pol.clone();
                Box::pin(async move {
                    let name = expect_string(args.first(), "name")?.to_owned();
                    if name.is_empty() || name.contains('\0') || name.contains('/') {
                        return Ok((
                            ctx,
                            Some(ComponentVal::err(Some(net_error_to_val(
                                NetErrorCode::InvalidArgument,
                            )))),
                        ));
                    }
                    if !pol.permits_hostname(&name) {
                        return Ok((
                            ctx,
                            Some(ComponentVal::err(Some(net_error_to_val(
                                NetErrorCode::AccessDenied,
                            )))),
                        ));
                    }
                    if let Ok(ip) = name.parse::<IpAddr>() {
                        if !pol.permits_socket_addr(SocketAddr::new(ip, 80)) {
                            return Ok((
                                ctx,
                                Some(ComponentVal::err(Some(net_error_to_val(
                                    NetErrorCode::AccessDenied,
                                )))),
                            ));
                        }
                        return Ok((
                            ctx,
                            Some(ComponentVal::ok(Some(ComponentVal::List(vec![
                                ip_addr_to_val(ip),
                            ])))),
                        ));
                    }
                    let outcome = AsyncResolveFuture::start(name, pol).await;
                    let val = match outcome {
                        Ok(ips) => ComponentVal::ok(Some(ComponentVal::List(
                            ips.into_iter().map(ip_addr_to_val).collect(),
                        ))),
                        Err(code) => ComponentVal::err(Some(net_error_to_val(code))),
                    };
                    Ok((ctx, Some(val)))
                })
            },
        )?;
    }

    Ok(())
}

// -----------------------------------------------------------------------------
// 6. `wasi:http/{types,client}@0.3.0`
// -----------------------------------------------------------------------------

#[allow(clippy::too_many_lines)]
fn register_http<T: Send + 'static>(
    linker: &mut NativeComponentLinker<T>,
    config: &WasiP2Config,
    types: WasiP3Types,
) -> Result<()> {
    let cfg = config.clone();
    let inflight = Arc::new(AtomicUsize::new(0));
    let http_err_ty = http_error_code_type();
    let header_err_ty = http_header_error_type();
    let method_ty = http_method_type();
    let scheme_ty = http_scheme_type();
    let field_val_ty = ValType::list(ValType::U8);
    let trailers_fut_ty = ValType::future(Some(ValType::result(
        Some(ValType::option(ValType::Own(types.http_fields))),
        Some(http_err_ty.clone()),
    )));
    let done_fut_ty = ValType::future(Some(ValType::result(None, Some(http_err_ty.clone()))));

    {
        let inst = linker.instance(WASI_P3_HTTP_TYPES);
        inst.resource("fields", types.http_fields, NativeResourceDestructor::None)?;
        inst.resource(
            "request-options",
            types.http_request_options,
            NativeResourceDestructor::None,
        )?;
        inst.resource(
            "request",
            types.http_request,
            NativeResourceDestructor::None,
        )?;
        inst.resource(
            "response",
            types.http_response,
            NativeResourceDestructor::None,
        )?;
        inst.ty("method", ComponentType::Val(method_ty.clone()))
            .ty("scheme", ComponentType::Val(scheme_ty.clone()))
            .ty("error-code", ComponentType::Val(http_err_ty.clone()))
            .ty("header-error", ComponentType::Val(header_err_ty.clone()))
            .ty("status-code", ComponentType::Val(ValType::U16))
            .ty("field-name", ComponentType::Val(ValType::String))
            .ty("field-value", ComponentType::Val(field_val_ty.clone()));

        // --- `fields` ---
        let max_h = cfg.max_http_headers;
        let max_hb = cfg.max_http_header_bytes;
        inst.func(
            "[constructor]fields",
            ComponentFuncType::new(vec![], Some(ValType::Own(types.http_fields))),
            move |ctx, _args| {
                let h = ctx.with_resources(|table| {
                    table.new_host_own(types.http_fields, P3HttpFields::new(max_h, max_hb))
                })?;
                Ok(Some(ComponentVal::Own(h)))
            },
        )?;

        inst.func(
            "[static]fields.from-list",
            ComponentFuncType::new(
                vec![(
                    "entries".into(),
                    ValType::list(ValType::Tuple(vec![ValType::String, field_val_ty.clone()])),
                )],
                Some(ValType::result(
                    Some(ValType::Own(types.http_fields)),
                    Some(header_err_ty.clone()),
                )),
            ),
            move |ctx, args| {
                let Some(ComponentVal::List(items)) = args.first() else {
                    return Err(component_err(ComponentError::canon(
                        "expected list for fields.from-list",
                    )));
                };
                let mut fields = P3HttpFields::new(max_h, max_hb);
                for item in items {
                    let ComponentVal::Tuple(pair) = item else {
                        return Err(component_err(ComponentError::canon(
                            "expected (field-name, field-value) tuple",
                        )));
                    };
                    let name = expect_string(pair.first(), "field-name")?;
                    let val = pair
                        .get(1)
                        .ok_or_else(|| component_err(ComponentError::canon("missing field-value")))?
                        .as_bytes()
                        .map_err(component_err)?;
                    if let Err(err_val) = fields.validate_and_push(name, val) {
                        return Ok(Some(ComponentVal::err(Some(err_val))));
                    }
                }
                let h =
                    ctx.with_resources(|table| table.new_host_own(types.http_fields, fields))?;
                Ok(Some(ComponentVal::ok(Some(ComponentVal::Own(h)))))
            },
        )?;

        inst.func(
            "[method]fields.get",
            ComponentFuncType::new(
                vec![
                    ("self".into(), ValType::Borrow(types.http_fields)),
                    ("name".into(), ValType::String),
                ],
                Some(ValType::list(field_val_ty.clone())),
            ),
            move |ctx, args| {
                let h = expect_borrow_handle(args.first(), types.http_fields, "fields")?;
                let name = expect_string(args.get(1), "name")?;
                let vals = ctx.with_resources(|table| {
                    let f = table.get_host_payload::<P3HttpFields>(h)?;
                    Ok(f.entries
                        .iter()
                        .filter(|(k, _)| k.eq_ignore_ascii_case(name))
                        .map(|(_, v)| ComponentVal::bytes(v))
                        .collect::<Vec<_>>())
                })?;
                Ok(Some(ComponentVal::List(vals)))
            },
        )?;

        inst.func(
            "[method]fields.has",
            ComponentFuncType::new(
                vec![
                    ("self".into(), ValType::Borrow(types.http_fields)),
                    ("name".into(), ValType::String),
                ],
                Some(ValType::Bool),
            ),
            move |ctx, args| {
                let h = expect_borrow_handle(args.first(), types.http_fields, "fields")?;
                let name = expect_string(args.get(1), "name")?;
                let found = ctx.with_resources(|table| {
                    let f = table.get_host_payload::<P3HttpFields>(h)?;
                    Ok(f.entries.iter().any(|(k, _)| k.eq_ignore_ascii_case(name)))
                })?;
                Ok(Some(ComponentVal::Bool(found)))
            },
        )?;

        inst.func(
            "[method]fields.set",
            ComponentFuncType::new(
                vec![
                    ("self".into(), ValType::Borrow(types.http_fields)),
                    ("name".into(), ValType::String),
                    ("value".into(), ValType::list(field_val_ty.clone())),
                ],
                Some(ValType::result(None, Some(header_err_ty.clone()))),
            ),
            move |ctx, args| {
                let h = expect_borrow_handle(args.first(), types.http_fields, "fields")?;
                let name = expect_string(args.get(1), "name")?;
                let Some(ComponentVal::List(raw_vals)) = args.get(2) else {
                    return Err(component_err(ComponentError::canon(
                        "expected list<field-value>",
                    )));
                };
                let mut vals = Vec::with_capacity(raw_vals.len());
                for rv in raw_vals {
                    vals.push(rv.as_bytes().map_err(component_err)?);
                }
                let out = ctx.with_resources(|table| {
                    let f = table.get_host_payload_mut::<P3HttpFields>(h)?;
                    if f.immutable {
                        return Ok(ComponentVal::err(Some(header_err_immutable())));
                    }
                    if !is_valid_http_header_name(name)
                        || vals.iter().any(|v| !is_valid_http_header_value(v))
                    {
                        return Ok(ComponentVal::err(Some(header_err_invalid())));
                    }
                    let backup = f.entries.clone();
                    f.entries.retain(|(k, _)| !k.eq_ignore_ascii_case(name));
                    for v in vals {
                        if let Err(err_val) = f.validate_and_push(name, v) {
                            f.entries = backup;
                            return Ok(ComponentVal::err(Some(err_val)));
                        }
                    }
                    Ok(ComponentVal::ok(None))
                })?;
                Ok(Some(out))
            },
        )?;

        inst.func(
            "[method]fields.delete",
            ComponentFuncType::new(
                vec![
                    ("self".into(), ValType::Borrow(types.http_fields)),
                    ("name".into(), ValType::String),
                ],
                Some(ValType::result(None, Some(header_err_ty.clone()))),
            ),
            move |ctx, args| {
                let h = expect_borrow_handle(args.first(), types.http_fields, "fields")?;
                let name = expect_string(args.get(1), "name")?;
                let out = ctx.with_resources(|table| {
                    let f = table.get_host_payload_mut::<P3HttpFields>(h)?;
                    if f.immutable {
                        return Ok(ComponentVal::err(Some(header_err_immutable())));
                    }
                    if !is_valid_http_header_name(name) {
                        return Ok(ComponentVal::err(Some(header_err_invalid())));
                    }
                    f.entries.retain(|(k, _)| !k.eq_ignore_ascii_case(name));
                    Ok(ComponentVal::ok(None))
                })?;
                Ok(Some(out))
            },
        )?;

        inst.func(
            "[method]fields.append",
            ComponentFuncType::new(
                vec![
                    ("self".into(), ValType::Borrow(types.http_fields)),
                    ("name".into(), ValType::String),
                    ("value".into(), field_val_ty.clone()),
                ],
                Some(ValType::result(None, Some(header_err_ty))),
            ),
            move |ctx, args| {
                let h = expect_borrow_handle(args.first(), types.http_fields, "fields")?;
                let name = expect_string(args.get(1), "name")?;
                let val = args
                    .get(2)
                    .ok_or_else(|| component_err(ComponentError::canon("missing field-value")))?
                    .as_bytes()
                    .map_err(component_err)?;
                let out = ctx.with_resources(|table| {
                    let f = table.get_host_payload_mut::<P3HttpFields>(h)?;
                    match f.validate_and_push(name, val) {
                        Ok(()) => Ok(ComponentVal::ok(None)),
                        Err(e) => Ok(ComponentVal::err(Some(e))),
                    }
                })?;
                Ok(Some(out))
            },
        )?;

        inst.func(
            "[method]fields.entries",
            ComponentFuncType::new(
                vec![("self".into(), ValType::Borrow(types.http_fields))],
                Some(ValType::list(ValType::Tuple(vec![
                    ValType::String,
                    field_val_ty.clone(),
                ]))),
            ),
            move |ctx, args| {
                let h = expect_borrow_handle(args.first(), types.http_fields, "fields")?;
                let entries = ctx.with_resources(|table| {
                    let f = table.get_host_payload::<P3HttpFields>(h)?;
                    Ok(f.entries
                        .iter()
                        .map(|(k, v)| {
                            ComponentVal::Tuple(vec![
                                ComponentVal::String(k.clone()),
                                ComponentVal::bytes(v),
                            ])
                        })
                        .collect::<Vec<_>>())
                })?;
                Ok(Some(ComponentVal::List(entries)))
            },
        )?;

        inst.func(
            "[method]fields.clone",
            ComponentFuncType::new(
                vec![("self".into(), ValType::Borrow(types.http_fields))],
                Some(ValType::Own(types.http_fields)),
            ),
            move |ctx, args| {
                let h = expect_borrow_handle(args.first(), types.http_fields, "fields")?;
                let cloned = ctx.with_resources(|table| {
                    let mut f = table.get_host_payload::<P3HttpFields>(h)?.clone();
                    f.immutable = false;
                    table.new_host_own(types.http_fields, f)
                })?;
                Ok(Some(ComponentVal::Own(cloned)))
            },
        )?;

        // --- `request-options` ---
        inst.func(
            "[constructor]request-options",
            ComponentFuncType::new(vec![], Some(ValType::Own(types.http_request_options))),
            move |ctx, _args| {
                let h = ctx.with_resources(|table| {
                    table.new_host_own(types.http_request_options, P3HttpRequestOptions::default())
                })?;
                Ok(Some(ComponentVal::Own(h)))
            },
        )?;

        inst.func(
            "[method]request-options.get-connect-timeout",
            ComponentFuncType::new(
                vec![("self".into(), ValType::Borrow(types.http_request_options))],
                Some(ValType::option(ValType::U64)),
            ),
            move |ctx, args| {
                let h = expect_borrow_handle(
                    args.first(),
                    types.http_request_options,
                    "request-options",
                )?;
                let val = ctx.with_resources(|table| {
                    Ok(table
                        .get_host_payload::<P3HttpRequestOptions>(h)?
                        .connect_timeout_ns)
                })?;
                Ok(Some(match val {
                    Some(v) => ComponentVal::some(ComponentVal::U64(v)),
                    None => ComponentVal::none(),
                }))
            },
        )?;

        inst.func(
            "[method]request-options.set-connect-timeout",
            ComponentFuncType::new(
                vec![
                    ("self".into(), ValType::Borrow(types.http_request_options)),
                    ("duration".into(), ValType::option(ValType::U64)),
                ],
                Some(ValType::result(None, None)),
            ),
            move |ctx, args| {
                let h = expect_borrow_handle(
                    args.first(),
                    types.http_request_options,
                    "request-options",
                )?;
                let val = match args.get(1) {
                    Some(ComponentVal::Option(None)) => None,
                    Some(ComponentVal::Option(Some(inner))) => {
                        Some(expect_u64(Some(inner.as_ref()), "duration")?)
                    }
                    _ => {
                        return Err(component_err(ComponentError::canon(
                            "expected option<u64> duration",
                        )));
                    }
                };
                ctx.with_resources(|table| {
                    let opts = table.get_host_payload_mut::<P3HttpRequestOptions>(h)?;
                    opts.connect_timeout_ns = val;
                    Ok(())
                })?;
                Ok(Some(ComponentVal::ok(None)))
            },
        )?;

        inst.func(
            "[method]request-options.get-first-byte-timeout",
            ComponentFuncType::new(
                vec![("self".into(), ValType::Borrow(types.http_request_options))],
                Some(ValType::option(ValType::U64)),
            ),
            move |ctx, args| {
                let h = expect_borrow_handle(
                    args.first(),
                    types.http_request_options,
                    "request-options",
                )?;
                let val = ctx.with_resources(|table| {
                    Ok(table
                        .get_host_payload::<P3HttpRequestOptions>(h)?
                        .first_byte_timeout_ns)
                })?;
                Ok(Some(match val {
                    Some(v) => ComponentVal::some(ComponentVal::U64(v)),
                    None => ComponentVal::none(),
                }))
            },
        )?;

        inst.func(
            "[method]request-options.set-first-byte-timeout",
            ComponentFuncType::new(
                vec![
                    ("self".into(), ValType::Borrow(types.http_request_options)),
                    ("duration".into(), ValType::option(ValType::U64)),
                ],
                Some(ValType::result(None, None)),
            ),
            move |ctx, args| {
                let h = expect_borrow_handle(
                    args.first(),
                    types.http_request_options,
                    "request-options",
                )?;
                let val = match args.get(1) {
                    Some(ComponentVal::Option(None)) => None,
                    Some(ComponentVal::Option(Some(inner))) => {
                        Some(expect_u64(Some(inner.as_ref()), "duration")?)
                    }
                    _ => {
                        return Err(component_err(ComponentError::canon(
                            "expected option<u64> duration",
                        )));
                    }
                };
                ctx.with_resources(|table| {
                    let opts = table.get_host_payload_mut::<P3HttpRequestOptions>(h)?;
                    opts.first_byte_timeout_ns = val;
                    Ok(())
                })?;
                Ok(Some(ComponentVal::ok(None)))
            },
        )?;

        inst.func(
            "[method]request-options.get-between-bytes-timeout",
            ComponentFuncType::new(
                vec![("self".into(), ValType::Borrow(types.http_request_options))],
                Some(ValType::option(ValType::U64)),
            ),
            move |ctx, args| {
                let h = expect_borrow_handle(
                    args.first(),
                    types.http_request_options,
                    "request-options",
                )?;
                let val = ctx.with_resources(|table| {
                    Ok(table
                        .get_host_payload::<P3HttpRequestOptions>(h)?
                        .between_bytes_timeout_ns)
                })?;
                Ok(Some(match val {
                    Some(v) => ComponentVal::some(ComponentVal::U64(v)),
                    None => ComponentVal::none(),
                }))
            },
        )?;

        inst.func(
            "[method]request-options.set-between-bytes-timeout",
            ComponentFuncType::new(
                vec![
                    ("self".into(), ValType::Borrow(types.http_request_options)),
                    ("duration".into(), ValType::option(ValType::U64)),
                ],
                Some(ValType::result(None, None)),
            ),
            move |ctx, args| {
                let h = expect_borrow_handle(
                    args.first(),
                    types.http_request_options,
                    "request-options",
                )?;
                let val = match args.get(1) {
                    Some(ComponentVal::Option(None)) => None,
                    Some(ComponentVal::Option(Some(inner))) => {
                        Some(expect_u64(Some(inner.as_ref()), "duration")?)
                    }
                    _ => {
                        return Err(component_err(ComponentError::canon(
                            "expected option<u64> duration",
                        )));
                    }
                };
                ctx.with_resources(|table| {
                    let opts = table.get_host_payload_mut::<P3HttpRequestOptions>(h)?;
                    opts.between_bytes_timeout_ns = val;
                    Ok(())
                })?;
                Ok(Some(ComponentVal::ok(None)))
            },
        )?;

        // --- `request` ---
        let req_done_ty = done_fut_ty.clone();
        let req_err_ty = http_err_ty.clone();
        inst.func(
            "[static]request.new",
            ComponentFuncType::new(
                vec![
                    ("headers".into(), ValType::Own(types.http_fields)),
                    (
                        "contents".into(),
                        ValType::option(ValType::stream(Some(ValType::U8))),
                    ),
                    ("trailers".into(), trailers_fut_ty.clone()),
                    (
                        "options".into(),
                        ValType::option(ValType::Own(types.http_request_options)),
                    ),
                ],
                Some(ValType::Tuple(vec![
                    ValType::Own(types.http_request),
                    req_done_ty.clone(),
                ])),
            ),
            move |ctx, args| {
                let headers_h = expect_own_handle(args.first(), types.http_fields, "fields")?;
                let contents = match args.get(1) {
                    Some(ComponentVal::Option(None)) => None,
                    Some(ComponentVal::Option(Some(inner))) => {
                        Some(expect_stream(Some(inner.as_ref()), "contents")?)
                    }
                    _ => {
                        return Err(component_err(ComponentError::canon(
                            "expected option<stream<u8>> contents",
                        )));
                    }
                };
                let trailers = expect_future(args.get(2), "trailers")?;
                let opts_h = match args.get(3) {
                    Some(ComponentVal::Option(None)) => None,
                    Some(ComponentVal::Option(Some(inner))) => Some(expect_own_handle(
                        Some(inner.as_ref()),
                        types.http_request_options,
                        "request-options",
                    )?),
                    _ => {
                        return Err(component_err(ComponentError::canon(
                            "expected option<own<request-options>>",
                        )));
                    }
                };
                let async_state = require_async_state(ctx.resources())?;

                let headers = ctx.with_resources(|table| {
                    let entries = table
                        .get_host_payload::<P3HttpFields>(headers_h)?
                        .entries
                        .clone();
                    let _ = table.drop_handle(headers_h.type_id, headers_h.table_id)?;
                    Ok(entries)
                })?;
                let options = if let Some(oh) = opts_h {
                    ctx.with_resources(|table| {
                        let o = table.get_host_payload::<P3HttpRequestOptions>(oh)?.clone();
                        let _ = table.drop_handle(oh.type_id, oh.table_id)?;
                        Ok(o)
                    })?
                } else {
                    P3HttpRequestOptions::default()
                };

                let (done_r, done_w) = async_state
                    .lock()
                    .map_err(|_| {
                        component_err(ComponentError::resource("async state lock poisoned"))
                    })?
                    .future_new(Some(ValType::result(None, Some(req_err_ty.clone()))))
                    .map_err(component_err)?;

                let req = P3HttpRequest {
                    method: "GET".into(),
                    scheme: None,
                    authority: None,
                    path_with_query: None,
                    headers,
                    contents,
                    trailers: Some(trailers),
                    done_w: Some(done_w),
                    options,
                    async_state: Some(Arc::downgrade(&async_state)),
                };
                let req_h =
                    ctx.with_resources(|table| table.new_host_own(types.http_request, req))?;
                Ok(Some(ComponentVal::Tuple(vec![
                    ComponentVal::Own(req_h),
                    ComponentVal::Future(done_r),
                ])))
            },
        )?;

        inst.func(
            "[method]request.get-method",
            ComponentFuncType::new(
                vec![("self".into(), ValType::Borrow(types.http_request))],
                Some(method_ty.clone()),
            ),
            move |ctx, args| {
                let h = expect_borrow_handle(args.first(), types.http_request, "request")?;
                let method = ctx.with_resources(|table| {
                    Ok(table.get_host_payload::<P3HttpRequest>(h)?.method.clone())
                })?;
                Ok(Some(method_str_to_val(&method)))
            },
        )?;

        inst.func(
            "[method]request.set-method",
            ComponentFuncType::new(
                vec![
                    ("self".into(), ValType::Borrow(types.http_request)),
                    ("method".into(), method_ty),
                ],
                Some(ValType::result(None, None)),
            ),
            move |ctx, args| {
                let h = expect_borrow_handle(args.first(), types.http_request, "request")?;
                let method = val_to_method_str(args.get(1))?;
                if !is_valid_http_header_name(&method) {
                    return Ok(Some(ComponentVal::err(None)));
                }
                ctx.with_resources(|table| {
                    table.get_host_payload_mut::<P3HttpRequest>(h)?.method = method;
                    Ok(())
                })?;
                Ok(Some(ComponentVal::ok(None)))
            },
        )?;

        inst.func(
            "[method]request.get-path-with-query",
            ComponentFuncType::new(
                vec![("self".into(), ValType::Borrow(types.http_request))],
                Some(ValType::option(ValType::String)),
            ),
            move |ctx, args| {
                let h = expect_borrow_handle(args.first(), types.http_request, "request")?;
                let p = ctx.with_resources(|table| {
                    Ok(table
                        .get_host_payload::<P3HttpRequest>(h)?
                        .path_with_query
                        .clone())
                })?;
                Ok(Some(match p {
                    Some(s) => ComponentVal::some(ComponentVal::String(s)),
                    None => ComponentVal::none(),
                }))
            },
        )?;

        inst.func(
            "[method]request.set-path-with-query",
            ComponentFuncType::new(
                vec![
                    ("self".into(), ValType::Borrow(types.http_request)),
                    ("path-with-query".into(), ValType::option(ValType::String)),
                ],
                Some(ValType::result(None, None)),
            ),
            move |ctx, args| {
                let h = expect_borrow_handle(args.first(), types.http_request, "request")?;
                let val = match args.get(1) {
                    Some(ComponentVal::Option(None)) => None,
                    Some(ComponentVal::Option(Some(inner))) => {
                        let s = expect_string(Some(inner.as_ref()), "path-with-query")?;
                        if !is_valid_request_target(s) {
                            return Ok(Some(ComponentVal::err(None)));
                        }
                        Some(s.to_owned())
                    }
                    _ => {
                        return Err(component_err(ComponentError::canon(
                            "expected option<string> path-with-query",
                        )));
                    }
                };
                ctx.with_resources(|table| {
                    table
                        .get_host_payload_mut::<P3HttpRequest>(h)?
                        .path_with_query = val;
                    Ok(())
                })?;
                Ok(Some(ComponentVal::ok(None)))
            },
        )?;

        inst.func(
            "[method]request.get-scheme",
            ComponentFuncType::new(
                vec![("self".into(), ValType::Borrow(types.http_request))],
                Some(ValType::option(scheme_ty.clone())),
            ),
            move |ctx, args| {
                let h = expect_borrow_handle(args.first(), types.http_request, "request")?;
                let s = ctx.with_resources(|table| {
                    Ok(table.get_host_payload::<P3HttpRequest>(h)?.scheme.clone())
                })?;
                Ok(Some(match s {
                    Some(sc) => ComponentVal::some(scheme_str_to_val(&sc)),
                    None => ComponentVal::none(),
                }))
            },
        )?;

        inst.func(
            "[method]request.set-scheme",
            ComponentFuncType::new(
                vec![
                    ("self".into(), ValType::Borrow(types.http_request)),
                    ("scheme".into(), ValType::option(scheme_ty)),
                ],
                Some(ValType::result(None, None)),
            ),
            move |ctx, args| {
                let h = expect_borrow_handle(args.first(), types.http_request, "request")?;
                let val = match args.get(1) {
                    Some(ComponentVal::Option(None)) => None,
                    Some(ComponentVal::Option(Some(inner))) => {
                        let s = val_to_scheme_str(inner.as_ref())?;
                        if s.is_empty()
                            || !s.bytes().all(|b| {
                                b.is_ascii_alphanumeric() || matches!(b, b'+' | b'-' | b'.')
                            })
                        {
                            return Ok(Some(ComponentVal::err(None)));
                        }
                        Some(s)
                    }
                    _ => {
                        return Err(component_err(ComponentError::canon(
                            "expected option<scheme>",
                        )));
                    }
                };
                ctx.with_resources(|table| {
                    table.get_host_payload_mut::<P3HttpRequest>(h)?.scheme = val;
                    Ok(())
                })?;
                Ok(Some(ComponentVal::ok(None)))
            },
        )?;

        inst.func(
            "[method]request.get-authority",
            ComponentFuncType::new(
                vec![("self".into(), ValType::Borrow(types.http_request))],
                Some(ValType::option(ValType::String)),
            ),
            move |ctx, args| {
                let h = expect_borrow_handle(args.first(), types.http_request, "request")?;
                let a = ctx.with_resources(|table| {
                    Ok(table
                        .get_host_payload::<P3HttpRequest>(h)?
                        .authority
                        .clone())
                })?;
                Ok(Some(match a {
                    Some(s) => ComponentVal::some(ComponentVal::String(s)),
                    None => ComponentVal::none(),
                }))
            },
        )?;

        inst.func(
            "[method]request.set-authority",
            ComponentFuncType::new(
                vec![
                    ("self".into(), ValType::Borrow(types.http_request)),
                    ("authority".into(), ValType::option(ValType::String)),
                ],
                Some(ValType::result(None, None)),
            ),
            move |ctx, args| {
                let h = expect_borrow_handle(args.first(), types.http_request, "request")?;
                let val = match args.get(1) {
                    Some(ComponentVal::Option(None)) => None,
                    Some(ComponentVal::Option(Some(inner))) => {
                        let s = expect_string(Some(inner.as_ref()), "authority")?;
                        if !is_valid_authority(s) {
                            return Ok(Some(ComponentVal::err(None)));
                        }
                        Some(s.to_owned())
                    }
                    _ => {
                        return Err(component_err(ComponentError::canon(
                            "expected option<string> authority",
                        )));
                    }
                };
                ctx.with_resources(|table| {
                    table.get_host_payload_mut::<P3HttpRequest>(h)?.authority = val;
                    Ok(())
                })?;
                Ok(Some(ComponentVal::ok(None)))
            },
        )?;

        inst.func(
            "[method]request.get-headers",
            ComponentFuncType::new(
                vec![("self".into(), ValType::Borrow(types.http_request))],
                Some(ValType::Own(types.http_fields)),
            ),
            move |ctx, args| {
                let h = expect_borrow_handle(args.first(), types.http_request, "request")?;
                let out_h = ctx.with_resources(|table| {
                    let entries = table.get_host_payload::<P3HttpRequest>(h)?.headers.clone();
                    table.new_host_own(
                        types.http_fields,
                        P3HttpFields {
                            entries,
                            immutable: true,
                            max_headers: max_h,
                            max_header_bytes: max_hb,
                        },
                    )
                })?;
                Ok(Some(ComponentVal::Own(out_h)))
            },
        )?;

        // `[static]request.consume-body`
        let req_consume_done_ty = done_fut_ty.clone();
        let req_consume_tr_ty = trailers_fut_ty.clone();
        let req_consume_tr_val_ty = ValType::result(
            Some(ValType::option(ValType::Own(types.http_fields))),
            Some(http_err_ty.clone()),
        );
        inst.func(
            "[static]request.consume-body",
            ComponentFuncType::new(
                vec![
                    ("this".into(), ValType::Own(types.http_request)),
                    ("res".into(), req_consume_done_ty),
                ],
                Some(ValType::Tuple(vec![
                    ValType::stream(Some(ValType::U8)),
                    req_consume_tr_ty,
                ])),
            ),
            move |ctx, args| {
                let req_h = expect_own_handle(args.first(), types.http_request, "request")?;
                let res_fut = expect_future(args.get(1), "res")?;
                let async_state = require_async_state(ctx.resources())?;
                {
                    let mut ag = async_state.lock().map_err(|_| {
                        component_err(ComponentError::resource("async state lock poisoned"))
                    })?;
                    let _ = ag.future_drop_readable(res_fut);
                }
                let (contents, trailers, done_w) = ctx.with_resources(|table| {
                    let req = table.get_host_payload_mut::<P3HttpRequest>(req_h)?;
                    let pair = (req.contents.take(), req.trailers.take(), req.done_w.take());
                    let _ = table.drop_handle(req_h.type_id, req_h.table_id)?;
                    Ok(pair)
                })?;
                if let Some(dw) = done_w
                    && let Ok(mut ag) = async_state.lock()
                {
                    let _ = ag.future_write(dw, Some(ComponentVal::ok(None)));
                    let _ = ag.future_drop_writable(dw);
                }
                let sr = match contents {
                    Some(s) => s,
                    None => {
                        let mut ag = async_state.lock().map_err(|_| {
                            component_err(ComponentError::resource("async state lock poisoned"))
                        })?;
                        let (sr, sw) = ag.stream_new(Some(ValType::U8)).map_err(component_err)?;
                        let _ = ag.stream_drop_writable(sw);
                        sr
                    }
                };
                let tr = match trailers {
                    Some(t) => t,
                    None => {
                        let mut ag = async_state.lock().map_err(|_| {
                            component_err(ComponentError::resource("async state lock poisoned"))
                        })?;
                        let (fr, fw) = ag
                            .future_new(Some(req_consume_tr_val_ty.clone()))
                            .map_err(component_err)?;
                        let _ =
                            ag.future_write(fw, Some(ComponentVal::ok(Some(ComponentVal::none()))));
                        let _ = ag.future_drop_writable(fw);
                        fr
                    }
                };
                Ok(Some(ComponentVal::Tuple(vec![
                    ComponentVal::Stream(sr),
                    ComponentVal::Future(tr),
                ])))
            },
        )?;

        // --- `response` ---
        let resp_done_ty = done_fut_ty.clone();
        let resp_err_ty = http_err_ty.clone();
        inst.func(
            "[static]response.new",
            ComponentFuncType::new(
                vec![
                    ("headers".into(), ValType::Own(types.http_fields)),
                    (
                        "contents".into(),
                        ValType::option(ValType::stream(Some(ValType::U8))),
                    ),
                    ("trailers".into(), trailers_fut_ty.clone()),
                ],
                Some(ValType::Tuple(vec![
                    ValType::Own(types.http_response),
                    resp_done_ty,
                ])),
            ),
            move |ctx, args| {
                let headers_h = expect_own_handle(args.first(), types.http_fields, "fields")?;
                let contents = match args.get(1) {
                    Some(ComponentVal::Option(None)) => None,
                    Some(ComponentVal::Option(Some(inner))) => {
                        Some(expect_stream(Some(inner.as_ref()), "contents")?)
                    }
                    _ => {
                        return Err(component_err(ComponentError::canon(
                            "expected option<stream<u8>> contents",
                        )));
                    }
                };
                let trailers = expect_future(args.get(2), "trailers")?;
                let async_state = require_async_state(ctx.resources())?;

                let headers = ctx.with_resources(|table| {
                    let entries = table
                        .get_host_payload::<P3HttpFields>(headers_h)?
                        .entries
                        .clone();
                    let _ = table.drop_handle(headers_h.type_id, headers_h.table_id)?;
                    Ok(entries)
                })?;

                let (done_r, done_w) = async_state
                    .lock()
                    .map_err(|_| {
                        component_err(ComponentError::resource("async state lock poisoned"))
                    })?
                    .future_new(Some(ValType::result(None, Some(resp_err_ty.clone()))))
                    .map_err(component_err)?;

                let resp = P3HttpResponse {
                    status: 200,
                    headers,
                    body_bytes: None,
                    body_stream: contents,
                    trailers_data: None,
                    trailers_future: Some(trailers),
                    done_w: Some(done_w),
                    async_state: Some(Arc::downgrade(&async_state)),
                };
                let resp_h =
                    ctx.with_resources(|table| table.new_host_own(types.http_response, resp))?;
                Ok(Some(ComponentVal::Tuple(vec![
                    ComponentVal::Own(resp_h),
                    ComponentVal::Future(done_r),
                ])))
            },
        )?;

        inst.func(
            "[method]response.get-status-code",
            ComponentFuncType::new(
                vec![("self".into(), ValType::Borrow(types.http_response))],
                Some(ValType::U16),
            ),
            move |ctx, args| {
                let h = expect_borrow_handle(args.first(), types.http_response, "response")?;
                let status = ctx.with_resources(|table| {
                    Ok(table.get_host_payload::<P3HttpResponse>(h)?.status)
                })?;
                Ok(Some(ComponentVal::U16(status)))
            },
        )?;

        inst.func(
            "[method]response.set-status-code",
            ComponentFuncType::new(
                vec![
                    ("self".into(), ValType::Borrow(types.http_response)),
                    ("status-code".into(), ValType::U16),
                ],
                Some(ValType::result(None, None)),
            ),
            move |ctx, args| {
                let h = expect_borrow_handle(args.first(), types.http_response, "response")?;
                let status = expect_u16(args.get(1), "status-code")?;
                if !(100..=599).contains(&status) {
                    return Ok(Some(ComponentVal::err(None)));
                }
                ctx.with_resources(|table| {
                    table.get_host_payload_mut::<P3HttpResponse>(h)?.status = status;
                    Ok(())
                })?;
                Ok(Some(ComponentVal::ok(None)))
            },
        )?;

        inst.func(
            "[method]response.get-headers",
            ComponentFuncType::new(
                vec![("self".into(), ValType::Borrow(types.http_response))],
                Some(ValType::Own(types.http_fields)),
            ),
            move |ctx, args| {
                let h = expect_borrow_handle(args.first(), types.http_response, "response")?;
                let out_h = ctx.with_resources(|table| {
                    let entries = table.get_host_payload::<P3HttpResponse>(h)?.headers.clone();
                    table.new_host_own(
                        types.http_fields,
                        P3HttpFields {
                            entries,
                            immutable: true,
                            max_headers: max_h,
                            max_header_bytes: max_hb,
                        },
                    )
                })?;
                Ok(Some(ComponentVal::Own(out_h)))
            },
        )?;

        // `[static]response.consume-body`
        let trailers_val_ty = ValType::result(
            Some(ValType::option(ValType::Own(types.http_fields))),
            Some(http_err_ty.clone()),
        );
        inst.func(
            "[static]response.consume-body",
            ComponentFuncType::new(
                vec![
                    ("this".into(), ValType::Own(types.http_response)),
                    ("res".into(), done_fut_ty),
                ],
                Some(ValType::Tuple(vec![
                    ValType::stream(Some(ValType::U8)),
                    trailers_fut_ty,
                ])),
            ),
            move |ctx, args| {
                let resp_h = expect_own_handle(args.first(), types.http_response, "response")?;
                let res_fut = expect_future(args.get(1), "res")?;
                let async_state = require_async_state(ctx.resources())?;

                // Drop caller's result future handle cleanly.
                {
                    let mut ag = async_state.lock().map_err(|_| {
                        component_err(ComponentError::resource("async state lock poisoned"))
                    })?;
                    let _ = ag.future_drop_readable(res_fut);
                }

                let (body_bytes, body_stream, trailers_data, trailers_future, done_w) = ctx
                    .with_resources(|table| {
                        let resp = table.get_host_payload_mut::<P3HttpResponse>(resp_h)?;
                        let data = (
                            resp.body_bytes.take(),
                            resp.body_stream.take(),
                            resp.trailers_data.take(),
                            resp.trailers_future.take(),
                            resp.done_w.take(),
                        );
                        let _ = table.drop_handle(resp_h.type_id, resp_h.table_id)?;
                        Ok(data)
                    })?;

                if let Some(dw) = done_w
                    && let Ok(mut ag) = async_state.lock()
                {
                    let _ = ag.future_write(dw, Some(ComponentVal::ok(None)));
                    let _ = ag.future_drop_writable(dw);
                }

                // Case A: guest-constructed response carrying pre-existing stream & trailers future.
                if let (Some(sr), Some(tr)) = (body_stream, trailers_future) {
                    return Ok(Some(ComponentVal::Tuple(vec![
                        ComponentVal::Stream(sr),
                        ComponentVal::Future(tr),
                    ])));
                }
                if let Some(sr) = body_stream
                    && let Ok(mut ag) = async_state.lock()
                {
                    let _ = ag.stream_drop_readable(sr);
                }
                if let Some(tf) = trailers_future
                    && let Ok(mut ag) = async_state.lock()
                {
                    let _ = ag.future_drop_readable(tf);
                }

                // Case B: outbound HTTP response delivered by `wasi:http/client@0.3.0::send`.
                let trailers_completion = if let Some(tr_entries) = trailers_data {
                    let tr_h = ctx.with_resources(|table| {
                        table.new_host_own(
                            types.http_fields,
                            P3HttpFields {
                                entries: tr_entries,
                                immutable: true,
                                max_headers: max_h,
                                max_header_bytes: max_hb,
                            },
                        )
                    })?;
                    ComponentVal::ok(Some(ComponentVal::some(ComponentVal::Own(tr_h))))
                } else {
                    ComponentVal::ok(Some(ComponentVal::none()))
                };

                let (sr, fr) = create_populated_byte_stream_and_future(
                    &async_state,
                    trailers_val_ty.clone(),
                    body_bytes.unwrap_or_default(),
                    trailers_completion,
                )?;
                Ok(Some(ComponentVal::Tuple(vec![
                    ComponentVal::Stream(sr),
                    ComponentVal::Future(fr),
                ])))
            },
        )?;
    }

    // `wasi:http/client@0.3.0::send`
    {
        let inst = linker.instance(WASI_P3_HTTP_CLIENT);
        inst.func_async(
            "send",
            ComponentFuncType::new_async(
                vec![("request".into(), ValType::Own(types.http_request))],
                Some(ValType::result(
                    Some(ValType::Own(types.http_response)),
                    Some(http_err_ty),
                )),
            ),
            move |ctx, args| {
                let cfg = cfg.clone();
                let inflight = Arc::clone(&inflight);
                Box::pin(async move {
                    let req_h = expect_own_handle(args.first(), types.http_request, "request")?;
                    let async_state = require_async_state(ctx.resources())?;

                    // Extract and remove the request resource immediately.
                    let req = ctx.with_resources(|table| {
                        let r = table.get_host_payload_mut::<P3HttpRequest>(req_h)?;
                        let extracted = (
                            r.method.clone(),
                            r.scheme.clone(),
                            r.authority.clone(),
                            r.path_with_query.clone(),
                            r.headers.clone(),
                            r.contents.take(),
                            r.trailers.take(),
                            r.done_w.take(),
                            r.options.clone(),
                        );
                        let _ = table.drop_handle(req_h.type_id, req_h.table_id)?;
                        Ok(extracted)
                    })?;
                    let (
                        method,
                        scheme_opt,
                        authority_opt,
                        path_opt,
                        mut headers,
                        contents_opt,
                        trailers_opt,
                        done_w_opt,
                        req_opts,
                    ) = req;

                    let resolve_req_done = |err: Option<&HttpErrorCode>| {
                        if let Some(dw) = done_w_opt
                            && let Ok(mut ag) = async_state.lock()
                        {
                            let val = match err {
                                None => ComponentVal::ok(None),
                                Some(code) => ComponentVal::err(Some(code.to_val())),
                            };
                            let _ = ag.future_write(dw, Some(val));
                            let _ = ag.future_drop_writable(dw);
                        }
                    };
                    let cleanup_req_handles = |contents: Option<u32>, trailers: Option<u32>| {
                        if let Ok(mut ag) = async_state.lock() {
                            if let Some(s) = contents {
                                let _ = ag.stream_drop_readable(s);
                            }
                            if let Some(t) = trailers {
                                let _ = ag.future_drop_readable(t);
                            }
                        }
                    };

                    let _inflight_guard =
                        match try_acquire_inflight(&inflight, cfg.max_inflight_http_requests) {
                            Some(g) => g,
                            None => {
                                cleanup_req_handles(contents_opt, trailers_opt);
                                let err = HttpErrorCode::ConnectionLimitReached;
                                resolve_req_done(Some(&err));
                                return Ok((ctx, Some(ComponentVal::err(Some(err.to_val())))));
                            }
                        };

                    let scheme = scheme_opt.unwrap_or_else(|| "http".to_owned());
                    let is_https = if scheme.eq_ignore_ascii_case("http") {
                        false
                    } else if scheme.eq_ignore_ascii_case("https") {
                        true
                    } else {
                        cleanup_req_handles(contents_opt, trailers_opt);
                        let err = HttpErrorCode::HttpRequestUriInvalid;
                        resolve_req_done(Some(&err));
                        return Ok((ctx, Some(ComponentVal::err(Some(err.to_val())))));
                    };

                    let Some(authority) = authority_opt else {
                        cleanup_req_handles(contents_opt, trailers_opt);
                        let err = HttpErrorCode::HttpRequestUriInvalid;
                        resolve_req_done(Some(&err));
                        return Ok((ctx, Some(ComponentVal::err(Some(err.to_val())))));
                    };
                    let default_port = if is_https { 443 } else { 80 };
                    let (host, port) = match parse_authority(&authority, default_port) {
                        Ok(hp) => hp,
                        Err(err) => {
                            cleanup_req_handles(contents_opt, trailers_opt);
                            resolve_req_done(Some(&err));
                            return Ok((ctx, Some(ComponentVal::err(Some(err.to_val())))));
                        }
                    };

                    if !cfg.net_policy.permits_host_port(&host, port) {
                        cleanup_req_handles(contents_opt, trailers_opt);
                        let err = HttpErrorCode::HttpRequestDenied;
                        resolve_req_done(Some(&err));
                        return Ok((ctx, Some(ComponentVal::err(Some(err.to_val())))));
                    }

                    // Drain optional request body stream cooperatively.
                    let body = if let Some(sr) = contents_opt {
                        match read_all_bytes_from_stream_async(
                            Arc::clone(&async_state),
                            sr,
                            cfg.max_http_body_bytes,
                        )
                        .await?
                        {
                            Ok(bytes) => bytes,
                            Err(limit) => {
                                cleanup_req_handles(None, trailers_opt);
                                let err = HttpErrorCode::HttpRequestBodySize(Some(limit as u64));
                                resolve_req_done(Some(&err));
                                return Ok((ctx, Some(ComponentVal::err(Some(err.to_val())))));
                            }
                        }
                    } else {
                        Vec::new()
                    };

                    // Drop caller's trailers readable handle (or consume ready trailers if provided).
                    let req_trailers: Option<Vec<(String, Vec<u8>)>> = if let Some(tf) =
                        trailers_opt
                    {
                        let read_res = {
                            let mut ag = async_state.lock().map_err(|_| {
                                component_err(ComponentError::resource("async state lock poisoned"))
                            })?;
                            let (code, val) = ag.future_read(tf).map_err(component_err)?;
                            if AsyncResultCode::is_blocked(code) {
                                let _ = ag.future_cancel_read(tf);
                            }
                            let _ = ag.future_drop_readable(tf);
                            val
                        };
                        if let Some(ComponentVal::Result(Ok(Some(inner)))) = read_res
                            && let ComponentVal::Option(Some(h_val)) = *inner
                            && let ComponentVal::Own(fh) = *h_val
                        {
                            ctx.with_resources(|table| {
                                let entries =
                                    table.get_host_payload::<P3HttpFields>(fh)?.entries.clone();
                                let _ = table.drop_handle(fh.type_id, fh.table_id)?;
                                Ok(Some(entries))
                            })?
                        } else {
                            None
                        }
                    } else {
                        None
                    };

                    // Resolve host addresses asynchronously and re-verify against WasiNetPolicy
                    // (DNS rebinding defense).
                    let resolved_ips: Vec<IpAddr> = if let Ok(ip) = host.parse::<IpAddr>() {
                        if !cfg
                            .net_policy
                            .permits_socket_addr(SocketAddr::new(ip, port))
                        {
                            let err = HttpErrorCode::DestinationIpProhibited;
                            resolve_req_done(Some(&err));
                            return Ok((ctx, Some(ComponentVal::err(Some(err.to_val())))));
                        }
                        vec![ip]
                    } else {
                        match AsyncResolveFuture::start(host.clone(), cfg.net_policy.clone()).await
                        {
                            Ok(ips) => {
                                let allowed: Vec<IpAddr> = ips
                                    .into_iter()
                                    .filter(|&ip| {
                                        cfg.net_policy
                                            .permits_socket_addr(SocketAddr::new(ip, port))
                                    })
                                    .collect();
                                if allowed.is_empty() {
                                    let err = HttpErrorCode::DestinationIpProhibited;
                                    resolve_req_done(Some(&err));
                                    return Ok((ctx, Some(ComponentVal::err(Some(err.to_val())))));
                                }
                                allowed
                            }
                            Err(_) => {
                                let err = HttpErrorCode::DestinationNotFound;
                                resolve_req_done(Some(&err));
                                return Ok((ctx, Some(ComponentVal::err(Some(err.to_val())))));
                            }
                        }
                    };
                    let addrs: Vec<SocketAddr> = resolved_ips
                        .into_iter()
                        .map(|ip| SocketAddr::new(ip, port))
                        .collect();

                    if !headers
                        .iter()
                        .any(|(k, _)| k.eq_ignore_ascii_case("connection"))
                    {
                        headers.push(("connection".to_owned(), b"close".to_vec()));
                    }
                    let target = path_opt.unwrap_or_else(|| "/".to_owned());
                    let wire_req = match serialize_http1_request(
                        &method,
                        &target,
                        &authority,
                        &headers,
                        &body,
                        req_trailers.as_deref(),
                    ) {
                        Ok(w) => w,
                        Err(err) => {
                            resolve_req_done(Some(&err));
                            return Ok((ctx, Some(ComponentVal::err(Some(err.to_val())))));
                        }
                    };

                    let connect_timeout = req_opts
                        .connect_timeout_ns
                        .map(Duration::from_nanos)
                        .unwrap_or(cfg.connect_timeout)
                        .min(cfg.connect_timeout);
                    let io_timeout = req_opts
                        .first_byte_timeout_ns
                        .or(req_opts.between_bytes_timeout_ns)
                        .map(Duration::from_nanos)
                        .unwrap_or(cfg.io_timeout)
                        .min(cfg.io_timeout);
                    let is_head = method == "HEAD";

                    let outcome = if is_https {
                        #[cfg(feature = "tls")]
                        {
                            execute_http1_tls_async(
                                host,
                                addrs,
                                wire_req,
                                is_head,
                                connect_timeout,
                                io_timeout,
                                cfg.clone(),
                            )
                            .await
                        }
                        #[cfg(not(feature = "tls"))]
                        {
                            Err(HttpErrorCode::TlsProtocolError)
                        }
                    } else {
                        execute_http1_plain_async(
                            addrs,
                            wire_req,
                            is_head,
                            connect_timeout,
                            io_timeout,
                            cfg.max_http_headers,
                            cfg.max_http_header_bytes,
                            cfg.max_http_body_bytes,
                        )
                        .await
                    };

                    match outcome {
                        Ok((resp, resp_trailers)) => {
                            resolve_req_done(None);
                            let p3_resp = P3HttpResponse {
                                status: resp.status,
                                headers: resp.headers,
                                body_bytes: Some(resp.body),
                                body_stream: None,
                                trailers_data: resp_trailers,
                                trailers_future: None,
                                done_w: None,
                                async_state: Some(Arc::downgrade(&async_state)),
                            };
                            let resp_h = ctx.with_resources(|table| {
                                table.new_host_own(types.http_response, p3_resp)
                            })?;
                            Ok((ctx, Some(ComponentVal::ok(Some(ComponentVal::Own(resp_h))))))
                        }
                        Err(err) => {
                            resolve_req_done(Some(&err));
                            Ok((ctx, Some(ComponentVal::err(Some(err.to_val())))))
                        }
                    }
                })
            },
        )?;
    }

    Ok(())
}
