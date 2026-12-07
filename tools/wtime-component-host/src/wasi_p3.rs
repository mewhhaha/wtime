//! Native WASI Preview 3 (`0.3.0`) host interface implementations built directly on
//! [`wtime_wasi_host::WasiHostCtx`], [`crate::AsyncComponentRuntime`] / [`OsReactor`], and
//! Component Model Async (`0.3`) native `stream<T>` / `future<T>` handles ([`AsyncStateTable`]).
//!
//! Wires real WASI `0.3.0` host interfaces onto a [`NativeComponentLinker`]:
//! - `wasi:clocks/types@0.3.0`
//! - `wasi:clocks/monotonic-clock@0.3.0` (cooperative `wait-for` / `wait-until` on the
//!   `BinaryHeap` timer wheel with zero spawned threads)
//! - `wasi:clocks/system-clock@0.3.0`
//! - `wasi:random/random@0.3.0`, `wasi:random/insecure@0.3.0`, `wasi:random/insecure-seed@0.3.0`
//! - `wasi:cli/types@0.3.0`, `wasi:cli/environment@0.3.0`, `wasi:cli/exit@0.3.0`,
//!   `wasi:cli/stdin@0.3.0`, `wasi:cli/stdout@0.3.0`, `wasi:cli/stderr@0.3.0`,
//!   `wasi:cli/terminal-{input,output,stdin,stdout,stderr}@0.3.0` (native WASI 0.3
//!   `stream<u8>` + `future<result<_, error-code>>` stdio streaming)
//! - `wasi:filesystem/types@0.3.0`, `wasi:filesystem/preopens@0.3.0` (OS handle-relative confined
//!   preopens via [`WasiHostCtx`] with native `stream<u8>` and `stream<directory-entry>`)
//! - `wasi:sockets/types@0.3.0`, `wasi:sockets/ip-name-lookup@0.3.0` (capability-gated via
//!   [`WasiNetPolicy`], cooperative TCP `connect`/`send`/`receive`/`listen` and UDP `send`/`receive`
//!   over [`OsReactor`])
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

use std::cell::Cell;
use std::collections::{HashMap, VecDeque};
use std::future::Future;
use std::io::{self, Cursor, IsTerminal, Read, Write};
use std::net::{
    IpAddr, Ipv4Addr, Ipv6Addr, Shutdown, SocketAddr, TcpListener, TcpStream, ToSocketAddrs,
    UdpSocket,
};
use std::pin::Pin;
use std::rc::Rc;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Condvar, Mutex, OnceLock, Weak};
use std::task::{Context, Poll, Wake, Waker};
use std::thread;
use std::time::{Duration, Instant};

use wtime_aot_host::{
    AsContextMut, Config as AotConfig, Engine as AotEngine, Extern, Func, Linker as CoreLinker,
    Memory, MemoryType, Result, Store, StoreContextMut, Val,
};
use wtime_component::{
    AsyncEventCode, AsyncResultCode, AsyncStateTable, ComponentError, ComponentErrorKind,
    ComponentFuncType, ComponentType, ComponentVal, HOST_ASYNC_INSTANCE_ID, ResourceHandle,
    ResourceTable, ResourceTypeId, ValType, VariantCase, WaitableEvent, fresh_resource_type_id,
};
use wtime_wasi_host::{
    ClockId, DirReadCursor, Errno, OsReactor, ReactorEvent, ReactorInterest, ReactorToken,
    WASI_SNAPSHOT_PREVIEW1, WasiExit, WasiHostCtx, WasiHostCtxBuilder,
    add_to_linker as add_wasi_p1_to_linker, fdflags, fstflags, lookupflags, poll as p1_poll,
    rights,
};

use crate::async_rt::{
    AsyncComponentRuntime, ComponentCallAsync, ReactorIoGuard, TimerRegistration,
    register_current_tcp_stream, register_current_udp_socket, sleep_until,
};
use crate::canon::{async_state_for_resources, register_resource_async_state};
use crate::http2::{
    H2BodySender, H2ErrorCode, H2Header, H2ResponseHead, H2ResponseSender, H2SendCompletion,
    H2ServerConn, H2Transport,
};
#[cfg(feature = "tls")]
use crate::http2::{H2ClientConn, H2ClientPool, H2Config};
use crate::instance::{
    NativeComponent, NativeComponentFunc, NativeComponentInstance, NativeComponentInstancePre,
};
use crate::linker::{NativeComponentLinker, NativeHostCallContext};
use crate::resource::{NativeResourceDestructor, component_err};
use crate::wasi_http::{
    ActiveConnGuard, AsyncAcceptFuture, AsyncDrainConnectionsFuture, AsyncDrainIncomingBodyFuture,
    AsyncServerConn, DriveH2WithShutdownFuture, EpochRequestGuard, EpochTimeoutFuture,
    H2IncomingPump, H2IncomingPumpStep, HttpConnectionPool, HttpErrorCode, HttpRequest,
    HttpResponse, HttpServerConfig, IncomingBodyDecoder, IncomingPumpStep,
    MAX_UNCONSUMED_DRAIN_BYTES, PlaintextSniffResult, ReadRequestHeadOutcome, RequestMetricsGuard,
    STREAM_BODY_HIGH_WATER, ServerControl, ServerEpochTicker, SharedServerCoordinator,
    SharedTlsServerConfig, StreamingIncomingBodyState, StreamingResponseMode, TakeTrailersOutcome,
    WorkerAcceptSource, connection_header_tokens, emit_request_metrics, h2_headers_byte_size,
    h2_request_head_to_wasi, h2_server_config_from, http_error_code_type, http_error_code_type_ref,
    is_valid_http_header_name, is_valid_http_header_value, min_instant,
    parse_explicit_content_length_from_h2, parse_http1_response, run_http_server_workers,
    sanitize_wasi_headers_for_h2, sanitize_wasi_trailers_for_h2, send_h2_error_response,
    send_h2_error_response_sync, serialize_error_response, serialize_http1_request,
    serialize_http1_response_with_options, serialize_streaming_response_head,
    validate_server_config_on_engine, validate_trailer_fields,
};
#[cfg(feature = "tls")]
use crate::wasi_http::{
    build_tls_client_config_with_alpn, execute_h2_outbound_on_conn, map_tls_handshake_io_error,
};
use crate::wasi_net::{SocketQuota, SocketSlotGuard, WasiNetPolicy, WasiP2Config};

// -----------------------------------------------------------------------------
// Canonical WASI Preview 3 (`0.3.0`) Interface Name Constants
// -----------------------------------------------------------------------------

/// Interface name for `wasi:clocks/types@0.3.0`.
pub const WASI_P3_CLOCKS_TYPES: &str = "wasi:clocks/types@0.3.0";
/// Interface name for `wasi:clocks/monotonic-clock@0.3.0`.
pub const WASI_P3_CLOCKS_MONOTONIC: &str = "wasi:clocks/monotonic-clock@0.3.0";
/// Interface name for `wasi:clocks/system-clock@0.3.0`.
pub const WASI_P3_CLOCKS_SYSTEM: &str = "wasi:clocks/system-clock@0.3.0";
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
/// Interface name for `wasi:cli/terminal-input@0.3.0`.
pub const WASI_P3_CLI_TERMINAL_INPUT: &str = "wasi:cli/terminal-input@0.3.0";
/// Interface name for `wasi:cli/terminal-output@0.3.0`.
pub const WASI_P3_CLI_TERMINAL_OUTPUT: &str = "wasi:cli/terminal-output@0.3.0";
/// Interface name for `wasi:cli/terminal-stdin@0.3.0`.
pub const WASI_P3_CLI_TERMINAL_STDIN: &str = "wasi:cli/terminal-stdin@0.3.0";
/// Interface name for `wasi:cli/terminal-stdout@0.3.0`.
pub const WASI_P3_CLI_TERMINAL_STDOUT: &str = "wasi:cli/terminal-stdout@0.3.0";
/// Interface name for `wasi:cli/terminal-stderr@0.3.0`.
pub const WASI_P3_CLI_TERMINAL_STDERR: &str = "wasi:cli/terminal-stderr@0.3.0";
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
/// Interface name for `wasi:http/handler@0.3.0`.
pub const WASI_P3_HTTP_HANDLER: &str = "wasi:http/handler@0.3.0";

const IO_CHUNK_BYTES: usize = 64 * 1024;
const STREAM_CHUNK_ITEMS: usize = 16 * 1024;
const MAX_RANDOM_BYTES: usize = 16 * 1024 * 1024;
const MAX_UDP_DATAGRAM_BYTES: usize = 65_507;
const DIR_READDIR_CHUNK_BYTES: usize = 4 * 1024;
const DIR_READDIR_MAX_ENTRIES: usize = 64;
const INITIAL_SCRATCH_PAGES: u32 = 4;
const MAX_SCRATCH_PAGES: u32 = 16;
const MAX_SCRATCH_BYTES: usize = (MAX_SCRATCH_PAGES as usize) * 65_536;

type GetWasiCtx<T> = Arc<dyn Fn(&mut T) -> &mut WasiHostCtx + Send + Sync>;

/// Nominal resource type IDs allocated and registered for WASI Preview 3 (`0.3.0`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct WasiP3Types {
    /// `wasi:cli/terminal-input@0.3.0::terminal-input`
    pub terminal_input: ResourceTypeId,
    /// `wasi:cli/terminal-output@0.3.0::terminal-output`
    pub terminal_output: ResourceTypeId,
    /// `wasi:filesystem/types@0.3.0::descriptor`
    pub descriptor: ResourceTypeId,
    /// `wasi:sockets/types@0.3.0::tcp-socket`
    pub tcp_socket: ResourceTypeId,
    /// `wasi:sockets/types@0.3.0::udp-socket`
    pub udp_socket: ResourceTypeId,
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
            terminal_input: fresh_resource_type_id(),
            terminal_output: fresh_resource_type_id(),
            descriptor: fresh_resource_type_id(),
            tcp_socket: fresh_resource_type_id(),
            udp_socket: fresh_resource_type_id(),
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
            guard
                .stream_read_bytes(readable, cap)
                .map_err(component_err)?
        };
        let (code, bytes) = step;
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
                            .stream_take_delivered_bytes(readable)
                            .map_err(component_err)?
                    };
                    return Ok(Some(delivered));
                }
                let status = AsyncResultCode::status(ev.payload);
                if status == AsyncResultCode::DROPPED || status == AsyncResultCode::CANCELLED {
                    return Ok(None);
                }
            }
            continue;
        }
        if !bytes.is_empty() {
            return Ok(Some(bytes));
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

/// RAII cleanup guard for a host-owned readable future handle and optional temporary waitable set.
struct HostFutureReaderGuard {
    async_state: Arc<Mutex<AsyncStateTable>>,
    readable: Option<u32>,
    waitable_set: Option<u32>,
    joined: bool,
    pending_read: bool,
}

impl HostFutureReaderGuard {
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
                let _ = guard.future_cancel_read(r);
                self.pending_read = false;
            }
            if self.joined {
                let _ = guard.waitable_join(r, 0);
                self.joined = false;
            }
            let _ = guard.future_drop_readable(r);
        }
        if let Some(set) = self.waitable_set.take() {
            let _ = guard.waitable_set_drop(set);
        }
    }
}

impl Drop for HostFutureReaderGuard {
    fn drop(&mut self) {
        self.cleanup();
    }
}

/// Cooperatively awaits a host-owned `future<T>` handle, returning `Ok(Some(val))` on completion
/// or `Ok(None)` if the writable end was dropped without writing.
async fn read_future_async(
    async_state: Arc<Mutex<AsyncStateTable>>,
    readable: u32,
) -> Result<Option<ComponentVal>> {
    let mut reader = HostFutureReaderGuard::new(async_state, readable);
    let step = {
        let mut guard = reader
            .async_state
            .lock()
            .map_err(|_| component_err(ComponentError::resource("async state lock poisoned")))?;
        guard.future_read(readable).map_err(component_err)?
    };
    let (code, val) = step;
    if !AsyncResultCode::is_blocked(code) {
        reader.finish();
        return Ok(val);
    }
    reader.pending_read = true;
    let set = reader.ensure_waitable_set()?;
    loop {
        let ev = HostWaitableReadyFuture::new(Arc::clone(&reader.async_state), set).await?;
        if ev.code == AsyncEventCode::FutureRead {
            reader.pending_read = false;
            let status = AsyncResultCode::status(ev.payload);
            let out = if status == AsyncResultCode::COMPLETED {
                let mut guard = reader.async_state.lock().map_err(|_| {
                    component_err(ComponentError::resource("async state lock poisoned"))
                })?;
                guard
                    .future_take_delivered(readable)
                    .map_err(component_err)?
            } else {
                None
            };
            reader.finish();
            return Ok(out);
        }
    }
}

fn alloc_completion_future(guard: &mut AsyncStateTable, elem_ty: ValType) -> Result<(u32, u32)> {
    alloc_completion_future_arc(guard, Arc::new(elem_ty))
}

fn alloc_completion_future_arc(
    guard: &mut AsyncStateTable,
    elem_ty: Arc<ValType>,
) -> Result<(u32, u32)> {
    match guard.future_new_reserved_arc_in(HOST_ASYNC_INSTANCE_ID, Some(Arc::clone(&elem_ty))) {
        Ok(pair) => Ok(pair),
        Err(err) if err.kind == ComponentErrorKind::LimitExceeded => guard
            .future_new_arc_in(HOST_ASYNC_INSTANCE_ID, Some(elem_ty))
            .map_err(component_err),
        Err(err) => Err(component_err(err)),
    }
}

fn write_future_reliably_on_thread(
    weak_table: &Weak<Mutex<AsyncStateTable>>,
    fut_w: u32,
    val: ComponentVal,
    notify: &Arc<CondvarWaker>,
) {
    let waker = Waker::from(Arc::clone(notify));
    let mut buf_tok: Option<u64> = None;
    loop {
        let Some(table) = weak_table.upgrade() else {
            return;
        };
        let wait_needed = {
            let Ok(mut guard) = table.lock() else {
                return;
            };
            if let Some(tok) = buf_tok.take() {
                guard.unregister_buffer_waker(tok);
            }
            if !guard.future_has_readable(fut_w).unwrap_or(false) {
                let _ = guard.future_drop_writable(fut_w);
                return;
            }
            match guard.future_write(fut_w, Some(val.clone())) {
                Ok(_) => {
                    let _ = guard.future_drop_writable(fut_w);
                    return;
                }
                Err(e) if e.kind == ComponentErrorKind::LimitExceeded => {
                    buf_tok = Some(guard.register_buffer_waker(waker.clone()));
                    true
                }
                Err(_) => {
                    let _ = guard.future_drop_writable(fut_w);
                    return;
                }
            }
        };
        if wait_needed {
            notify.wait_timeout(Duration::from_millis(25));
        }
    }
}

fn write_future_reliably_sync(
    async_state: &Arc<Mutex<AsyncStateTable>>,
    fut_w: u32,
    val: ComponentVal,
) {
    let needs_retry = {
        let Ok(mut guard) = async_state.lock() else {
            return;
        };
        if !guard.future_has_readable(fut_w).unwrap_or(false) {
            let _ = guard.future_drop_writable(fut_w);
            return;
        }
        match guard.future_write(fut_w, Some(val.clone())) {
            Ok(_) => {
                let _ = guard.future_drop_writable(fut_w);
                false
            }
            Err(e) if e.kind == ComponentErrorKind::LimitExceeded => true,
            Err(_) => {
                let _ = guard.future_drop_writable(fut_w);
                false
            }
        }
    };
    if needs_retry {
        let weak_table = Arc::downgrade(async_state);
        thread::spawn(move || {
            let notify = CondvarWaker::new();
            write_future_reliably_on_thread(&weak_table, fut_w, val, &notify);
        });
    }
}

fn collect_own_handles(val: &ComponentVal, out: &mut Vec<ResourceHandle>) {
    match val {
        ComponentVal::Own(h) => out.push(*h),
        ComponentVal::List(items) | ComponentVal::Tuple(items) => {
            for it in items {
                collect_own_handles(it, out);
            }
        }
        ComponentVal::Record(fields) => {
            for (_, fv) in fields {
                collect_own_handles(fv, out);
            }
        }
        ComponentVal::Variant {
            payload: Some(inner),
            ..
        }
        | ComponentVal::Option(Some(inner))
        | ComponentVal::Result(Ok(Some(inner)) | Err(Some(inner))) => {
            collect_own_handles(inner, out);
        }
        _ => {}
    }
}

fn drop_undelivered_resources(weak_res: &Weak<Mutex<ResourceTable>>, items: Vec<ComponentVal>) {
    let mut handles = Vec::new();
    for item in items {
        collect_own_handles(&item, &mut handles);
    }
    if handles.is_empty() {
        return;
    }
    let Some(res_table) = weak_res.upgrade() else {
        return;
    };
    let mut pending_dtors = Vec::with_capacity(handles.len());
    if let Ok(mut rguard) = res_table.lock() {
        for h in handles {
            if let Ok(Some(dtor)) = rguard.drop_handle(h.type_id, h.table_id) {
                pending_dtors.push(dtor);
            }
        }
    }
    for dtor in pending_dtors {
        let _ = dtor.invoke_host_or_into_guest();
    }
}

/// Feeds a sequence of [`ComponentVal`] items into a newly allocated `(stream<T>, future<R>)` pair
/// in `async_state`. Small streams fit inline with zero threads; streams exceeding the table's
/// immediate buffer space continue streaming via a wake-driven feeder without busy-polling.
/// Completion future capacity is reserved so the completion value is never dropped under pressure.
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
        let (fr, fw) = match alloc_completion_future(&mut guard, future_ty) {
            Ok(pair) => pair,
            Err(e) => {
                let _ = guard.stream_drop_writable(sw);
                let _ = guard.stream_drop_readable(sr);
                return Err(e);
            }
        };
        (sr, sw, fr, fw)
    };

    if items.is_empty() {
        {
            let mut guard = async_state.lock().map_err(|_| {
                component_err(ComponentError::resource("async state lock poisoned"))
            })?;
            let _ = guard.stream_drop_writable(stream_w);
        }
        write_future_reliably_sync(async_state, fut_w, completion_val);
        return Ok((stream_r, fut_r));
    }

    let mut items = items;
    let inline_done = {
        let mut guard = async_state
            .lock()
            .map_err(|_| component_err(ComponentError::resource("async state lock poisoned")))?;
        let free = guard
            .max_buffered_items()
            .saturating_sub(guard.buffered_items());
        if items.len() <= STREAM_CHUNK_ITEMS && items.len() <= free {
            let want = items.len();
            match guard.stream_write(stream_w, items.clone()) {
                Ok(code) if !AsyncResultCode::is_blocked(code) => {
                    let written = AsyncResultCode::count(code) as usize;
                    if written >= want
                        || AsyncResultCode::status(code) == AsyncResultCode::DROPPED
                        || AsyncResultCode::status(code) == AsyncResultCode::CANCELLED
                    {
                        let _ = guard.stream_drop_writable(stream_w);
                        true
                    } else {
                        items.drain(..written);
                        false
                    }
                }
                Ok(_) => {
                    let _ = guard.stream_cancel_write(stream_w);
                    false
                }
                Err(e) => {
                    let _ = guard.stream_drop_writable(stream_w);
                    let _ = guard.stream_drop_readable(stream_r);
                    let _ = guard.future_drop_writable(fut_w);
                    let _ = guard.future_drop_readable(fut_r);
                    return Err(component_err(e));
                }
            }
        } else {
            false
        }
    };
    if inline_done {
        write_future_reliably_sync(async_state, fut_w, completion_val);
        return Ok((stream_r, fut_r));
    }

    // Large payload (> STREAM_CHUNK_ITEMS or currently constrained table budget): stream chunks
    // incrementally using a wake-driven feeder joined to `stream_w`'s waitable set.
    let notify = CondvarWaker::new();
    let reader_closed = Arc::new(AtomicBool::new(false));
    {
        let rc = Arc::clone(&reader_closed);
        let n = Arc::clone(&notify);
        if let Ok(mut guard) = async_state.lock() {
            let _ = guard.stream_set_on_readable_drop(stream_w, move |_| {
                rc.store(true, Ordering::Release);
                n.wake_by_ref();
            });
        }
    }

    let weak_table = Arc::downgrade(async_state);
    thread::spawn(move || {
        let mut queue: VecDeque<ComponentVal> = items.into();
        let waker = Waker::from(Arc::clone(&notify));
        let mut set_opt: Option<u32> = None;
        let mut ws_waker_tok: Option<u64> = None;
        let mut buf_waker_tok: Option<u64> = None;
        let mut pending_write = false;

        'outer: while pending_write || !queue.is_empty() {
            if reader_closed.load(Ordering::Acquire) {
                break;
            }
            let Some(table) = weak_table.upgrade() else {
                return;
            };
            let wait_needed = {
                let Ok(mut guard) = table.lock() else {
                    return;
                };
                if let Some(tok) = buf_waker_tok.take() {
                    guard.unregister_buffer_waker(tok);
                }
                if let (Some(set), Some(tok)) = (set_opt, ws_waker_tok.take()) {
                    guard.unregister_waitable_set_waker_in(HOST_ASYNC_INSTANCE_ID, set, tok);
                }
                if !guard.stream_has_readable(stream_w).unwrap_or(false) {
                    break 'outer;
                }
                if pending_write {
                    if let Some(set) = set_opt
                        && let Ok(Some(ev)) = guard.waitable_set_poll(set)
                        && ev.code == AsyncEventCode::StreamWrite
                    {
                        pending_write = false;
                        let status = AsyncResultCode::status(ev.payload);
                        if status == AsyncResultCode::DROPPED
                            || status == AsyncResultCode::CANCELLED
                        {
                            break 'outer;
                        }
                        false
                    } else {
                        if let Some(set) = set_opt {
                            ws_waker_tok = guard
                                .register_waitable_set_waker_in(
                                    HOST_ASYNC_INSTANCE_ID,
                                    set,
                                    waker.clone(),
                                )
                                .ok();
                        }
                        true
                    }
                } else {
                    let free = guard
                        .max_buffered_items()
                        .saturating_sub(guard.buffered_items());
                    let take_n = queue.len().min(STREAM_CHUNK_ITEMS).min(free);
                    if take_n == 0 {
                        buf_waker_tok = Some(guard.register_buffer_waker(waker.clone()));
                        true
                    } else {
                        let chunk: Vec<ComponentVal> = queue.drain(..take_n).collect();
                        match guard.stream_write(stream_w, chunk.clone()) {
                            Ok(code) if AsyncResultCode::is_blocked(code) => {
                                pending_write = true;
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
                                                pending_write = false;
                                                break 'outer;
                                            }
                                        }
                                        Err(_) => {
                                            let _ = guard.stream_cancel_write(stream_w);
                                            pending_write = false;
                                            break 'outer;
                                        }
                                    },
                                };
                                ws_waker_tok = guard
                                    .register_waitable_set_waker_in(
                                        HOST_ASYNC_INSTANCE_ID,
                                        set,
                                        waker.clone(),
                                    )
                                    .ok();
                                true
                            }
                            Ok(code) => {
                                let status = AsyncResultCode::status(code);
                                let written = AsyncResultCode::count(code) as usize;
                                if written < chunk.len() {
                                    for item in chunk.into_iter().skip(written).rev() {
                                        queue.push_front(item);
                                    }
                                }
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
                }
            };
            if wait_needed {
                notify.wait_timeout(Duration::from_millis(25));
            }
        }

        if let Some(table) = weak_table.upgrade()
            && let Ok(mut guard) = table.lock()
        {
            if let Some(tok) = buf_waker_tok.take() {
                guard.unregister_buffer_waker(tok);
            }
            if let (Some(set), Some(tok)) = (set_opt, ws_waker_tok.take()) {
                guard.unregister_waitable_set_waker_in(HOST_ASYNC_INSTANCE_ID, set, tok);
            }
            if pending_write {
                let _ = guard.stream_cancel_write(stream_w);
            }
            if let Some(set) = set_opt {
                let _ = guard.waitable_join(stream_w, 0);
                let _ = guard.waitable_set_drop(set);
            }
            let _ = guard.stream_drop_writable(stream_w);
        }
        write_future_reliably_on_thread(&weak_table, fut_w, completion_val, &notify);
    });

    Ok((stream_r, fut_r))
}

fn create_populated_byte_stream_and_future(
    async_state: &Arc<Mutex<AsyncStateTable>>,
    future_ty: ValType,
    bytes: Vec<u8>,
    completion_val: ComponentVal,
) -> Result<(u32, u32)> {
    let inline = {
        let mut guard = async_state
            .lock()
            .map_err(|_| component_err(ComponentError::resource("async state lock poisoned")))?;
        let free = guard
            .max_buffered_items()
            .saturating_sub(guard.buffered_items());
        if bytes.len() <= STREAM_CHUNK_ITEMS && bytes.len() <= free {
            let (sr, sw) = guard.stream_new(Some(ValType::U8)).map_err(component_err)?;
            let (fr, fw) = match alloc_completion_future(&mut guard, future_ty.clone()) {
                Ok(pair) => pair,
                Err(e) => {
                    let _ = guard.stream_drop_writable(sw);
                    let _ = guard.stream_drop_readable(sr);
                    return Err(e);
                }
            };
            if bytes.is_empty() {
                let _ = guard.stream_drop_writable(sw);
                Some((sr, fr, fw))
            } else {
                match guard.stream_write_bytes(sw, &bytes) {
                    Ok(code) if !AsyncResultCode::is_blocked(code) => {
                        let written = AsyncResultCode::count(code) as usize;
                        if written >= bytes.len()
                            || AsyncResultCode::status(code) == AsyncResultCode::DROPPED
                            || AsyncResultCode::status(code) == AsyncResultCode::CANCELLED
                        {
                            let _ = guard.stream_drop_writable(sw);
                            Some((sr, fr, fw))
                        } else {
                            let _ = guard.stream_drop_writable(sw);
                            let _ = guard.stream_drop_readable(sr);
                            let _ = guard.future_drop_writable(fw);
                            let _ = guard.future_drop_readable(fr);
                            None
                        }
                    }
                    Ok(_) => {
                        let _ = guard.stream_cancel_write(sw);
                        let _ = guard.stream_drop_writable(sw);
                        let _ = guard.stream_drop_readable(sr);
                        let _ = guard.future_drop_writable(fw);
                        let _ = guard.future_drop_readable(fr);
                        None
                    }
                    Err(e) => {
                        let _ = guard.stream_drop_writable(sw);
                        let _ = guard.stream_drop_readable(sr);
                        let _ = guard.future_drop_writable(fw);
                        let _ = guard.future_drop_readable(fr);
                        return Err(component_err(e));
                    }
                }
            }
        } else {
            None
        }
    };
    if let Some((sr, fr, fw)) = inline {
        write_future_reliably_sync(async_state, fw, completion_val);
        return Ok((sr, fr));
    }
    let items: Vec<ComponentVal> = bytes.into_iter().map(ComponentVal::U8).collect();
    create_populated_stream_and_future(async_state, ValType::U8, future_ty, items, completion_val)
}

/// Streams directory entries incrementally from a [`DirReadCursor`] until true EOF (no entry-count
/// truncation), waking on reader backpressure and stopping immediately if the reader drops.
fn spawn_dir_cursor_feeder(
    async_state: &Arc<Mutex<AsyncStateTable>>,
    elem_ty: ValType,
    future_ty: ValType,
    cursor: DirReadCursor,
    initial_items: Vec<ComponentVal>,
) -> Result<(u32, u32)> {
    let (stream_r, stream_w, fut_r, fut_w) = {
        let mut guard = async_state
            .lock()
            .map_err(|_| component_err(ComponentError::resource("async state lock poisoned")))?;
        let (sr, sw) = guard.stream_new(Some(elem_ty)).map_err(component_err)?;
        let (fr, fw) = match alloc_completion_future(&mut guard, future_ty) {
            Ok(pair) => pair,
            Err(e) => {
                let _ = guard.stream_drop_writable(sw);
                let _ = guard.stream_drop_readable(sr);
                return Err(e);
            }
        };
        (sr, sw, fr, fw)
    };

    let notify = CondvarWaker::new();
    let reader_closed = Arc::new(AtomicBool::new(false));
    {
        let rc = Arc::clone(&reader_closed);
        let n = Arc::clone(&notify);
        if let Ok(mut guard) = async_state.lock() {
            let _ = guard.stream_set_on_readable_drop(stream_w, move |_| {
                rc.store(true, Ordering::Release);
                Waker::from(Arc::clone(&n)).wake();
            });
        }
    }

    let weak_table = Arc::downgrade(async_state);
    thread::spawn(move || {
        let mut queue: VecDeque<ComponentVal> = initial_items.into();
        let mut eof = false;
        let mut completion = ComponentVal::ok(None);
        let waker = Waker::from(Arc::clone(&notify));
        let mut set_opt: Option<u32> = None;
        let mut ws_waker_tok: Option<u64> = None;
        let mut buf_waker_tok: Option<u64> = None;
        let mut pending_write = false;

        'outer: loop {
            if reader_closed.load(Ordering::Acquire) {
                break;
            }
            if !pending_write && queue.is_empty() {
                if eof {
                    break;
                }
                match cursor.read_batch(DIR_READDIR_MAX_ENTRIES, DIR_READDIR_CHUNK_BYTES) {
                    Ok((batch, is_eof)) => {
                        for entry in batch {
                            queue.push_back(ComponentVal::Record(vec![
                                ("type".into(), p1_filetype_to_val(entry.filetype as u8)),
                                ("name".into(), ComponentVal::String(entry.name)),
                            ]));
                        }
                        eof = is_eof;
                        if queue.is_empty() && eof {
                            break;
                        }
                    }
                    Err(e) => {
                        completion = ComponentVal::err(Some(errno_to_fs_error_val(e)));
                        break;
                    }
                }
            }

            let Some(table) = weak_table.upgrade() else {
                return;
            };
            let wait_needed = {
                let Ok(mut guard) = table.lock() else {
                    return;
                };
                if let Some(tok) = buf_waker_tok.take() {
                    guard.unregister_buffer_waker(tok);
                }
                if let (Some(set), Some(tok)) = (set_opt, ws_waker_tok.take()) {
                    guard.unregister_waitable_set_waker_in(HOST_ASYNC_INSTANCE_ID, set, tok);
                }
                if !guard.stream_has_readable(stream_w).unwrap_or(false) {
                    break 'outer;
                }
                if pending_write {
                    if let Some(set) = set_opt
                        && let Ok(Some(ev)) = guard.waitable_set_poll(set)
                        && ev.code == AsyncEventCode::StreamWrite
                    {
                        pending_write = false;
                        let status = AsyncResultCode::status(ev.payload);
                        if status == AsyncResultCode::DROPPED
                            || status == AsyncResultCode::CANCELLED
                        {
                            break 'outer;
                        }
                        false
                    } else {
                        if let Some(set) = set_opt {
                            ws_waker_tok = guard
                                .register_waitable_set_waker_in(
                                    HOST_ASYNC_INSTANCE_ID,
                                    set,
                                    waker.clone(),
                                )
                                .ok();
                        }
                        true
                    }
                } else {
                    let free = guard
                        .max_buffered_items()
                        .saturating_sub(guard.buffered_items());
                    let take_n = queue.len().min(STREAM_CHUNK_ITEMS).min(free);
                    if take_n == 0 {
                        buf_waker_tok = Some(guard.register_buffer_waker(waker.clone()));
                        true
                    } else {
                        let chunk: Vec<ComponentVal> = queue.drain(..take_n).collect();
                        match guard.stream_write(stream_w, chunk.clone()) {
                            Ok(code) if AsyncResultCode::is_blocked(code) => {
                                pending_write = true;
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
                                                pending_write = false;
                                                break 'outer;
                                            }
                                        }
                                        Err(_) => {
                                            let _ = guard.stream_cancel_write(stream_w);
                                            pending_write = false;
                                            break 'outer;
                                        }
                                    },
                                };
                                ws_waker_tok = guard
                                    .register_waitable_set_waker_in(
                                        HOST_ASYNC_INSTANCE_ID,
                                        set,
                                        waker.clone(),
                                    )
                                    .ok();
                                true
                            }
                            Ok(code) => {
                                let status = AsyncResultCode::status(code);
                                let written = AsyncResultCode::count(code) as usize;
                                if written < chunk.len() {
                                    for item in chunk.into_iter().skip(written).rev() {
                                        queue.push_front(item);
                                    }
                                }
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
                }
            };
            if wait_needed {
                notify.wait_timeout(Duration::from_millis(25));
            }
        }

        if let Some(table) = weak_table.upgrade()
            && let Ok(mut guard) = table.lock()
        {
            if let Some(tok) = buf_waker_tok.take() {
                guard.unregister_buffer_waker(tok);
            }
            if let (Some(set), Some(tok)) = (set_opt, ws_waker_tok.take()) {
                guard.unregister_waitable_set_waker_in(HOST_ASYNC_INSTANCE_ID, set, tok);
            }
            if pending_write {
                let _ = guard.stream_cancel_write(stream_w);
            }
            if let Some(set) = set_opt {
                let _ = guard.waitable_join(stream_w, 0);
                let _ = guard.waitable_set_drop(set);
            }
            let _ = guard.stream_drop_writable(stream_w);
        }
        write_future_reliably_on_thread(&weak_table, fut_w, completion, &notify);
    });

    Ok((stream_r, fut_r))
}

/// Immediately returns `(stream<u8>, future<result<_, error-code>>)` for inherited host `stdin`
/// and drives reads on a dedicated helper thread (exiting promptly when the reader closes).
fn spawn_inherited_stdin_feeder(
    async_state: &Arc<Mutex<AsyncStateTable>>,
    future_ty: ValType,
) -> Result<(u32, u32)> {
    let (stream_r, stream_w, fut_r, fut_w) = {
        let mut guard = async_state
            .lock()
            .map_err(|_| component_err(ComponentError::resource("async state lock poisoned")))?;
        let (sr, sw) = guard.stream_new(Some(ValType::U8)).map_err(component_err)?;
        let (fr, fw) = match alloc_completion_future(&mut guard, future_ty) {
            Ok(pair) => pair,
            Err(e) => {
                let _ = guard.stream_drop_writable(sw);
                let _ = guard.stream_drop_readable(sr);
                return Err(e);
            }
        };
        (sr, sw, fr, fw)
    };

    let notify = CondvarWaker::new();
    let reader_closed = Arc::new(AtomicBool::new(false));
    let reactor = OsReactor::new().ok();
    #[cfg(unix)]
    let stdin_registered = reactor.as_ref().is_some_and(|r| {
        r.register_fd(&io::stdin(), ReactorToken(1), ReactorInterest::READABLE)
            .is_ok()
    });
    #[cfg(not(unix))]
    let stdin_registered = false;

    let wake_target: Waker = if let Some(r) = &reactor {
        Waker::from(Arc::new(ReactorWakerAdapter(r.waker())))
    } else {
        Waker::from(Arc::clone(&notify))
    };

    {
        let rc = Arc::clone(&reader_closed);
        let wt = wake_target.clone();
        let n = Arc::clone(&notify);
        if let Ok(mut guard) = async_state.lock() {
            let _ = guard.stream_set_on_readable_drop(stream_w, move |_| {
                rc.store(true, Ordering::Release);
                wt.wake_by_ref();
                Waker::from(Arc::clone(&n)).wake();
            });
        }
    }

    let weak_table = Arc::downgrade(async_state);
    thread::spawn(move || {
        let mut pending: VecDeque<u8> = VecDeque::new();
        let mut buf = [0u8; 8192];
        let mut events: Vec<ReactorEvent> = Vec::with_capacity(4);
        let mut completion = ComponentVal::ok(None);
        let mut set_opt: Option<u32> = None;
        let mut ws_waker_tok: Option<u64> = None;
        let mut buf_waker_tok: Option<u64> = None;
        let mut pending_write = false;

        'stdin: loop {
            if reader_closed.load(Ordering::Acquire) {
                break;
            }
            let Some(table) = weak_table.upgrade() else {
                return;
            };

            if pending_write || !pending.is_empty() {
                let wait_needed = {
                    let Ok(mut guard) = table.lock() else {
                        return;
                    };
                    if let Some(tok) = buf_waker_tok.take() {
                        guard.unregister_buffer_waker(tok);
                    }
                    if let (Some(set), Some(tok)) = (set_opt, ws_waker_tok.take()) {
                        guard.unregister_waitable_set_waker_in(HOST_ASYNC_INSTANCE_ID, set, tok);
                    }
                    if !guard.stream_has_readable(stream_w).unwrap_or(false) {
                        break 'stdin;
                    }
                    if pending_write {
                        if let Some(set) = set_opt
                            && let Ok(Some(ev)) = guard.waitable_set_poll(set)
                            && ev.code == AsyncEventCode::StreamWrite
                        {
                            pending_write = false;
                            let status = AsyncResultCode::status(ev.payload);
                            if status == AsyncResultCode::DROPPED
                                || status == AsyncResultCode::CANCELLED
                            {
                                break 'stdin;
                            }
                            false
                        } else {
                            if let Some(set) = set_opt {
                                ws_waker_tok = guard
                                    .register_waitable_set_waker_in(
                                        HOST_ASYNC_INSTANCE_ID,
                                        set,
                                        wake_target.clone(),
                                    )
                                    .ok();
                            }
                            true
                        }
                    } else {
                        let free = guard
                            .max_buffered_items()
                            .saturating_sub(guard.buffered_items());
                        let take_n = pending.len().min(STREAM_CHUNK_ITEMS).min(free);
                        if take_n == 0 {
                            buf_waker_tok = Some(guard.register_buffer_waker(wake_target.clone()));
                            true
                        } else {
                            let bytes: Vec<u8> = pending.drain(..take_n).collect();
                            let chunk: Vec<ComponentVal> =
                                bytes.iter().copied().map(ComponentVal::U8).collect();
                            match guard.stream_write(stream_w, chunk) {
                                Ok(code) if AsyncResultCode::is_blocked(code) => {
                                    pending_write = true;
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
                                                    pending_write = false;
                                                    break 'stdin;
                                                }
                                            }
                                            Err(_) => {
                                                let _ = guard.stream_cancel_write(stream_w);
                                                pending_write = false;
                                                break 'stdin;
                                            }
                                        },
                                    };
                                    ws_waker_tok = guard
                                        .register_waitable_set_waker_in(
                                            HOST_ASYNC_INSTANCE_ID,
                                            set,
                                            wake_target.clone(),
                                        )
                                        .ok();
                                    true
                                }
                                Ok(code) => {
                                    let status = AsyncResultCode::status(code);
                                    let written = AsyncResultCode::count(code) as usize;
                                    if written < bytes.len() {
                                        for b in bytes.into_iter().skip(written).rev() {
                                            pending.push_front(b);
                                        }
                                    }
                                    if status == AsyncResultCode::DROPPED
                                        || status == AsyncResultCode::CANCELLED
                                    {
                                        break 'stdin;
                                    }
                                    false
                                }
                                Err(_) => break 'stdin,
                            }
                        }
                    }
                };
                if wait_needed {
                    if let Some(r) = &reactor {
                        let _ = r.poll(&mut events, Some(Duration::from_millis(25)));
                    } else {
                        notify.wait_timeout(Duration::from_millis(25));
                    }
                }
                continue;
            }

            if stdin_registered && let Some(r) = &reactor {
                let _ = r.poll(&mut events, Some(Duration::from_millis(50)));
                if reader_closed.load(Ordering::Acquire) {
                    break 'stdin;
                }
                let ready = events.iter().any(|ev| ev.token == ReactorToken(1));
                if !ready {
                    continue;
                }
            }

            match io::stdin().read(&mut buf) {
                Ok(0) => {
                    completion = ComponentVal::ok(None);
                    break 'stdin;
                }
                Ok(n) => pending.extend(&buf[..n]),
                Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
                Err(e) => {
                    completion = ComponentVal::err(Some(io_err_to_cli_error_val(&e)));
                    break 'stdin;
                }
            }
        }

        if stdin_registered && let Some(r) = &reactor {
            let _ = r.deregister_token(ReactorToken(1));
        }
        if let Some(table) = weak_table.upgrade()
            && let Ok(mut guard) = table.lock()
        {
            if let Some(tok) = buf_waker_tok.take() {
                guard.unregister_buffer_waker(tok);
            }
            if let (Some(set), Some(tok)) = (set_opt, ws_waker_tok.take()) {
                guard.unregister_waitable_set_waker_in(HOST_ASYNC_INSTANCE_ID, set, tok);
            }
            if pending_write {
                let _ = guard.stream_cancel_write(stream_w);
            }
            if let Some(set) = set_opt {
                let _ = guard.waitable_join(stream_w, 0);
                let _ = guard.waitable_set_drop(set);
            }
            let _ = guard.stream_drop_writable(stream_w);
        }
        write_future_reliably_on_thread(&weak_table, fut_w, completion, &notify);
    });

    Ok((stream_r, fut_r))
}

fn io_err_to_cli_error_val(err: &io::Error) -> ComponentVal {
    match err.kind() {
        io::ErrorKind::BrokenPipe => ComponentVal::enum_val(2, "pipe"),
        io::ErrorKind::InvalidData => ComponentVal::enum_val(1, "illegal-byte-sequence"),
        _ => ComponentVal::enum_val(0, "io"),
    }
}

/// Drains a host-owned readable `stream<u8>` on a wake-driven background thread into `on_chunk`,
/// then resolves `fut_w` reliably when EOF or an error occurs.
fn spawn_byte_stream_sink(
    async_state: Arc<Mutex<AsyncStateTable>>,
    readable: u32,
    fut_w: u32,
    mut on_chunk: impl FnMut(Vec<u8>) -> std::result::Result<(), ComponentVal> + Send + 'static,
    on_finish: impl FnOnce() + Send + 'static,
) {
    let weak_table = Arc::downgrade(&async_state);
    thread::spawn(move || {
        let notify = CondvarWaker::new();
        let waker = Waker::from(Arc::clone(&notify));
        let mut set_opt: Option<u32> = None;
        let mut ws_waker_tok: Option<u64> = None;
        let mut pending_read = false;
        let mut completion = ComponentVal::ok(None);

        'drain: loop {
            let Some(table) = weak_table.upgrade() else {
                on_finish();
                return;
            };
            let chunk_opt = {
                let Ok(mut guard) = table.lock() else {
                    on_finish();
                    return;
                };
                if let (Some(set), Some(tok)) = (set_opt, ws_waker_tok.take()) {
                    guard.unregister_waitable_set_waker_in(HOST_ASYNC_INSTANCE_ID, set, tok);
                }
                if pending_read {
                    if let Some(set) = set_opt
                        && let Ok(Some(ev)) = guard.waitable_set_poll(set)
                        && ev.code == AsyncEventCode::StreamRead
                    {
                        pending_read = false;
                        let count = AsyncResultCode::count(ev.payload);
                        if count > 0 {
                            match guard.stream_take_delivered(readable) {
                                Ok(items) => {
                                    let mut bytes = Vec::with_capacity(items.len());
                                    if decode_u8_items(items, &mut bytes).is_err() {
                                        break 'drain;
                                    }
                                    Some(bytes)
                                }
                                Err(_) => break 'drain,
                            }
                        } else {
                            let status = AsyncResultCode::status(ev.payload);
                            if status == AsyncResultCode::DROPPED
                                || status == AsyncResultCode::CANCELLED
                            {
                                break 'drain;
                            }
                            None
                        }
                    } else {
                        if let Some(set) = set_opt {
                            ws_waker_tok = guard
                                .register_waitable_set_waker_in(
                                    HOST_ASYNC_INSTANCE_ID,
                                    set,
                                    waker.clone(),
                                )
                                .ok();
                        }
                        None
                    }
                } else {
                    match guard.stream_read(readable, STREAM_CHUNK_ITEMS) {
                        Ok((code, _)) if AsyncResultCode::is_blocked(code) => {
                            pending_read = true;
                            let set = match set_opt {
                                Some(s) => s,
                                None => match guard.waitable_set_new() {
                                    Ok(s) => {
                                        if guard.waitable_join(readable, s).is_ok() {
                                            set_opt = Some(s);
                                            s
                                        } else {
                                            let _ = guard.waitable_set_drop(s);
                                            break 'drain;
                                        }
                                    }
                                    Err(_) => break 'drain,
                                },
                            };
                            ws_waker_tok = guard
                                .register_waitable_set_waker_in(
                                    HOST_ASYNC_INSTANCE_ID,
                                    set,
                                    waker.clone(),
                                )
                                .ok();
                            None
                        }
                        Ok((code, items)) => {
                            if !items.is_empty() {
                                let mut bytes = Vec::with_capacity(items.len());
                                if decode_u8_items(items, &mut bytes).is_err() {
                                    break 'drain;
                                }
                                Some(bytes)
                            } else {
                                let status = AsyncResultCode::status(code);
                                if status == AsyncResultCode::DROPPED
                                    || status == AsyncResultCode::CANCELLED
                                {
                                    break 'drain;
                                }
                                None
                            }
                        }
                        Err(_) => break 'drain,
                    }
                }
            };

            if let Some(chunk) = chunk_opt {
                if let Err(err_val) = on_chunk(chunk) {
                    completion = ComponentVal::err(Some(err_val));
                    break 'drain;
                }
                continue;
            }
            if pending_read {
                notify.wait_timeout(Duration::from_millis(25));
            }
        }

        if let Some(table) = weak_table.upgrade()
            && let Ok(mut guard) = table.lock()
        {
            if let (Some(set), Some(tok)) = (set_opt, ws_waker_tok.take()) {
                guard.unregister_waitable_set_waker_in(HOST_ASYNC_INSTANCE_ID, set, tok);
            }
            if pending_read {
                let _ = guard.stream_cancel_read(readable);
            }
            if let Some(set) = set_opt {
                let _ = guard.waitable_join(readable, 0);
                let _ = guard.waitable_set_drop(set);
            }
            let _ = guard.stream_drop_readable(readable);
        }
        on_finish();
        write_future_reliably_on_thread(&weak_table, fut_w, completion, &notify);
    });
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
    poll_oneoff: Func,
    fd_advise: Func,
    fd_close: Func,
    fd_datasync: Func,
    fd_fdstat_get: Func,
    fd_fdstat_set_flags: Func,
    fd_filestat_get: Func,
    fd_filestat_set_size: Func,
    fd_filestat_set_times: Func,
    fd_pread: Func,
    fd_prestat_get: Func,
    fd_prestat_dir_name: Func,
    fd_pwrite: Func,
    fd_read: Func,
    fd_sync: Func,
    fd_write: Func,
    path_create_directory: Func,
    path_filestat_get: Func,
    path_filestat_set_times: Func,
    path_link: Func,
    path_open: Func,
    path_readlink: Func,
    path_remove_directory: Func,
    path_rename: Func,
    path_symlink: Func,
    path_unlink_file: Func,
}

enum P3PendingIoOp {
    StdioWrite {
        fd: u32,
        bytes: Vec<u8>,
    },
    FilePwrite {
        fd: u32,
        offset: u64,
        bytes: Vec<u8>,
    },
    FileAppend {
        fd: u32,
        bytes: Vec<u8>,
    },
    ReleaseFd(Arc<P3SharedFd>),
}

/// Per-instance queue of background byte-stream sink operations waiting to be applied on the
/// store thread against the confined [`WasiHostCtx`] file descriptor table.
struct P3PendingIoQueue {
    ops: Mutex<VecDeque<P3PendingIoOp>>,
    active_sinks: Mutex<usize>,
    sink_cv: Condvar,
}

impl P3PendingIoQueue {
    fn new() -> Self {
        Self {
            ops: Mutex::new(VecDeque::new()),
            active_sinks: Mutex::new(0),
            sink_cv: Condvar::new(),
        }
    }

    fn push(&self, op: P3PendingIoOp) {
        if let Ok(mut guard) = self.ops.lock() {
            guard.push_back(op);
        }
    }

    fn begin_sink(&self) {
        if let Ok(mut count) = self.active_sinks.lock() {
            *count = count.saturating_add(1);
        }
    }

    fn end_sink(&self) {
        if let Ok(mut count) = self.active_sinks.lock() {
            *count = count.saturating_sub(1);
            if *count == 0 {
                self.sink_cv.notify_all();
            }
        }
    }

    fn wait_sinks_brief(&self, max_wait: Duration) {
        let deadline = Instant::now() + max_wait;
        let Ok(mut count) = self.active_sinks.lock() else {
            return;
        };
        while *count > 0 {
            let now = Instant::now();
            if now >= deadline {
                break;
            }
            let Ok((next, _)) = self
                .sink_cv
                .wait_timeout(count, deadline.saturating_duration_since(now))
            else {
                break;
            };
            count = next;
        }
    }

    fn flush<T>(
        &self,
        store: &mut StoreContextMut<'_, T>,
        handles: &P3BridgeHandles,
        get_ctx: &dyn Fn(&mut T) -> &mut WasiHostCtx,
    ) {
        let ops: VecDeque<P3PendingIoOp> = {
            let Ok(mut guard) = self.ops.lock() else {
                return;
            };
            if guard.is_empty() {
                return;
            }
            std::mem::take(&mut *guard)
        };
        for op in ops {
            match op {
                P3PendingIoOp::StdioWrite { fd, bytes } => {
                    let _ = handles.fd_write(store, get_ctx, fd, &bytes);
                }
                P3PendingIoOp::FilePwrite { fd, offset, bytes } => {
                    let _ = handles.fd_pwrite(store, get_ctx, fd, offset, &bytes);
                }
                P3PendingIoOp::FileAppend { fd, bytes } => {
                    if let Ok(st) = handles.fd_fdstat_get(store, get_ctx, fd)
                        && (st.flags & fdflags::APPEND) == 0
                    {
                        let _ = handles.fd_fdstat_set_flags(
                            store,
                            get_ctx,
                            fd,
                            st.flags | fdflags::APPEND,
                        );
                    }
                    let _ = handles.fd_write(store, get_ctx, fd, &bytes);
                }
                P3PendingIoOp::ReleaseFd(shared) => {
                    shared.release_with_fn(store, get_ctx);
                }
            }
        }
    }
}

struct P3PendingIoRegistryEntry {
    resources: Weak<Mutex<ResourceTable>>,
    handles: P3BridgeHandles,
    queue: Arc<P3PendingIoQueue>,
}

fn pending_io_registry() -> &'static Mutex<Vec<P3PendingIoRegistryEntry>> {
    static REGISTRY: OnceLock<Mutex<Vec<P3PendingIoRegistryEntry>>> = OnceLock::new();
    REGISTRY.get_or_init(|| Mutex::new(Vec::new()))
}

fn register_pending_io_queue(
    resources: &Arc<Mutex<ResourceTable>>,
    handles: P3BridgeHandles,
    queue: &Arc<P3PendingIoQueue>,
) {
    let target_ptr = Arc::as_ptr(resources);
    if let Ok(mut guard) = pending_io_registry().lock() {
        guard.retain(|e| e.resources.strong_count() > 0);
        if !guard.iter().any(|e| e.resources.as_ptr() == target_ptr) {
            guard.push(P3PendingIoRegistryEntry {
                resources: Arc::downgrade(resources),
                handles,
                queue: Arc::clone(queue),
            });
        }
    }
}

fn flush_pending_io_for_resources<T>(
    store: &mut StoreContextMut<'_, T>,
    resources: &Arc<Mutex<ResourceTable>>,
    get_ctx: &dyn Fn(&mut T) -> &mut WasiHostCtx,
    wait_brief: bool,
) {
    let target_ptr = Arc::as_ptr(resources);
    let found = pending_io_registry().lock().ok().and_then(|mut guard| {
        guard.retain(|e| e.resources.strong_count() > 0);
        guard
            .iter()
            .find(|e| e.resources.as_ptr() == target_ptr)
            .map(|e| (e.handles, Arc::clone(&e.queue)))
    });
    if let Some((handles, queue)) = found {
        if wait_brief {
            queue.wait_sinks_brief(Duration::from_millis(50));
        }
        queue.flush(store, &handles, get_ctx);
    }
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
    pending_io: Arc<P3PendingIoQueue>,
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
    ) -> Result<(
        P3BridgeHandles,
        Arc<P3InsecureRandomState>,
        Arc<P3PendingIoQueue>,
    )> {
        let target_ptr = Arc::as_ptr(resources);
        if let Ok(mut guard) = self.cache.lock() {
            guard.retain(|e| e.resources.strong_count() > 0);
            if let Some(e) = guard.iter().find(|e| e.resources.as_ptr() == target_ptr) {
                let handles = e.handles;
                let random = Arc::clone(&e.insecure_random);
                let pending = Arc::clone(&e.pending_io);
                drop(guard);
                pending.flush(store, &handles, self.get_ctx.as_ref());
                return Ok((handles, random, pending));
            }
        }
        let handles = P3BridgeHandles::create(&self.p1_linker, store)?;
        let insecure_random = Arc::new(P3InsecureRandomState::new());
        let pending_io = Arc::new(P3PendingIoQueue::new());
        if let Ok(mut guard) = self.cache.lock() {
            guard.retain(|e| e.resources.strong_count() > 0);
            if let Some(e) = guard.iter().find(|e| e.resources.as_ptr() == target_ptr) {
                let h = e.handles;
                let r = Arc::clone(&e.insecure_random);
                let p = Arc::clone(&e.pending_io);
                drop(guard);
                p.flush(store, &h, self.get_ctx.as_ref());
                return Ok((h, r, p));
            }
            guard.push(P3BridgeCacheEntry {
                resources: Arc::downgrade(resources),
                handles,
                insecure_random: Arc::clone(&insecure_random),
                pending_io: Arc::clone(&pending_io),
            });
        }
        register_pending_io_queue(resources, handles, &pending_io);
        Ok((handles, insecure_random, pending_io))
    }

    fn handles_for(
        &self,
        store: &mut StoreContextMut<'_, T>,
        resources: &Arc<Mutex<ResourceTable>>,
    ) -> Result<P3BridgeHandles> {
        self.entry_for(store, resources).map(|(h, _, _)| h)
    }

    fn handles_and_queue_for(
        &self,
        store: &mut StoreContextMut<'_, T>,
        resources: &Arc<Mutex<ResourceTable>>,
    ) -> Result<(P3BridgeHandles, Arc<P3PendingIoQueue>)> {
        self.entry_for(store, resources).map(|(h, _, q)| (h, q))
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

    fn retain(&self) {
        self.refs.fetch_add(1, Ordering::AcqRel);
    }

    fn release_with_fn<T>(
        &self,
        store: &mut StoreContextMut<'_, T>,
        get_ctx: &dyn Fn(&mut T) -> &mut WasiHostCtx,
    ) {
        let prev = self.refs.fetch_sub(1, Ordering::AcqRel);
        if prev == 1 && !self.is_preopen {
            (get_ctx)(store.data_mut()).set_memory(self.scratch_mem);
            let mut res = [Val::I32(0)];
            let _ = self
                .fd_close_fn
                .call(&mut *store, &[Val::I32(self.fd as i32)], &mut res);
        }
    }

    fn release<T>(&self, store: &mut StoreContextMut<'_, T>, get_ctx: &GetWasiCtx<T>) {
        self.release_with_fn(store, get_ctx.as_ref());
    }
}

struct P3Descriptor {
    shared: Arc<P3SharedFd>,
    handles: P3BridgeHandles,
    pending_io: Arc<P3PendingIoQueue>,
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
            let _ = self
                .handles
                .fd_close(&mut self.store, self.get_ctx.as_ref(), fd);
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
    dev: u64,
    ino: u64,
    filetype: u8,
    nlink: u64,
    size: u64,
    atim: u64,
    mtim: u64,
    ctim: u64,
}

/// Private fallback OS CSPRNG built on `wtime-wasi-host`'s default [`WasiHostCtxBuilder`]
/// (`RandomSource::Os` -> `getrandom`/`arc4random_buf`/`BCryptGenRandom`), used on non-Unix
/// platforms or restricted Unix chroots without `/dev/urandom`.
struct OsCsprngFallback {
    store: Store<WasiHostCtx>,
    mem: Memory,
    random_get: Func,
}

impl OsCsprngFallback {
    fn new() -> Result<Self> {
        let engine = AotEngine::new(&AotConfig::new())?;
        let mut linker = CoreLinker::new(&engine);
        add_wasi_p1_to_linker(&mut linker, |ctx: &mut WasiHostCtx| ctx)?;
        let mut store = Store::new(&engine, WasiHostCtxBuilder::new().build());
        let mem = Memory::new(&mut store, MemoryType::new(2, Some(4)))?;
        store.data_mut().set_memory(mem);
        let random_get = match linker.get(&mut store, WASI_SNAPSHOT_PREVIEW1, "random_get")? {
            Extern::Func(f) => f,
            _ => {
                return Err(component_err(ComponentError::link(
                    "WASI P1 export 'random_get' is not a function",
                )));
            }
        };
        Ok(Self {
            store,
            mem,
            random_get,
        })
    }

    fn fill(&mut self, out: &mut [u8]) -> Result<()> {
        let mut written = 0usize;
        while written < out.len() {
            let chunk = (out.len() - written).min(IO_CHUNK_BYTES);
            self.store.data_mut().set_memory(self.mem);
            let mut res = [Val::I32(0)];
            self.random_get.call(
                &mut self.store,
                &[Val::I32(0), Val::I32(chunk as i32)],
                &mut res,
            )?;
            if !matches!(res[0], Val::I32(0)) {
                return Err(component_err(ComponentError::canon(
                    "OS CSPRNG fallback random_get failed",
                )));
            }
            self.mem
                .read(&self.store, 0, &mut out[written..written + chunk])
                .map_err(|_| {
                    component_err(ComponentError::canon("OS CSPRNG fallback read failed"))
                })?;
            written += chunk;
        }
        Ok(())
    }
}

/// Generates `len` cryptographically secure random bytes from the host OS CSPRNG, completely
/// independent of any per-Store `deterministic_random` seed configured on the guest [`WasiHostCtx`].
fn os_csprng_bytes(len: usize) -> Result<Vec<u8>> {
    if len == 0 {
        return Ok(Vec::new());
    }
    if len > MAX_RANDOM_BYTES {
        return Err(component_err(ComponentError::limit(format!(
            "random byte request {len} exceeds maximum {MAX_RANDOM_BYTES}"
        ))));
    }
    let mut out = vec![0u8; len];
    #[cfg(unix)]
    {
        if let Ok(mut f) = std::fs::File::open("/dev/urandom")
            && f.read_exact(&mut out).is_ok()
        {
            return Ok(out);
        }
    }
    static FALLBACK: OnceLock<Mutex<Option<OsCsprngFallback>>> = OnceLock::new();
    let cell = FALLBACK.get_or_init(|| Mutex::new(None));
    let mut guard = cell
        .lock()
        .map_err(|_| component_err(ComponentError::resource("OS CSPRNG lock poisoned")))?;
    if guard.is_none() {
        *guard = Some(OsCsprngFallback::new()?);
    }
    guard
        .as_mut()
        .expect("initialized OS CSPRNG fallback")
        .fill(&mut out)?;
    Ok(out)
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
            poll_oneoff: get_fn(store, "poll_oneoff")?,
            fd_advise: get_fn(store, "fd_advise")?,
            fd_close: get_fn(store, "fd_close")?,
            fd_datasync: get_fn(store, "fd_datasync")?,
            fd_fdstat_get: get_fn(store, "fd_fdstat_get")?,
            fd_fdstat_set_flags: get_fn(store, "fd_fdstat_set_flags")?,
            fd_filestat_get: get_fn(store, "fd_filestat_get")?,
            fd_filestat_set_size: get_fn(store, "fd_filestat_set_size")?,
            fd_filestat_set_times: get_fn(store, "fd_filestat_set_times")?,
            fd_pread: get_fn(store, "fd_pread")?,
            fd_prestat_get: get_fn(store, "fd_prestat_get")?,
            fd_prestat_dir_name: get_fn(store, "fd_prestat_dir_name")?,
            fd_pwrite: get_fn(store, "fd_pwrite")?,
            fd_read: get_fn(store, "fd_read")?,
            fd_sync: get_fn(store, "fd_sync")?,
            fd_write: get_fn(store, "fd_write")?,
            path_create_directory: get_fn(store, "path_create_directory")?,
            path_filestat_get: get_fn(store, "path_filestat_get")?,
            path_filestat_set_times: get_fn(store, "path_filestat_set_times")?,
            path_link: get_fn(store, "path_link")?,
            path_open: get_fn(store, "path_open")?,
            path_readlink: get_fn(store, "path_readlink")?,
            path_remove_directory: get_fn(store, "path_remove_directory")?,
            path_rename: get_fn(store, "path_rename")?,
            path_symlink: get_fn(store, "path_symlink")?,
            path_unlink_file: get_fn(store, "path_unlink_file")?,
            mem,
        })
    }

    fn bind_scratch<T>(
        &self,
        store: &mut StoreContextMut<'_, T>,
        get_ctx: &dyn Fn(&mut T) -> &mut WasiHostCtx,
    ) {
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
        get_ctx: &dyn Fn(&mut T) -> &mut WasiHostCtx,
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

    /// Probes without blocking whether a standard I/O descriptor (`0`, `1`, or `2`) on
    /// [`WasiHostCtx`] is backed by an inherited OS stdio stream (`StdinStream::Inherit` /
    /// `StdoutStream::InheritStdout` / `StdoutStream::InheritStderr`) rather than `Null` or an
    /// in-memory `Pipe`.
    ///
    /// Submits `[sub0 = FD_READ/WRITE(fd, userdata=10), sub1 = CLOCK(MONOTONIC, rel=0, userdata=20)]`
    /// to `poll_oneoff`: in `wtime-wasi-host`, `Null`/`Pipe` emit `userdata=10` immediately before
    /// the zero-timeout clock (`userdata=20`), whereas `Inherit*` queues an OS poll item after
    /// `ready_events` so event 0 has `userdata == 20`.
    fn poll_stdio_is_inherited<T>(
        &self,
        store: &mut StoreContextMut<'_, T>,
        get_ctx: &dyn Fn(&mut T) -> &mut WasiHostCtx,
        fd: u32,
        is_write: bool,
    ) -> bool {
        let mut subs = [0u8; 96];
        // Subscription 0: FD_READ or FD_WRITE with userdata = 10.
        subs[0..8].copy_from_slice(&10u64.to_le_bytes());
        subs[8] = if is_write {
            p1_poll::EVENTTYPE_FD_WRITE
        } else {
            p1_poll::EVENTTYPE_FD_READ
        };
        subs[16..20].copy_from_slice(&fd.to_le_bytes());
        // Subscription 1: CLOCK(MONOTONIC, relative timeout = 0) with userdata = 20.
        subs[48..56].copy_from_slice(&20u64.to_le_bytes());
        subs[56] = p1_poll::EVENTTYPE_CLOCK;
        subs[64..68].copy_from_slice(&(ClockId::Monotonic as u32).to_le_bytes());
        // timeout (72..80), precision (80..88), flags (88..90) are all 0.

        let in_off = 0u32;
        let out_off = 128u32;
        let nevents_off = 256u32;
        if self.write_bytes(store, in_off, &subs).is_err()
            || self.ensure_scratch(store, 320).is_err()
        {
            return false;
        }
        if self
            .call_errno(
                store,
                get_ctx,
                self.poll_oneoff,
                &[
                    Val::I32(in_off as i32),
                    Val::I32(out_off as i32),
                    Val::I32(2),
                    Val::I32(nevents_off as i32),
                ],
            )
            .is_err()
        {
            return false;
        }
        let nevents = self.read_u32(store, nevents_off);
        nevents >= 1 && self.read_u64(store, out_off) == 20
    }

    fn get_string_table<T>(
        &self,
        store: &mut StoreContextMut<'_, T>,
        get_ctx: &dyn Fn(&mut T) -> &mut WasiHostCtx,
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
        get_ctx: &dyn Fn(&mut T) -> &mut WasiHostCtx,
    ) -> Result<Vec<String>> {
        self.get_string_table(store, get_ctx, self.args_sizes_get, self.args_get)
    }

    fn get_env<T>(
        &self,
        store: &mut StoreContextMut<'_, T>,
        get_ctx: &dyn Fn(&mut T) -> &mut WasiHostCtx,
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
        get_ctx: &dyn Fn(&mut T) -> &mut WasiHostCtx,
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
        get_ctx: &dyn Fn(&mut T) -> &mut WasiHostCtx,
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
        get_ctx: &dyn Fn(&mut T) -> &mut WasiHostCtx,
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
        get_ctx: &dyn Fn(&mut T) -> &mut WasiHostCtx,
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
        get_ctx: &dyn Fn(&mut T) -> &mut WasiHostCtx,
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
        get_ctx: &dyn Fn(&mut T) -> &mut WasiHostCtx,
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
        get_ctx: &dyn Fn(&mut T) -> &mut WasiHostCtx,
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
        get_ctx: &dyn Fn(&mut T) -> &mut WasiHostCtx,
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
        get_ctx: &dyn Fn(&mut T) -> &mut WasiHostCtx,
        fd: u32,
    ) -> std::result::Result<(), Errno> {
        self.call_errno(store, get_ctx, self.fd_close, &[Val::I32(fd as i32)])
    }

    fn fd_advise<T>(
        &self,
        store: &mut StoreContextMut<'_, T>,
        get_ctx: &dyn Fn(&mut T) -> &mut WasiHostCtx,
        fd: u32,
        offset: u64,
        len: u64,
        advice: u32,
    ) -> std::result::Result<(), Errno> {
        self.call_errno(
            store,
            get_ctx,
            self.fd_advise,
            &[
                Val::I32(fd as i32),
                Val::I64(offset as i64),
                Val::I64(len as i64),
                Val::I32(advice as i32),
            ],
        )
    }

    fn fd_fdstat_get<T>(
        &self,
        store: &mut StoreContextMut<'_, T>,
        get_ctx: &dyn Fn(&mut T) -> &mut WasiHostCtx,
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
        get_ctx: &dyn Fn(&mut T) -> &mut WasiHostCtx,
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
        get_ctx: &dyn Fn(&mut T) -> &mut WasiHostCtx,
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
        get_ctx: &dyn Fn(&mut T) -> &mut WasiHostCtx,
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
        let dev = self.read_u64(store, off);
        let ino = self.read_u64(store, off + 8);
        let filetype = self.read_bytes(store, off + 16, 1)?[0];
        Ok(P3FileStatInfo {
            dev,
            ino,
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
        get_ctx: &dyn Fn(&mut T) -> &mut WasiHostCtx,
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
        get_ctx: &dyn Fn(&mut T) -> &mut WasiHostCtx,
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
        get_ctx: &dyn Fn(&mut T) -> &mut WasiHostCtx,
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
        get_ctx: &dyn Fn(&mut T) -> &mut WasiHostCtx,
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
        get_ctx: &dyn Fn(&mut T) -> &mut WasiHostCtx,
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
        get_ctx: &dyn Fn(&mut T) -> &mut WasiHostCtx,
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

    #[allow(clippy::too_many_arguments)]
    fn path_link<T>(
        &self,
        store: &mut StoreContextMut<'_, T>,
        get_ctx: &dyn Fn(&mut T) -> &mut WasiHostCtx,
        old_fd: u32,
        old_flags: u32,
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
            self.path_link,
            &[
                Val::I32(old_fd as i32),
                Val::I32(old_flags as i32),
                Val::I32(old_off as i32),
                Val::I32(old_path.len() as i32),
                Val::I32(new_fd as i32),
                Val::I32(new_off as i32),
                Val::I32(new_path.len() as i32),
            ],
        )
    }

    fn path_readlink<T>(
        &self,
        store: &mut StoreContextMut<'_, T>,
        get_ctx: &dyn Fn(&mut T) -> &mut WasiHostCtx,
        dir_fd: u32,
        path: &str,
    ) -> std::result::Result<String, Errno> {
        let path_off = 32u32;
        self.write_bytes(store, path_off, path.as_bytes())?;
        let buf_off = path_off
            .checked_add(path.len() as u32)
            .and_then(|v| v.checked_add(16))
            .ok_or(Errno::Overflow)?;
        let mut buf_len = 4096usize;
        loop {
            let end = (buf_off as usize)
                .checked_add(buf_len)
                .ok_or(Errno::Overflow)?;
            self.ensure_scratch(store, end)?;
            self.call_errno(
                store,
                get_ctx,
                self.path_readlink,
                &[
                    Val::I32(dir_fd as i32),
                    Val::I32(path_off as i32),
                    Val::I32(path.len() as i32),
                    Val::I32(buf_off as i32),
                    Val::I32(buf_len as i32),
                    Val::I32(0),
                ],
            )?;
            let used = self.read_u32(store, 0) as usize;
            if used < buf_len || buf_len >= 65_536 {
                let bytes = self.read_bytes(store, buf_off, used.min(buf_len))?;
                return String::from_utf8(bytes).map_err(|_| Errno::Ilseq);
            }
            buf_len = (buf_len * 2).min(65_536);
        }
    }

    fn path_symlink<T>(
        &self,
        store: &mut StoreContextMut<'_, T>,
        get_ctx: &dyn Fn(&mut T) -> &mut WasiHostCtx,
        old_path: &str,
        dir_fd: u32,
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
            self.path_symlink,
            &[
                Val::I32(old_off as i32),
                Val::I32(old_path.len() as i32),
                Val::I32(dir_fd as i32),
                Val::I32(new_off as i32),
                Val::I32(new_path.len() as i32),
            ],
        )
    }

    fn fd_filestat_set_size<T>(
        &self,
        store: &mut StoreContextMut<'_, T>,
        get_ctx: &dyn Fn(&mut T) -> &mut WasiHostCtx,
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

    fn fd_filestat_set_times<T>(
        &self,
        store: &mut StoreContextMut<'_, T>,
        get_ctx: &dyn Fn(&mut T) -> &mut WasiHostCtx,
        fd: u32,
        atim: u64,
        mtim: u64,
        fst_flags: u32,
    ) -> std::result::Result<(), Errno> {
        self.call_errno(
            store,
            get_ctx,
            self.fd_filestat_set_times,
            &[
                Val::I32(fd as i32),
                Val::I64(atim as i64),
                Val::I64(mtim as i64),
                Val::I32(fst_flags as i32),
            ],
        )
    }

    #[allow(clippy::too_many_arguments)]
    fn path_filestat_set_times<T>(
        &self,
        store: &mut StoreContextMut<'_, T>,
        get_ctx: &dyn Fn(&mut T) -> &mut WasiHostCtx,
        dir_fd: u32,
        lookup_flags: u32,
        path: &str,
        atim: u64,
        mtim: u64,
        fst_flags: u32,
    ) -> std::result::Result<(), Errno> {
        let path_off = 32u32;
        self.write_bytes(store, path_off, path.as_bytes())?;
        self.call_errno(
            store,
            get_ctx,
            self.path_filestat_set_times,
            &[
                Val::I32(dir_fd as i32),
                Val::I32(lookup_flags as i32),
                Val::I32(path_off as i32),
                Val::I32(path.len() as i32),
                Val::I64(atim as i64),
                Val::I64(mtim as i64),
                Val::I32(fst_flags as i32),
            ],
        )
    }

    fn fd_sync<T>(
        &self,
        store: &mut StoreContextMut<'_, T>,
        get_ctx: &dyn Fn(&mut T) -> &mut WasiHostCtx,
        fd: u32,
    ) -> std::result::Result<(), Errno> {
        self.call_errno(store, get_ctx, self.fd_sync, &[Val::I32(fd as i32)])
    }

    fn fd_datasync<T>(
        &self,
        store: &mut StoreContextMut<'_, T>,
        get_ctx: &dyn Fn(&mut T) -> &mut WasiHostCtx,
        fd: u32,
    ) -> std::result::Result<(), Errno> {
        self.call_errno(store, get_ctx, self.fd_datasync, &[Val::I32(fd as i32)])
    }
}

// -----------------------------------------------------------------------------
// WASI 0.3 Shared Component Value Types & Error Conversions
// -----------------------------------------------------------------------------

fn instant_type() -> ValType {
    ValType::Record(vec![
        ("seconds".into(), ValType::S64),
        ("nanoseconds".into(), ValType::U32),
    ])
}

fn ns_to_instant_val(ns: u64) -> ComponentVal {
    ComponentVal::Record(vec![
        (
            "seconds".into(),
            ComponentVal::S64((ns / 1_000_000_000).min(i64::MAX as u64) as i64),
        ),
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

fn descriptor_type_variant() -> ValType {
    ValType::Variant(vec![
        VariantCase {
            name: "block-device".into(),
            ty: None,
        },
        VariantCase {
            name: "character-device".into(),
            ty: None,
        },
        VariantCase {
            name: "directory".into(),
            ty: None,
        },
        VariantCase {
            name: "fifo".into(),
            ty: None,
        },
        VariantCase {
            name: "symbolic-link".into(),
            ty: None,
        },
        VariantCase {
            name: "regular-file".into(),
            ty: None,
        },
        VariantCase {
            name: "socket".into(),
            ty: None,
        },
        VariantCase {
            name: "other".into(),
            ty: Some(ValType::option(ValType::String)),
        },
    ])
}

fn p1_filetype_to_val(ft: u8) -> ComponentVal {
    match ft {
        1 => ComponentVal::variant(0, "block-device", None),
        2 => ComponentVal::variant(1, "character-device", None),
        3 => ComponentVal::variant(2, "directory", None),
        4 => ComponentVal::variant(5, "regular-file", None),
        5 | 6 => ComponentVal::variant(6, "socket", None),
        7 => ComponentVal::variant(4, "symbolic-link", None),
        _ => ComponentVal::variant(7, "other", Some(ComponentVal::none())),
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

fn advice_enum() -> ValType {
    ValType::Enum(vec![
        "normal".into(),
        "sequential".into(),
        "random".into(),
        "will-need".into(),
        "dont-need".into(),
        "no-reuse".into(),
    ])
}

fn new_timestamp_type() -> ValType {
    ValType::Variant(vec![
        VariantCase {
            name: "no-change".into(),
            ty: None,
        },
        VariantCase {
            name: "now".into(),
            ty: None,
        },
        VariantCase {
            name: "timestamp".into(),
            ty: Some(instant_type()),
        },
    ])
}

fn metadata_hash_value_type() -> ValType {
    ValType::Record(vec![
        ("lower".into(), ValType::U64),
        ("upper".into(), ValType::U64),
    ])
}

fn parse_new_timestamp(
    v: Option<&ComponentVal>,
    is_mtime: bool,
) -> Result<std::result::Result<(u64, u32), Errno>> {
    let Some(ComponentVal::Variant {
        discriminant,
        payload,
        ..
    }) = v
    else {
        return Err(component_err(ComponentError::canon(
            "expected new-timestamp variant",
        )));
    };
    match discriminant {
        0 => Ok(Ok((0, 0))),
        1 => Ok(Ok((
            0,
            if is_mtime {
                u32::from(fstflags::MTIM_NOW)
            } else {
                u32::from(fstflags::ATIM_NOW)
            },
        ))),
        2 => {
            let Some(ComponentVal::Record(fields)) = payload.as_deref() else {
                return Err(component_err(ComponentError::canon(
                    "expected instant record for new-timestamp::timestamp",
                )));
            };
            let mut secs: Option<i64> = None;
            let mut nanos: Option<u32> = None;
            for (k, fv) in fields {
                match (k.as_str(), fv) {
                    ("seconds", ComponentVal::S64(s)) => secs = Some(*s),
                    ("nanoseconds", ComponentVal::U32(n)) => nanos = Some(*n),
                    _ => {}
                }
            }
            let (Some(s), Some(n)) = (secs, nanos) else {
                return Err(component_err(ComponentError::canon(
                    "malformed instant record",
                )));
            };
            if s < 0 || n >= 1_000_000_000 {
                return Ok(Err(Errno::Inval));
            }
            let Some(total_ns) = (s as u64)
                .checked_mul(1_000_000_000)
                .and_then(|v| v.checked_add(u64::from(n)))
            else {
                return Ok(Err(Errno::Overflow));
            };
            let flag = if is_mtime {
                u32::from(fstflags::MTIM)
            } else {
                u32::from(fstflags::ATIM)
            };
            Ok(Ok((total_ns, flag)))
        }
        _ => Err(component_err(ComponentError::canon(
            "invalid new-timestamp discriminant",
        ))),
    }
}

fn fs_error_code_variant() -> ValType {
    const UNIT_CASES: &[&str] = &[
        "access",
        "already",
        "bad-descriptor",
        "busy",
        "deadlock",
        "quota",
        "exist",
        "file-too-large",
        "illegal-byte-sequence",
        "in-progress",
        "interrupted",
        "invalid",
        "io",
        "is-directory",
        "loop",
        "too-many-links",
        "message-size",
        "name-too-long",
        "no-device",
        "no-entry",
        "no-lock",
        "insufficient-memory",
        "insufficient-space",
        "not-directory",
        "not-empty",
        "not-recoverable",
        "unsupported",
        "no-tty",
        "no-such-device",
        "overflow",
        "not-permitted",
        "pipe",
        "read-only",
        "invalid-seek",
        "text-file-busy",
        "cross-device",
    ];
    let mut cases: Vec<VariantCase> = UNIT_CASES
        .iter()
        .map(|&name| VariantCase {
            name: name.into(),
            ty: None,
        })
        .collect();
    cases.push(VariantCase {
        name: "other".into(),
        ty: Some(ValType::option(ValType::String)),
    });
    ValType::Variant(cases)
}

fn descriptor_stat_type() -> ValType {
    ValType::Record(vec![
        ("type".into(), descriptor_type_variant()),
        ("link-count".into(), ValType::U64),
        ("size".into(), ValType::U64),
        (
            "data-access-timestamp".into(),
            ValType::option(instant_type()),
        ),
        (
            "data-modification-timestamp".into(),
            ValType::option(instant_type()),
        ),
        (
            "status-change-timestamp".into(),
            ValType::option(instant_type()),
        ),
    ])
}

fn directory_entry_type() -> ValType {
    ValType::Record(vec![
        ("type".into(), descriptor_type_variant()),
        ("name".into(), ValType::String),
    ])
}

fn filestat_to_val(info: P3FileStatInfo) -> ComponentVal {
    let opt_ts = |ns: u64| {
        if ns == 0 {
            ComponentVal::none()
        } else {
            ComponentVal::some(ns_to_instant_val(ns))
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
    if matches!(errno, Errno::Again) {
        return ComponentVal::variant(
            36,
            "other",
            Some(ComponentVal::some(ComponentVal::String(
                "would-block".into(),
            ))),
        );
    }
    let (disc, name) = match errno {
        Errno::Acces | Errno::NotCapable => (0, "access"),
        Errno::Already => (1, "already"),
        Errno::Badf => (2, "bad-descriptor"),
        Errno::Busy => (3, "busy"),
        Errno::Deadlk => (4, "deadlock"),
        Errno::Dquot => (5, "quota"),
        Errno::Exist => (6, "exist"),
        Errno::FBig => (7, "file-too-large"),
        Errno::Ilseq => (8, "illegal-byte-sequence"),
        Errno::InProgress => (9, "in-progress"),
        Errno::Intr => (10, "interrupted"),
        Errno::Inval => (11, "invalid"),
        Errno::IsDir => (13, "is-directory"),
        Errno::Loop => (14, "loop"),
        Errno::MLink => (15, "too-many-links"),
        Errno::MsgSize => (16, "message-size"),
        Errno::NameTooLong => (17, "name-too-long"),
        Errno::NoDev => (18, "no-device"),
        Errno::NoEnt => (19, "no-entry"),
        Errno::NoLck => (20, "no-lock"),
        Errno::NoMem => (21, "insufficient-memory"),
        Errno::NoSpc => (22, "insufficient-space"),
        Errno::NotDir => (23, "not-directory"),
        Errno::NotEmpty => (24, "not-empty"),
        Errno::NotRecoverable => (25, "not-recoverable"),
        Errno::NotSup | Errno::NoSys => (26, "unsupported"),
        Errno::Notty => (27, "no-tty"),
        Errno::Nxio => (28, "no-such-device"),
        Errno::Overflow => (29, "overflow"),
        Errno::Perm => (30, "not-permitted"),
        Errno::Pipe => (31, "pipe"),
        Errno::Rofs => (32, "read-only"),
        Errno::SPipe => (33, "invalid-seek"),
        Errno::TxtBsy => (34, "text-file-busy"),
        Errno::Xdev => (35, "cross-device"),
        _ => (12, "io"),
    };
    ComponentVal::variant(disc, name, None)
}

fn flags_word(v: Option<&ComponentVal>) -> Result<u32> {
    match v {
        Some(ComponentVal::Flags(words)) => Ok(words.first().copied().unwrap_or(0)),
        _ => Err(component_err(ComponentError::canon(
            "expected flags argument",
        ))),
    }
}

fn expect_bool(v: Option<&ComponentVal>, name: &str) -> Result<bool> {
    match v {
        Some(ComponentVal::Bool(b)) => Ok(*b),
        _ => Err(component_err(ComponentError::canon(format!(
            "expected bool argument '{name}'"
        )))),
    }
}

fn expect_u32(v: Option<&ComponentVal>, name: &str) -> Result<u32> {
    match v {
        Some(ComponentVal::U32(n)) => Ok(*n),
        _ => Err(component_err(ComponentError::canon(format!(
            "expected u32 argument '{name}'"
        )))),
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
    let (handles, state, _) = factory.entry_for(store, resources)?;
    if let Ok(guard) = state.seeded.lock()
        && let Some(seed) = *guard
    {
        return Ok((seed, Arc::clone(&state)));
    }
    let raw = handles.random_bytes(store, factory.get_ctx.as_ref(), 16)?;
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

/// Official `wasi:sockets/types@0.3.0::error-code` variant cases.
#[derive(Clone, Debug, PartialEq, Eq)]
enum P3SocketErrorCode {
    AccessDenied,
    NotSupported,
    InvalidArgument,
    OutOfMemory,
    Timeout,
    InvalidState,
    AddressNotBindable,
    AddressInUse,
    RemoteUnreachable,
    ConnectionRefused,
    ConnectionBroken,
    ConnectionReset,
    ConnectionAborted,
    DatagramTooLarge,
    Other(Option<String>),
}

impl P3SocketErrorCode {
    fn to_val(&self) -> ComponentVal {
        match self {
            Self::AccessDenied => ComponentVal::variant(0, "access-denied", None),
            Self::NotSupported => ComponentVal::variant(1, "not-supported", None),
            Self::InvalidArgument => ComponentVal::variant(2, "invalid-argument", None),
            Self::OutOfMemory => ComponentVal::variant(3, "out-of-memory", None),
            Self::Timeout => ComponentVal::variant(4, "timeout", None),
            Self::InvalidState => ComponentVal::variant(5, "invalid-state", None),
            Self::AddressNotBindable => ComponentVal::variant(6, "address-not-bindable", None),
            Self::AddressInUse => ComponentVal::variant(7, "address-in-use", None),
            Self::RemoteUnreachable => ComponentVal::variant(8, "remote-unreachable", None),
            Self::ConnectionRefused => ComponentVal::variant(9, "connection-refused", None),
            Self::ConnectionBroken => ComponentVal::variant(10, "connection-broken", None),
            Self::ConnectionReset => ComponentVal::variant(11, "connection-reset", None),
            Self::ConnectionAborted => ComponentVal::variant(12, "connection-aborted", None),
            Self::DatagramTooLarge => ComponentVal::variant(13, "datagram-too-large", None),
            Self::Other(msg) => ComponentVal::variant(
                14,
                "other",
                Some(match msg {
                    Some(s) => ComponentVal::some(ComponentVal::String(s.clone())),
                    None => ComponentVal::none(),
                }),
            ),
        }
    }
}

fn p3_socket_error_type() -> ValType {
    const UNIT_CASES: &[&str] = &[
        "access-denied",
        "not-supported",
        "invalid-argument",
        "out-of-memory",
        "timeout",
        "invalid-state",
        "address-not-bindable",
        "address-in-use",
        "remote-unreachable",
        "connection-refused",
        "connection-broken",
        "connection-reset",
        "connection-aborted",
        "datagram-too-large",
    ];
    let mut cases: Vec<VariantCase> = UNIT_CASES
        .iter()
        .map(|&name| VariantCase {
            name: name.into(),
            ty: None,
        })
        .collect();
    cases.push(VariantCase {
        name: "other".into(),
        ty: Some(ValType::option(ValType::String)),
    });
    ValType::Variant(cases)
}

fn io_err_to_p3_socket_error(err: &io::Error) -> P3SocketErrorCode {
    match err.kind() {
        io::ErrorKind::PermissionDenied => P3SocketErrorCode::AccessDenied,
        io::ErrorKind::AddrInUse => P3SocketErrorCode::AddressInUse,
        io::ErrorKind::AddrNotAvailable => P3SocketErrorCode::AddressNotBindable,
        io::ErrorKind::ConnectionRefused => P3SocketErrorCode::ConnectionRefused,
        io::ErrorKind::BrokenPipe => P3SocketErrorCode::ConnectionBroken,
        io::ErrorKind::ConnectionReset => P3SocketErrorCode::ConnectionReset,
        io::ErrorKind::ConnectionAborted => P3SocketErrorCode::ConnectionAborted,
        io::ErrorKind::HostUnreachable
        | io::ErrorKind::NetworkUnreachable
        | io::ErrorKind::NetworkDown => P3SocketErrorCode::RemoteUnreachable,
        io::ErrorKind::TimedOut => P3SocketErrorCode::Timeout,
        io::ErrorKind::InvalidInput => P3SocketErrorCode::InvalidArgument,
        io::ErrorKind::Unsupported => P3SocketErrorCode::NotSupported,
        io::ErrorKind::OutOfMemory => P3SocketErrorCode::OutOfMemory,
        _ => {
            // Detect EMSGSIZE across platforms without unsafe code.
            #[cfg(target_os = "linux")]
            if err.raw_os_error() == Some(90) {
                return P3SocketErrorCode::DatagramTooLarge;
            }
            #[cfg(target_os = "macos")]
            if err.raw_os_error() == Some(40) {
                return P3SocketErrorCode::DatagramTooLarge;
            }
            #[cfg(windows)]
            if err.raw_os_error() == Some(10040) {
                return P3SocketErrorCode::DatagramTooLarge;
            }
            P3SocketErrorCode::Other(Some(err.to_string()))
        }
    }
}

/// Official `wasi:sockets/ip-name-lookup@0.3.0::error-code` variant cases.
#[derive(Clone, Debug, PartialEq, Eq)]
enum P3DnsErrorCode {
    AccessDenied,
    InvalidArgument,
    NameUnresolvable,
    #[allow(dead_code)]
    TemporaryResolverFailure,
    #[allow(dead_code)]
    PermanentResolverFailure,
    #[allow(dead_code)]
    Other(Option<String>),
}

impl P3DnsErrorCode {
    fn to_val(&self) -> ComponentVal {
        match self {
            Self::AccessDenied => ComponentVal::variant(0, "access-denied", None),
            Self::InvalidArgument => ComponentVal::variant(1, "invalid-argument", None),
            Self::NameUnresolvable => ComponentVal::variant(2, "name-unresolvable", None),
            Self::TemporaryResolverFailure => {
                ComponentVal::variant(3, "temporary-resolver-failure", None)
            }
            Self::PermanentResolverFailure => {
                ComponentVal::variant(4, "permanent-resolver-failure", None)
            }
            Self::Other(msg) => ComponentVal::variant(
                5,
                "other",
                Some(match msg {
                    Some(s) => ComponentVal::some(ComponentVal::String(s.clone())),
                    None => ComponentVal::none(),
                }),
            ),
        }
    }
}

fn p3_dns_error_type() -> ValType {
    const UNIT_CASES: &[&str] = &[
        "access-denied",
        "invalid-argument",
        "name-unresolvable",
        "temporary-resolver-failure",
        "permanent-resolver-failure",
    ];
    let mut cases: Vec<VariantCase> = UNIT_CASES
        .iter()
        .map(|&name| VariantCase {
            name: name.into(),
            ty: None,
        })
        .collect();
    cases.push(VariantCase {
        name: "other".into(),
        ty: Some(ValType::option(ValType::String)),
    });
    ValType::Variant(cases)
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

/// Chooses an implicit bind address matching `family` and permitted by `policy` (preferring
/// `0.0.0.0:0` / `[::]:0`, falling back to `127.0.0.1:0` / `[::1]:0` under `AllowLoopbackOnly`).
fn implicit_bind_addr_for_policy(
    family: P3IpAddressFamily,
    policy: &WasiNetPolicy,
) -> std::result::Result<SocketAddr, P3SocketErrorCode> {
    let (unspec, loopback) = match family {
        P3IpAddressFamily::Ipv4 => (
            SocketAddr::new(IpAddr::V4(Ipv4Addr::UNSPECIFIED), 0),
            SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 0),
        ),
        P3IpAddressFamily::Ipv6 => (
            SocketAddr::new(IpAddr::V6(Ipv6Addr::UNSPECIFIED), 0),
            SocketAddr::new(IpAddr::V6(Ipv6Addr::LOCALHOST), 0),
        ),
    };
    if policy.permits_socket_addr(unspec) {
        Ok(unspec)
    } else if policy.permits_socket_addr(loopback) {
        Ok(loopback)
    } else {
        Err(P3SocketErrorCode::AccessDenied)
    }
}

/// Cooperative async TCP connect future waking the active [`crate::AsyncComponentRuntime`]
/// without blocking the reactor thread.
struct AsyncTcpConnectFuture {
    done: Arc<AtomicBool>,
    result: Arc<Mutex<Option<std::result::Result<TcpStream, P3SocketErrorCode>>>>,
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
                    Err(e) => Err(io_err_to_p3_socket_error(&e)),
                },
                Err(e) => Err(io_err_to_p3_socket_error(&e)),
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
    type Output = std::result::Result<TcpStream, P3SocketErrorCode>;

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
    type Output = std::result::Result<(), P3SocketErrorCode>;

    fn poll(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
        let this = self.get_mut();
        while this.pos < this.data.len() {
            if let Some(dl) = this.deadline
                && Instant::now() >= dl
            {
                this.io_guard = None;
                this.timer.cancel();
                return Poll::Ready(Err(P3SocketErrorCode::Timeout));
            }
            let mut s_ref = this.stream;
            match s_ref.write(&this.data[this.pos..]) {
                Ok(0) => {
                    this.io_guard = None;
                    this.timer.cancel();
                    return Poll::Ready(Err(P3SocketErrorCode::ConnectionBroken));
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
                    return Poll::Ready(Err(io_err_to_p3_socket_error(&e)));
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

/// Cooperative nonblocking `UdpSocket` send future multiplexed directly on [`OsReactor`].
struct AsyncUdpSendFuture<'a> {
    socket: &'a UdpSocket,
    data: &'a [u8],
    target: Option<SocketAddr>,
    deadline: Option<Instant>,
    io_guard: Option<ReactorIoGuard>,
    timer: TimerRegistration,
}

impl<'a> AsyncUdpSendFuture<'a> {
    fn new(
        socket: &'a UdpSocket,
        data: &'a [u8],
        target: Option<SocketAddr>,
        deadline: Option<Instant>,
    ) -> Self {
        Self {
            socket,
            data,
            target,
            deadline,
            io_guard: None,
            timer: TimerRegistration::new(),
        }
    }
}

impl Future for AsyncUdpSendFuture<'_> {
    type Output = std::result::Result<(), P3SocketErrorCode>;

    fn poll(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
        let this = self.get_mut();
        loop {
            if let Some(dl) = this.deadline
                && Instant::now() >= dl
            {
                this.io_guard = None;
                this.timer.cancel();
                return Poll::Ready(Err(P3SocketErrorCode::Timeout));
            }
            let res = match this.target {
                Some(addr) => this.socket.send_to(this.data, addr),
                None => this.socket.send(this.data),
            };
            match res {
                Ok(_) => {
                    this.io_guard = None;
                    this.timer.cancel();
                    return Poll::Ready(Ok(()));
                }
                Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
                Err(e) if e.kind() == io::ErrorKind::WouldBlock => {
                    this.io_guard = None;
                    if let Some(Ok(guard)) =
                        register_current_udp_socket(this.socket, ReactorInterest::WRITABLE, cx)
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
                    return Poll::Ready(Err(io_err_to_p3_socket_error(&e)));
                }
            }
        }
    }
}

/// Cooperative nonblocking `UdpSocket` receive future multiplexed directly on [`OsReactor`].
struct AsyncUdpRecvFuture<'a> {
    socket: &'a UdpSocket,
    connected_remote: Option<SocketAddr>,
    deadline: Option<Instant>,
    io_guard: Option<ReactorIoGuard>,
    timer: TimerRegistration,
}

impl<'a> AsyncUdpRecvFuture<'a> {
    fn new(
        socket: &'a UdpSocket,
        connected_remote: Option<SocketAddr>,
        deadline: Option<Instant>,
    ) -> Self {
        Self {
            socket,
            connected_remote,
            deadline,
            io_guard: None,
            timer: TimerRegistration::new(),
        }
    }
}

impl Future for AsyncUdpRecvFuture<'_> {
    type Output = std::result::Result<(Vec<u8>, SocketAddr), P3SocketErrorCode>;

    fn poll(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
        let this = self.get_mut();
        let mut buf = vec![0u8; MAX_UDP_DATAGRAM_BYTES];
        loop {
            if let Some(dl) = this.deadline
                && Instant::now() >= dl
            {
                this.io_guard = None;
                this.timer.cancel();
                return Poll::Ready(Err(P3SocketErrorCode::Timeout));
            }
            let res = if let Some(remote) = this.connected_remote {
                this.socket.recv(&mut buf).map(|n| (n, remote))
            } else {
                this.socket.recv_from(&mut buf)
            };
            match res {
                Ok((n, peer)) => {
                    this.io_guard = None;
                    this.timer.cancel();
                    buf.truncate(n);
                    return Poll::Ready(Ok((buf, peer)));
                }
                Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
                Err(e) if e.kind() == io::ErrorKind::WouldBlock => {
                    this.io_guard = None;
                    if let Some(Ok(guard)) =
                        register_current_udp_socket(this.socket, ReactorInterest::READABLE, cx)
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
                    return Poll::Ready(Err(io_err_to_p3_socket_error(&e)));
                }
            }
        }
    }
}

#[derive(Clone, Copy, Debug)]
struct P3TcpSocketOptions {
    listen_backlog: u64,
    keep_alive_enabled: bool,
    keep_alive_idle_ns: u64,
    keep_alive_interval_ns: u64,
    keep_alive_count: u32,
    hop_limit: u8,
    recv_buf_size: u64,
    send_buf_size: u64,
}

impl Default for P3TcpSocketOptions {
    fn default() -> Self {
        Self {
            listen_backlog: 128,
            keep_alive_enabled: false,
            keep_alive_idle_ns: 7_200_000_000_000,
            keep_alive_interval_ns: 75_000_000_000,
            keep_alive_count: 9,
            hop_limit: 64,
            recv_buf_size: 65_536,
            send_buf_size: 65_536,
        }
    }
}

enum P3TcpState {
    Unbound,
    Bound(TcpListener),
    Listening {
        listener: Arc<TcpListener>,
    },
    Connecting,
    Connected {
        stream: Arc<TcpStream>,
        sending: bool,
        receiving: bool,
    },
    Closed,
}

/// Shared TCP socket state. Per WASI 0.3.0 shared-ownership semantics, dropping the `tcp-socket`
/// resource handle does NOT stop derived `listen`/`send`/`receive` pumps; each derived pump holds
/// an `Arc` to the OS socket and `slot` and stops only when its own stream closes.
struct P3TcpSocketInner {
    family: P3IpAddressFamily,
    state: P3TcpState,
    opts: P3TcpSocketOptions,
    slot: Arc<SocketSlotGuard>,
}

struct P3TcpSocket {
    inner: Arc<Mutex<P3TcpSocketInner>>,
}

enum P3UdpState {
    Unbound,
    Bound {
        socket: Arc<UdpSocket>,
        remote: Option<SocketAddr>,
    },
}

struct P3UdpSocketInner {
    family: P3IpAddressFamily,
    state: P3UdpState,
    unicast_hop_limit: u8,
    recv_buf_size: u64,
    send_buf_size: u64,
    _slot: SocketSlotGuard,
}

struct P3UdpSocket {
    inner: Arc<Mutex<P3UdpSocketInner>>,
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

/// Pumps incoming bytes from a nonblocking `TcpStream` into a WASI 0.3 `stream<u8>` + reserved
/// completion `future<result<_, error-code>>` driven by [`OsReactor`].
///
/// Preserves every byte under buffer pressure by pausing socket reads while `pending` is non-empty
/// or a write is in flight, registering at most one waitable-set waker and one buffer waker at a
/// time, waking immediately when the reader endpoint closes (issuing `Shutdown::Read`), and
/// keeping `stream` + `_slot` alive independently of the parent `tcp-socket` handle.
fn spawn_tcp_rx_pump(
    stream: Arc<TcpStream>,
    _slot: Arc<SocketSlotGuard>,
    async_state: Arc<Mutex<AsyncStateTable>>,
    stream_w: u32,
    fut_w: u32,
    initial: Vec<u8>,
) {
    let reactor = OsReactor::new().ok();
    let notify = CondvarWaker::new();
    let wake_waker = reactor.as_ref().map_or_else(
        || Waker::from(Arc::clone(&notify)),
        |r| Waker::from(Arc::new(ReactorWakerAdapter(r.waker()))),
    );
    let reader_closed = Arc::new(AtomicBool::new(false));
    {
        let closed_flag = Arc::clone(&reader_closed);
        let stream_for_drop = Arc::clone(&stream);
        let wake_for_drop = wake_waker.clone();
        let notify_for_drop = Arc::clone(&notify);
        if let Ok(mut guard) = async_state.lock() {
            if !guard.stream_has_readable(stream_w).unwrap_or(false) {
                closed_flag.store(true, Ordering::Release);
            } else {
                let _ = guard.stream_set_on_readable_drop(stream_w, move |_| {
                    closed_flag.store(true, Ordering::Release);
                    let _ = stream_for_drop.shutdown(Shutdown::Read);
                    wake_for_drop.wake_by_ref();
                    notify_for_drop.wake_by_ref();
                });
            }
        }
    }

    let weak_table = Arc::downgrade(&async_state);
    drop(async_state);
    thread::spawn(move || {
        let _keep_slot_alive = _slot;

        let token = ReactorToken(1);
        let mut socket_registered = false;
        let mut events: Vec<ReactorEvent> = Vec::with_capacity(8);
        let mut buf = [0u8; 8192];
        let mut pending: VecDeque<u8> = VecDeque::from(initial);
        let mut set_opt: Option<u32> = None;
        let mut ws_waker_tok: Option<u64> = None;
        let mut buf_waker_tok: Option<u64> = None;
        let mut pending_write = false;
        let mut completion: ComponentVal = ComponentVal::ok(None);

        'pump: loop {
            if reader_closed.load(Ordering::Acquire) {
                break;
            }
            let Some(table) = weak_table.upgrade() else {
                return;
            };

            // 1) Drain any in-flight write or buffered `pending` bytes before reading more from OS.
            if pending_write || !pending.is_empty() {
                if socket_registered && let Some(r) = &reactor {
                    let _ = r.deregister_token(token);
                    socket_registered = false;
                }
                let mut wait_for_guest = false;
                {
                    let Ok(mut guard) = table.lock() else {
                        return;
                    };
                    if let (Some(s), Some(tok)) = (set_opt, ws_waker_tok.take()) {
                        guard.unregister_waitable_set_waker_in(HOST_ASYNC_INSTANCE_ID, s, tok);
                    }
                    if let Some(tok) = buf_waker_tok.take() {
                        guard.unregister_buffer_waker(tok);
                    }
                    if !guard.stream_has_readable(stream_w).unwrap_or(false) {
                        break 'pump;
                    }

                    if pending_write {
                        if let Some(s) = set_opt
                            && let Ok(Some(ev)) = guard.waitable_set_poll(s)
                            && ev.code == AsyncEventCode::StreamWrite
                        {
                            pending_write = false;
                            let status = AsyncResultCode::status(ev.payload);
                            if status == AsyncResultCode::DROPPED
                                || status == AsyncResultCode::CANCELLED
                            {
                                break 'pump;
                            }
                        } else {
                            if let Some(s) = set_opt {
                                ws_waker_tok = guard
                                    .register_waitable_set_waker_in(
                                        HOST_ASYNC_INSTANCE_ID,
                                        s,
                                        wake_waker.clone(),
                                    )
                                    .ok();
                            }
                            wait_for_guest = true;
                        }
                    }

                    if !pending_write && !pending.is_empty() {
                        let free = guard
                            .max_buffered_items()
                            .saturating_sub(guard.buffered_items());
                        let take_n = pending.len().min(STREAM_CHUNK_ITEMS).min(free);
                        if take_n > 0 {
                            let chunk: Vec<ComponentVal> = pending
                                .iter()
                                .take(take_n)
                                .copied()
                                .map(ComponentVal::U8)
                                .collect();
                            match guard.stream_write(stream_w, chunk) {
                                Ok(code) if AsyncResultCode::is_blocked(code) => {
                                    // Because `take_n <= free`, all `take_n` items are staged.
                                    pending.drain(..take_n);
                                    pending_write = true;
                                    wait_for_guest = true;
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
                                        ws_waker_tok = guard
                                            .register_waitable_set_waker_in(
                                                HOST_ASYNC_INSTANCE_ID,
                                                s,
                                                wake_waker.clone(),
                                            )
                                            .ok();
                                    }
                                }
                                Ok(code) => {
                                    let status = AsyncResultCode::status(code);
                                    let written =
                                        (AsyncResultCode::count(code) as usize).min(take_n);
                                    pending.drain(..written);
                                    if status == AsyncResultCode::DROPPED
                                        || status == AsyncResultCode::CANCELLED
                                    {
                                        break 'pump;
                                    }
                                }
                                Err(_) => break 'pump,
                            }
                        } else {
                            buf_waker_tok = Some(guard.register_buffer_waker(wake_waker.clone()));
                            wait_for_guest = true;
                        }
                    }
                }
                if wait_for_guest {
                    if let Some(r) = &reactor {
                        let _ = r.poll(&mut events, Some(Duration::from_millis(25)));
                    } else {
                        notify.wait_timeout(Duration::from_millis(25));
                    }
                }
                continue;
            }

            // 2) `pending` is empty and no write is pending: attempt nonblocking OS socket read.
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
                        if !socket_registered
                            && r.register_tcp_stream(&stream, token, ReactorInterest::READABLE)
                                .is_ok()
                        {
                            socket_registered = true;
                        }
                        let _ = r.poll(&mut events, Some(Duration::from_millis(50)));
                    } else {
                        notify.wait_timeout(Duration::from_millis(5));
                    }
                }
                Err(e) => {
                    completion = ComponentVal::err(Some(io_err_to_p3_socket_error(&e).to_val()));
                    break 'pump;
                }
            }
        }

        if socket_registered && let Some(r) = &reactor {
            let _ = r.deregister_token(token);
        }
        if let Some(table) = weak_table.upgrade()
            && let Ok(mut guard) = table.lock()
        {
            if let (Some(s), Some(tok)) = (set_opt, ws_waker_tok.take()) {
                guard.unregister_waitable_set_waker_in(HOST_ASYNC_INSTANCE_ID, s, tok);
            }
            if let Some(tok) = buf_waker_tok.take() {
                guard.unregister_buffer_waker(tok);
            }
            if pending_write {
                let _ = guard.stream_cancel_write(stream_w);
            }
            if let Some(s) = set_opt {
                let _ = guard.waitable_join(stream_w, 0);
                let _ = guard.waitable_set_drop(s);
            }
            let _ = guard.stream_drop_writable(stream_w);
        }
        write_future_reliably_on_thread(&weak_table, fut_w, completion, &notify);
    });
}

/// Pumps outgoing bytes from a WASI 0.3 `stream<u8>` into a nonblocking `TcpStream`, sending
/// `Shutdown::Write` (FIN) when the stream reaches EOF and reliably resolving the completion
/// `future<result<_, error-code>>`.
fn spawn_tcp_send_pump(
    stream: Arc<TcpStream>,
    _slot: Arc<SocketSlotGuard>,
    async_state: Arc<Mutex<AsyncStateTable>>,
    readable: u32,
    fut_w: u32,
    io_timeout: Duration,
) {
    let weak_table = Arc::downgrade(&async_state);
    thread::spawn(move || {
        let _keep_slot_alive = _slot;
        let reactor = OsReactor::new().ok();
        let notify = CondvarWaker::new();
        let wake_waker = reactor.as_ref().map_or_else(
            || Waker::from(Arc::clone(&notify)),
            |r| Waker::from(Arc::new(ReactorWakerAdapter(r.waker()))),
        );
        let token = ReactorToken(1);
        let mut events: Vec<ReactorEvent> = Vec::with_capacity(8);
        let mut set_opt: Option<u32> = None;
        let mut ws_waker_tok: Option<u64> = None;
        let mut pending_read = false;
        let mut completion: ComponentVal = ComponentVal::ok(None);
        let mut reached_eof = false;

        'send: loop {
            let Some(table) = weak_table.upgrade() else {
                return;
            };
            let chunk_opt = {
                let Ok(mut guard) = table.lock() else {
                    return;
                };
                if let (Some(set), Some(tok)) = (set_opt, ws_waker_tok.take()) {
                    guard.unregister_waitable_set_waker_in(HOST_ASYNC_INSTANCE_ID, set, tok);
                }
                if pending_read {
                    if let Some(set) = set_opt
                        && let Ok(Some(ev)) = guard.waitable_set_poll(set)
                        && ev.code == AsyncEventCode::StreamRead
                    {
                        pending_read = false;
                        let count = AsyncResultCode::count(ev.payload);
                        if count > 0 {
                            match guard.stream_take_delivered(readable) {
                                Ok(items) => {
                                    let mut bytes = Vec::with_capacity(items.len());
                                    if decode_u8_items(items, &mut bytes).is_err() {
                                        completion = ComponentVal::err(Some(
                                            P3SocketErrorCode::InvalidArgument.to_val(),
                                        ));
                                        break 'send;
                                    }
                                    Some(bytes)
                                }
                                Err(_) => break 'send,
                            }
                        } else {
                            let status = AsyncResultCode::status(ev.payload);
                            if status == AsyncResultCode::DROPPED
                                || status == AsyncResultCode::CANCELLED
                            {
                                reached_eof = true;
                                break 'send;
                            }
                            None
                        }
                    } else {
                        if let Some(set) = set_opt {
                            ws_waker_tok = guard
                                .register_waitable_set_waker_in(
                                    HOST_ASYNC_INSTANCE_ID,
                                    set,
                                    wake_waker.clone(),
                                )
                                .ok();
                        }
                        None
                    }
                } else {
                    match guard.stream_read(readable, STREAM_CHUNK_ITEMS) {
                        Ok((code, _)) if AsyncResultCode::is_blocked(code) => {
                            pending_read = true;
                            let set = match set_opt {
                                Some(s) => s,
                                None => match guard.waitable_set_new() {
                                    Ok(s) => {
                                        if guard.waitable_join(readable, s).is_ok() {
                                            set_opt = Some(s);
                                            s
                                        } else {
                                            let _ = guard.waitable_set_drop(s);
                                            break 'send;
                                        }
                                    }
                                    Err(_) => break 'send,
                                },
                            };
                            ws_waker_tok = guard
                                .register_waitable_set_waker_in(
                                    HOST_ASYNC_INSTANCE_ID,
                                    set,
                                    wake_waker.clone(),
                                )
                                .ok();
                            None
                        }
                        Ok((code, items)) => {
                            if !items.is_empty() {
                                let mut bytes = Vec::with_capacity(items.len());
                                if decode_u8_items(items, &mut bytes).is_err() {
                                    completion = ComponentVal::err(Some(
                                        P3SocketErrorCode::InvalidArgument.to_val(),
                                    ));
                                    break 'send;
                                }
                                Some(bytes)
                            } else {
                                let status = AsyncResultCode::status(code);
                                if status == AsyncResultCode::DROPPED
                                    || status == AsyncResultCode::CANCELLED
                                {
                                    reached_eof = true;
                                    break 'send;
                                }
                                None
                            }
                        }
                        Err(_) => break 'send,
                    }
                }
            };

            if let Some(chunk) = chunk_opt {
                let deadline = Instant::now() + io_timeout;
                let mut pos = 0usize;
                let mut write_registered = false;
                while pos < chunk.len() {
                    if Instant::now() >= deadline {
                        if write_registered && let Some(r) = &reactor {
                            let _ = r.deregister_token(token);
                        }
                        completion = ComponentVal::err(Some(P3SocketErrorCode::Timeout.to_val()));
                        break 'send;
                    }
                    let mut s_ref: &TcpStream = &stream;
                    match s_ref.write(&chunk[pos..]) {
                        Ok(0) => {
                            if write_registered && let Some(r) = &reactor {
                                let _ = r.deregister_token(token);
                            }
                            completion = ComponentVal::err(Some(
                                P3SocketErrorCode::ConnectionBroken.to_val(),
                            ));
                            break 'send;
                        }
                        Ok(n) => {
                            pos += n;
                        }
                        Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
                        Err(e) if e.kind() == io::ErrorKind::WouldBlock => {
                            let rem = deadline
                                .saturating_duration_since(Instant::now())
                                .min(Duration::from_millis(25));
                            if let Some(r) = &reactor {
                                if !write_registered
                                    && r.register_tcp_stream(
                                        &stream,
                                        token,
                                        ReactorInterest::WRITABLE,
                                    )
                                    .is_ok()
                                {
                                    write_registered = true;
                                }
                                let _ = r.poll(&mut events, Some(rem));
                            } else {
                                notify.wait_timeout(rem.min(Duration::from_millis(5)));
                            }
                        }
                        Err(e) => {
                            if write_registered && let Some(r) = &reactor {
                                let _ = r.deregister_token(token);
                            }
                            completion =
                                ComponentVal::err(Some(io_err_to_p3_socket_error(&e).to_val()));
                            break 'send;
                        }
                    }
                }
                if write_registered && let Some(r) = &reactor {
                    let _ = r.deregister_token(token);
                }
                continue;
            }

            if pending_read {
                if let Some(r) = &reactor {
                    let _ = r.poll(&mut events, Some(Duration::from_millis(25)));
                } else {
                    notify.wait_timeout(Duration::from_millis(25));
                }
            }
        }

        if reached_eof {
            let _ = stream.shutdown(Shutdown::Write);
        }

        if let Some(table) = weak_table.upgrade()
            && let Ok(mut guard) = table.lock()
        {
            if let (Some(set), Some(tok)) = (set_opt, ws_waker_tok.take()) {
                guard.unregister_waitable_set_waker_in(HOST_ASYNC_INSTANCE_ID, set, tok);
            }
            if pending_read {
                let _ = guard.stream_cancel_read(readable);
            }
            if let Some(set) = set_opt {
                let _ = guard.waitable_join(readable, 0);
                let _ = guard.waitable_set_drop(set);
            }
            let _ = guard.stream_drop_readable(readable);
        }
        write_future_reliably_on_thread(&weak_table, fut_w, completion, &notify);
    });
}

/// Pumps accepted TCP connections from a nonblocking `TcpListener` into a WASI 0.3
/// `stream<own<tcp-socket>>` driven by [`OsReactor`].
///
/// Registers an `on_readable_drop` cleanup hook so dropping the listen stream immediately wakes
/// the pump AND drops every queued undelivered `own<tcp-socket>` from [`ResourceTable`], freeing
/// all accepted OS sockets and [`SocketSlotGuard`] quota slots without leaking.
#[allow(clippy::too_many_arguments)]
fn spawn_tcp_accept_pump(
    listener: Arc<TcpListener>,
    _slot: Arc<SocketSlotGuard>,
    family: P3IpAddressFamily,
    opts: P3TcpSocketOptions,
    quota: SocketQuota,
    tcp_socket_ty: ResourceTypeId,
    resources: Arc<Mutex<ResourceTable>>,
    async_state: Arc<Mutex<AsyncStateTable>>,
    stream_w: u32,
) {
    let weak_res = Arc::downgrade(&resources);
    let weak_table = Arc::downgrade(&async_state);
    let reactor = OsReactor::new().ok();
    let notify = CondvarWaker::new();
    let wake_waker = reactor.as_ref().map_or_else(
        || Waker::from(Arc::clone(&notify)),
        |r| Waker::from(Arc::new(ReactorWakerAdapter(r.waker()))),
    );
    let reader_closed = Arc::new(AtomicBool::new(false));
    {
        let closed_flag = Arc::clone(&reader_closed);
        let weak_res_for_drop = Weak::clone(&weak_res);
        let wake_for_drop = wake_waker.clone();
        let notify_for_drop = Arc::clone(&notify);
        if let Ok(mut guard) = async_state.lock() {
            if !guard.stream_has_readable(stream_w).unwrap_or(false) {
                closed_flag.store(true, Ordering::Release);
            } else {
                let _ = guard.stream_set_on_readable_drop(stream_w, move |undelivered| {
                    closed_flag.store(true, Ordering::Release);
                    drop_undelivered_resources(&weak_res_for_drop, undelivered);
                    wake_for_drop.wake_by_ref();
                    notify_for_drop.wake_by_ref();
                });
            }
        }
    }
    drop(resources);
    drop(async_state);

    thread::spawn(move || {
        let _keep_slot_alive = _slot;

        let token = ReactorToken(1);
        let mut listener_registered = false;
        let mut events: Vec<ReactorEvent> = Vec::with_capacity(8);
        let mut pending_handle: Option<ResourceHandle> = None;
        let mut pending_write = false;
        let mut set_opt: Option<u32> = None;
        let mut ws_waker_tok: Option<u64> = None;
        let mut buf_waker_tok: Option<u64> = None;

        'accept: loop {
            if reader_closed.load(Ordering::Acquire) {
                break;
            }
            let (Some(res_table), Some(table)) = (weak_res.upgrade(), weak_table.upgrade()) else {
                break;
            };

            // 1) Push any pending accepted handle or wait for an in-flight write to complete.
            if pending_write || pending_handle.is_some() {
                if listener_registered && let Some(r) = &reactor {
                    let _ = r.deregister_token(token);
                    listener_registered = false;
                }
                let mut wait_for_guest = false;
                {
                    let Ok(mut guard) = table.lock() else {
                        break 'accept;
                    };
                    if let (Some(s), Some(tok)) = (set_opt, ws_waker_tok.take()) {
                        guard.unregister_waitable_set_waker_in(HOST_ASYNC_INSTANCE_ID, s, tok);
                    }
                    if let Some(tok) = buf_waker_tok.take() {
                        guard.unregister_buffer_waker(tok);
                    }
                    if !guard.stream_has_readable(stream_w).unwrap_or(false) {
                        break 'accept;
                    }

                    if pending_write {
                        if let Some(s) = set_opt
                            && let Ok(Some(ev)) = guard.waitable_set_poll(s)
                            && ev.code == AsyncEventCode::StreamWrite
                        {
                            pending_write = false;
                            let status = AsyncResultCode::status(ev.payload);
                            if status == AsyncResultCode::DROPPED
                                || status == AsyncResultCode::CANCELLED
                            {
                                break 'accept;
                            }
                        } else {
                            if let Some(s) = set_opt {
                                ws_waker_tok = guard
                                    .register_waitable_set_waker_in(
                                        HOST_ASYNC_INSTANCE_ID,
                                        s,
                                        wake_waker.clone(),
                                    )
                                    .ok();
                            }
                            wait_for_guest = true;
                        }
                    }

                    if !pending_write && let Some(handle) = pending_handle {
                        let free = guard
                            .max_buffered_items()
                            .saturating_sub(guard.buffered_items());
                        if free > 0 {
                            match guard.stream_write(stream_w, vec![ComponentVal::Own(handle)]) {
                                Ok(code) if AsyncResultCode::is_blocked(code) => {
                                    pending_handle = None;
                                    pending_write = true;
                                    wait_for_guest = true;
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
                                        ws_waker_tok = guard
                                            .register_waitable_set_waker_in(
                                                HOST_ASYNC_INSTANCE_ID,
                                                s,
                                                wake_waker.clone(),
                                            )
                                            .ok();
                                    }
                                }
                                Ok(code) => {
                                    let status = AsyncResultCode::status(code);
                                    if AsyncResultCode::count(code) >= 1 {
                                        pending_handle = None;
                                    }
                                    if status == AsyncResultCode::DROPPED
                                        || status == AsyncResultCode::CANCELLED
                                    {
                                        break 'accept;
                                    }
                                }
                                Err(_) => break 'accept,
                            }
                        } else {
                            buf_waker_tok = Some(guard.register_buffer_waker(wake_waker.clone()));
                            wait_for_guest = true;
                        }
                    }
                }
                if wait_for_guest {
                    if let Some(r) = &reactor {
                        let _ = r.poll(&mut events, Some(Duration::from_millis(25)));
                    } else {
                        notify.wait_timeout(Duration::from_millis(25));
                    }
                }
                continue;
            }

            // 2) Ready to accept a new inbound connection.
            match listener.accept() {
                Ok((stream, _peer)) => {
                    if stream.set_nonblocking(true).is_err() {
                        continue;
                    }
                    let Ok(slot) = quota.try_acquire() else {
                        // Quota currently saturated; wait briefly instead of busy-spinning.
                        if let Some(r) = &reactor {
                            let _ = r.poll(&mut events, Some(Duration::from_millis(25)));
                        } else {
                            notify.wait_timeout(Duration::from_millis(25));
                        }
                        continue;
                    };
                    let sock = P3TcpSocket {
                        inner: Arc::new(Mutex::new(P3TcpSocketInner {
                            family,
                            state: P3TcpState::Connected {
                                stream: Arc::new(stream),
                                sending: false,
                                receiving: false,
                            },
                            opts,
                            slot: Arc::new(slot),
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
                    pending_handle = Some(handle);
                }
                Err(e) if e.kind() == io::ErrorKind::WouldBlock => {
                    if let Some(r) = &reactor {
                        if !listener_registered
                            && r.register_tcp_listener(&listener, token, ReactorInterest::READABLE)
                                .is_ok()
                        {
                            listener_registered = true;
                        }
                        let _ = r.poll(&mut events, Some(Duration::from_millis(50)));
                    } else {
                        notify.wait_timeout(Duration::from_millis(5));
                    }
                }
                Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
                Err(_) => break 'accept,
            }
        }

        if listener_registered && let Some(r) = &reactor {
            let _ = r.deregister_token(token);
        }
        if let Some(h) = pending_handle.take()
            && let Some(res_table) = weak_res.upgrade()
            && let Ok(mut rguard) = res_table.lock()
        {
            let _ = rguard.drop_handle(h.type_id, h.table_id);
        }
        let cancelled_items = if let Some(table) = weak_table.upgrade()
            && let Ok(mut guard) = table.lock()
        {
            if let (Some(s), Some(tok)) = (set_opt, ws_waker_tok.take()) {
                guard.unregister_waitable_set_waker_in(HOST_ASYNC_INSTANCE_ID, s, tok);
            }
            if let Some(tok) = buf_waker_tok.take() {
                guard.unregister_buffer_waker(tok);
            }
            let cancelled = if pending_write {
                guard
                    .stream_cancel_write_with_items(stream_w)
                    .map(|(_, items)| items)
                    .unwrap_or_default()
            } else {
                Vec::new()
            };
            if let Some(s) = set_opt {
                let _ = guard.waitable_join(stream_w, 0);
                let _ = guard.waitable_set_drop(s);
            }
            let _ = guard.stream_drop_writable(stream_w);
            cancelled
        } else {
            Vec::new()
        };
        drop_undelivered_resources(&weak_res, cancelled_items);
    });
}

/// Checks whether `policy` permits `ip` for port-independent DNS resolution (e.g.
/// `wasi:sockets/ip-name-lookup::resolve-addresses`), honoring port-scoped allowlist entries
/// regardless of port.
fn policy_permits_ip_any_port(
    policy: &WasiNetPolicy,
    ip: IpAddr,
    queried_host: Option<&str>,
) -> bool {
    match policy {
        WasiNetPolicy::DenyAll => false,
        WasiNetPolicy::AllowLoopbackOnly => WasiNetPolicy::is_loopback_ip(ip),
        WasiNetPolicy::AllowAllHosts => true,
        WasiNetPolicy::AllowList(entries) => entries.iter().any(|(host, _)| {
            let trimmed = host
                .strip_prefix('[')
                .and_then(|s| s.strip_suffix(']'))
                .unwrap_or(host);
            if let Ok(entry_ip) = trimmed.parse::<IpAddr>() {
                entry_ip == ip
            } else if trimmed.eq_ignore_ascii_case("localhost") {
                WasiNetPolicy::is_loopback_ip(ip)
            } else {
                queried_host.is_some_and(|qh| trimmed.eq_ignore_ascii_case(qh))
            }
        }),
    }
}

/// Checks whether `policy` permits resolved `ip` for a specific destination `(queried_host, port)`.
fn policy_permits_resolved_ip_port(
    policy: &WasiNetPolicy,
    ip: IpAddr,
    queried_host: &str,
    port: u16,
) -> bool {
    if policy.permits_socket_addr(SocketAddr::new(ip, port)) {
        return true;
    }
    match policy {
        WasiNetPolicy::AllowList(entries) => entries.iter().any(|(host, allowed_port)| {
            if let Some(p) = allowed_port
                && *p != port
            {
                return false;
            }
            let trimmed = host
                .strip_prefix('[')
                .and_then(|s| s.strip_suffix(']'))
                .unwrap_or(host);
            // Non-IP, non-localhost allowlisted hostnames permit their resolved IPs on the allowed port.
            trimmed.parse::<IpAddr>().is_err()
                && !trimmed.eq_ignore_ascii_case("localhost")
                && trimmed.eq_ignore_ascii_case(queried_host)
        }),
        _ => false,
    }
}

type ResolveOutcomeCell = Arc<Mutex<Option<std::result::Result<Vec<IpAddr>, P3DnsErrorCode>>>>;

/// Cooperative async DNS resolution future enforcing [`WasiNetPolicy`] on both hostname and
/// resolved IP addresses.
struct AsyncResolveFuture {
    done: Arc<AtomicBool>,
    result: ResolveOutcomeCell,
    waker_slot: Arc<Mutex<Option<Waker>>>,
}

impl AsyncResolveFuture {
    fn start(name: String, policy: WasiNetPolicy, port_filter: Option<u16>) -> Self {
        let done = Arc::new(AtomicBool::new(false));
        let result = Arc::new(Mutex::new(None));
        let waker_slot: Arc<Mutex<Option<Waker>>> = Arc::new(Mutex::new(None));

        let d = Arc::clone(&done);
        let r = Arc::clone(&result);
        let w = Arc::clone(&waker_slot);
        thread::spawn(move || {
            let lookup_port = port_filter.unwrap_or(0);
            let outcome = match (name.as_str(), lookup_port).to_socket_addrs() {
                Ok(iter) => {
                    let mut ips = Vec::new();
                    for sa in iter {
                        let ip = sa.ip();
                        // Per WASI 0.3 `ip-name-lookup`: never return IPv4-mapped IPv6 addresses.
                        if matches!(ip, IpAddr::V6(v6) if v6.to_ipv4_mapped().is_some()) {
                            continue;
                        }
                        let allowed = match port_filter {
                            Some(port) => policy_permits_resolved_ip_port(&policy, ip, &name, port),
                            None => policy_permits_ip_any_port(&policy, ip, Some(&name)),
                        };
                        if allowed && !ips.contains(&ip) {
                            ips.push(ip);
                        }
                    }
                    if ips.is_empty() {
                        Err(P3DnsErrorCode::NameUnresolvable)
                    } else {
                        Ok(ips)
                    }
                }
                Err(_) => Err(P3DnsErrorCode::NameUnresolvable),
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
    type Output = std::result::Result<Vec<IpAddr>, P3DnsErrorCode>;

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

fn http_request_options_error_type() -> ValType {
    ValType::Variant(vec![
        VariantCase {
            name: "not-supported".into(),
            ty: None,
        },
        VariantCase {
            name: "immutable".into(),
            ty: None,
        },
        VariantCase {
            name: "other".into(),
            ty: Some(ValType::option(ValType::String)),
        },
    ])
}

fn request_options_err_immutable() -> ComponentVal {
    ComponentVal::variant(1, "immutable", None)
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
    immutable: bool,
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
    options: Option<P3HttpRequestOptions>,
    async_state: Option<Weak<Mutex<AsyncStateTable>>>,
}

impl Drop for P3HttpRequest {
    fn drop(&mut self) {
        if let Some(table) = self.async_state.as_ref().and_then(Weak::upgrade) {
            if let Ok(mut guard) = table.lock() {
                if let Some(s) = self.contents.take() {
                    let _ = guard.stream_drop_readable(s);
                }
                if let Some(t) = self.trailers.take() {
                    let _ = guard.future_drop_readable(t);
                }
            }
            if let Some(dw) = self.done_w.take() {
                write_future_reliably_sync(&table, dw, ComponentVal::ok(None));
            }
        }
    }
}

struct P3HttpResponseState {
    status: u16,
    headers: Vec<(String, Vec<u8>)>,
    body_bytes: Option<Vec<u8>>,
    body_stream: Option<u32>,
    trailers_data: Option<Vec<(String, Vec<u8>)>>,
    trailers_future: Option<u32>,
    done_w: Option<u32>,
    consumed_by_guest: bool,
    dropped: bool,
    claimed_by_server: bool,
}

struct P3ExtractedResponse {
    status: u16,
    headers: Vec<(String, Vec<u8>)>,
    body_bytes: Option<Vec<u8>>,
    body_stream: Option<u32>,
    trailers_data: Option<Vec<(String, Vec<u8>)>>,
    trailers_future: Option<u32>,
    done_w: Option<u32>,
}

impl P3HttpResponseState {
    fn extract_for_server(&mut self) -> Option<P3ExtractedResponse> {
        if self.claimed_by_server {
            return None;
        }
        self.claimed_by_server = true;
        Some(P3ExtractedResponse {
            status: self.status,
            headers: std::mem::take(&mut self.headers),
            body_bytes: self.body_bytes.take(),
            body_stream: self.body_stream.take(),
            trailers_data: self.trailers_data.take(),
            trailers_future: self.trailers_future.take(),
            done_w: self.done_w.take(),
        })
    }
}

struct P3HttpResponse {
    state: Arc<Mutex<P3HttpResponseState>>,
    async_state: Option<Weak<Mutex<AsyncStateTable>>>,
}

impl P3HttpResponse {
    fn new(
        state: P3HttpResponseState,
        async_state: Option<Weak<Mutex<AsyncStateTable>>>,
    ) -> (Self, Arc<Mutex<P3HttpResponseState>>) {
        let shared = Arc::new(Mutex::new(state));
        (
            Self {
                state: Arc::clone(&shared),
                async_state,
            },
            shared,
        )
    }
}

impl Drop for P3HttpResponse {
    fn drop(&mut self) {
        let (body_stream, trailers_future, done_w) = {
            let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
            st.dropped = true;
            if st.claimed_by_server {
                (None, None, None)
            } else {
                (
                    st.body_stream.take(),
                    st.trailers_future.take(),
                    st.done_w.take(),
                )
            }
        };
        if let Some(table) = self.async_state.as_ref().and_then(Weak::upgrade) {
            if let Ok(mut guard) = table.lock() {
                if let Some(s) = body_stream {
                    let _ = guard.stream_drop_readable(s);
                }
                if let Some(t) = trailers_future {
                    let _ = guard.future_drop_readable(t);
                }
            }
            if let Some(dw) = done_w {
                write_future_reliably_sync(&table, dw, ComponentVal::ok(None));
            }
        }
    }
}

fn registered_p3_types() -> &'static Mutex<HashMap<ResourceTypeId, WasiP3Types>> {
    static TYPES: OnceLock<Mutex<HashMap<ResourceTypeId, WasiP3Types>>> = OnceLock::new();
    TYPES.get_or_init(|| Mutex::new(HashMap::new()))
}

fn register_p3_types(types: WasiP3Types) {
    if let Ok(mut map) = registered_p3_types().lock() {
        map.insert(types.http_request, types);
    }
}

fn lookup_registered_p3_types(http_request_ty: ResourceTypeId) -> Option<WasiP3Types> {
    registered_p3_types()
        .lock()
        .ok()
        .and_then(|map| map.get(&http_request_ty).copied())
}

/// Inspects the root async component task frame for `handler_async_instance_id` to observe early
/// `canon task.return(Ok(resp))` while the guest fiber continues post-return work to stream
/// `stream<u8>` chunks and `trailers`.
fn try_take_early_task_return_response(
    async_state: &Arc<Mutex<AsyncStateTable>>,
    resources: &Arc<Mutex<ResourceTable>>,
    handler_async_instance_id: Option<u64>,
    resp_ty: ResourceTypeId,
) -> Option<P3ExtractedResponse> {
    let inst_id = handler_async_instance_id?;
    let resp_h = {
        let ag = async_state.lock().ok()?;
        match ag.peek_root_task_returned_in(inst_id)? {
            Some(ComponentVal::Result(Ok(Some(inner)))) => match inner.as_ref() {
                ComponentVal::Own(h) if h.type_id == resp_ty => *h,
                _ => return None,
            },
            _ => return None,
        }
    };
    let table = resources.lock().ok()?;
    let resp = table.get_host_payload::<P3HttpResponse>(resp_h).ok()?;
    let mut st = resp.state.lock().unwrap_or_else(|e| e.into_inner());
    st.extract_for_server()
}

/// RAII cleanup guard for `wasi:http/client@0.3.0::send` ensuring extracted request handles and
/// the request's completion future are ALWAYS resolved/closed even if the async future is
/// cancelled mid-flight or returns early via `?`.
struct P3HttpSendGuard {
    async_state: Arc<Mutex<AsyncStateTable>>,
    contents: Option<u32>,
    trailers: Option<u32>,
    done_w: Option<u32>,
}

impl P3HttpSendGuard {
    fn new(
        async_state: Arc<Mutex<AsyncStateTable>>,
        contents: Option<u32>,
        trailers: Option<u32>,
        done_w: Option<u32>,
    ) -> Self {
        Self {
            async_state,
            contents,
            trailers,
            done_w,
        }
    }

    fn take_contents(&mut self) -> Option<u32> {
        self.contents.take()
    }

    fn take_trailers(&mut self) -> Option<u32> {
        self.trailers.take()
    }

    fn resolve_done(&mut self, val: ComponentVal) {
        if let Some(dw) = self.done_w.take() {
            write_future_reliably_sync(&self.async_state, dw, val);
        }
    }

    fn resolve_done_code(&mut self, err: Option<&HttpErrorCode>) {
        let val = match err {
            None => ComponentVal::ok(None),
            Some(code) => ComponentVal::err(Some(code.to_val())),
        };
        self.resolve_done(val);
    }
}

impl Drop for P3HttpSendGuard {
    fn drop(&mut self) {
        if let Ok(mut ag) = self.async_state.lock() {
            if let Some(s) = self.contents.take() {
                let _ = ag.stream_drop_readable(s);
            }
            if let Some(t) = self.trailers.take() {
                let _ = ag.future_drop_readable(t);
            }
        }
        if let Some(dw) = self.done_w.take() {
            write_future_reliably_sync(
                &self.async_state,
                dw,
                ComponentVal::err(Some(HttpErrorCode::ConnectionTerminated.to_val())),
            );
        }
    }
}

/// Forwards the consumer's `res: future<result<_, error-code>>` outcome from `consume-body` into
/// the producer's `done_w` writable completion future. Uses an inline fast-path when `res` is
/// already ready or dropped, and spawns a wake-driven forwarder thread when `res` is pending.
fn forward_http_consume_res(
    async_state: &Arc<Mutex<AsyncStateTable>>,
    res_fut: u32,
    done_w_opt: Option<u32>,
) {
    let Some(done_w) = done_w_opt else {
        if let Ok(mut ag) = async_state.lock() {
            let _ = ag.future_drop_readable(res_fut);
        }
        return;
    };

    let inline_outcome = {
        let Ok(mut ag) = async_state.lock() else {
            return;
        };
        match ag.future_read(res_fut) {
            Ok((code, val)) if !AsyncResultCode::is_blocked(code) => {
                let _ = ag.future_drop_readable(res_fut);
                Some(val)
            }
            Ok(_) => None,
            Err(_) => {
                let _ = ag.future_drop_readable(res_fut);
                Some(None)
            }
        }
    };

    if let Some(val_opt) = inline_outcome {
        match val_opt {
            Some(val) => write_future_reliably_sync(async_state, done_w, val),
            None => {
                if let Ok(mut ag) = async_state.lock() {
                    let _ = ag.future_drop_writable(done_w);
                }
            }
        }
        return;
    }

    let weak_table = Arc::downgrade(async_state);
    thread::spawn(move || {
        let notify = CondvarWaker::new();
        let waker = Waker::from(Arc::clone(&notify));
        let mut set_opt: Option<u32> = None;
        let mut ws_waker_tok: Option<u64> = None;
        let mut pending = true;
        let mut forwarded: Option<ComponentVal> = None;

        'wait: loop {
            let Some(table) = weak_table.upgrade() else {
                return;
            };
            {
                let Ok(mut ag) = table.lock() else {
                    return;
                };
                if let (Some(set), Some(tok)) = (set_opt, ws_waker_tok.take()) {
                    ag.unregister_waitable_set_waker_in(HOST_ASYNC_INSTANCE_ID, set, tok);
                }
                let set = match set_opt {
                    Some(s) => s,
                    None => match ag.waitable_set_new() {
                        Ok(s) => {
                            if ag.waitable_join(res_fut, s).is_ok() {
                                set_opt = Some(s);
                                s
                            } else {
                                let _ = ag.waitable_set_drop(s);
                                break 'wait;
                            }
                        }
                        Err(_) => break 'wait,
                    },
                };
                if let Ok(Some(ev)) = ag.waitable_set_poll(set)
                    && ev.code == AsyncEventCode::FutureRead
                {
                    pending = false;
                    let status = AsyncResultCode::status(ev.payload);
                    if status == AsyncResultCode::COMPLETED {
                        forwarded = ag.future_take_delivered(res_fut).ok().flatten();
                    }
                    break 'wait;
                }
                ws_waker_tok = ag
                    .register_waitable_set_waker_in(HOST_ASYNC_INSTANCE_ID, set, waker.clone())
                    .ok();
            }
            notify.wait_timeout(Duration::from_millis(25));
        }

        if let Some(table) = weak_table.upgrade()
            && let Ok(mut ag) = table.lock()
        {
            if let (Some(set), Some(tok)) = (set_opt, ws_waker_tok.take()) {
                ag.unregister_waitable_set_waker_in(HOST_ASYNC_INSTANCE_ID, set, tok);
            }
            if pending {
                let _ = ag.future_cancel_read(res_fut);
            }
            if let Some(set) = set_opt {
                let _ = ag.waitable_join(res_fut, 0);
                let _ = ag.waitable_set_drop(set);
            }
            let _ = ag.future_drop_readable(res_fut);
        }

        match forwarded {
            Some(val) => write_future_reliably_on_thread(&weak_table, done_w, val, &notify),
            None => {
                if let Some(table) = weak_table.upgrade()
                    && let Ok(mut ag) = table.lock()
                {
                    let _ = ag.future_drop_writable(done_w);
                }
            }
        }
    });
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

/// Strictly validates whether an HTTP/1.1 chunked transfer-coding body (including optional
/// trailer fields and the terminating empty CRLF line) is complete in `body`, without ever
/// substring-matching inside chunk payload bytes.
fn http1_chunked_body_looks_complete(body: &[u8]) -> bool {
    let mut i = 0usize;
    loop {
        let Some(rel_crlf) = body[i..].windows(2).position(|w| w == b"\r\n") else {
            return false;
        };
        let size_line = &body[i..i + rel_crlf];
        let hex_part = match size_line.iter().position(|&b| b == b';') {
            Some(semi) => &size_line[..semi],
            None => size_line,
        };
        let Ok(hex_str) = std::str::from_utf8(hex_part) else {
            return true;
        };
        let hex_trimmed = hex_str.trim();
        if hex_trimmed.is_empty() {
            return true;
        }
        let Ok(chunk_len) = usize::from_str_radix(hex_trimmed, 16) else {
            return true;
        };
        i += rel_crlf + 2;
        if chunk_len == 0 {
            loop {
                let Some(tr_crlf) = body[i..].windows(2).position(|w| w == b"\r\n") else {
                    return false;
                };
                i += tr_crlf + 2;
                if tr_crlf == 0 {
                    return true;
                }
            }
        }
        let Some(after_data) = i.checked_add(chunk_len).and_then(|v| v.checked_add(2)) else {
            return true;
        };
        if body.len() < after_data {
            return false;
        }
        if &body[i + chunk_len..after_data] != b"\r\n" {
            return true;
        }
        i = after_data;
    }
}

/// Inspects a buffered plain HTTP/1.1 response: returns `None` if incomplete, `Some(true)` if
/// complete and eligible for HTTP/1.1 Keep-Alive connection reuse, or `Some(false)` if complete
/// but the connection must be closed after this response.
fn http1_buffer_completeness(buf: &[u8], is_head: bool) -> Option<bool> {
    let mut pos = 0usize;
    loop {
        let slice = &buf[pos..];
        let rel_end = slice.windows(4).position(|w| w == b"\r\n\r\n")?;
        let head = &slice[..rel_end];
        let body_start = pos + rel_end + 4;
        let Ok(head_str) = std::str::from_utf8(head) else {
            return Some(false);
        };
        let mut lines = head_str.split("\r\n");
        let Some(status_line) = lines.next() else {
            return Some(false);
        };
        let is_http_1_1 = status_line.starts_with("HTTP/1.1");
        let status: u16 = status_line
            .split_whitespace()
            .nth(1)
            .and_then(|s| s.parse().ok())
            .unwrap_or(0);
        if status == 101 {
            return Some(false);
        }
        if (100..200).contains(&status) {
            pos = body_start;
            continue;
        }
        let mut content_length: Option<usize> = None;
        let mut is_chunked = false;
        let mut saw_close = false;
        for line in lines {
            if let Some((k, v)) = line.split_once(':') {
                let k = k.trim();
                let v = v.trim();
                if k.eq_ignore_ascii_case("content-length") {
                    if let Ok(n) = v.parse::<usize>() {
                        content_length = Some(n);
                    }
                } else if k.eq_ignore_ascii_case("transfer-encoding")
                    && v.split(',')
                        .any(|tok| tok.trim().eq_ignore_ascii_case("chunked"))
                {
                    is_chunked = true;
                } else if k.eq_ignore_ascii_case("connection")
                    && v.split(',')
                        .any(|tok| tok.trim().eq_ignore_ascii_case("close"))
                {
                    saw_close = true;
                }
            }
        }
        let keep_alive = is_http_1_1 && !saw_close;
        if is_head || status == 204 || status == 304 {
            return Some(keep_alive);
        }
        let body = &buf[body_start..];
        if is_chunked {
            return http1_chunked_body_looks_complete(body).then_some(keep_alive);
        }
        if let Some(cl) = content_length {
            return (body.len() >= cl).then_some(keep_alive);
        }
        return None;
    }
}

type HttpClientOutcome =
    std::result::Result<(HttpResponse, Option<Vec<(String, Vec<u8>)>>), HttpErrorCode>;
#[cfg(feature = "tls")]
type HttpClientOutcomeCell = Arc<Mutex<Option<HttpClientOutcome>>>;

#[allow(clippy::too_many_arguments)]
async fn exchange_http1_on_plain_stream(
    stream: &TcpStream,
    wire_req: &[u8],
    is_head: bool,
    write_timeout: Duration,
    first_byte_timeout: Duration,
    between_bytes_timeout: Duration,
    max_headers: usize,
    max_header_bytes: usize,
    max_body_bytes: usize,
) -> std::result::Result<(HttpResponse, Option<Vec<(String, Vec<u8>)>>, bool), (HttpErrorCode, bool)>
{
    let write_deadline = Instant::now() + write_timeout;
    AsyncTcpWriteAllFuture::new(stream, wire_req, Some(write_deadline))
        .await
        .map_err(|e| {
            let code = match e {
                P3SocketErrorCode::Timeout => HttpErrorCode::ConnectionWriteTimeout,
                _ => HttpErrorCode::ConnectionTerminated,
            };
            (code, false)
        })?;

    let max_raw = max_header_bytes
        .saturating_add(max_body_bytes)
        .saturating_add(64 * 1024);
    let mut raw_resp = Vec::new();
    let mut tmp = [0u8; 8192];
    let first_byte_deadline = Instant::now() + first_byte_timeout;
    let mut received_first_byte = false;
    let keep_alive_eligible = loop {
        if let Some(ka) = http1_buffer_completeness(&raw_resp, is_head) {
            break ka;
        }
        let read_deadline = if received_first_byte {
            Instant::now() + between_bytes_timeout
        } else {
            first_byte_deadline
        };
        match AsyncTcpReadOnceFuture::new(stream, &mut tmp, Some(read_deadline)).await {
            Ok(0) => {
                break false;
            }
            Ok(n) => {
                received_first_byte = true;
                if raw_resp.len().saturating_add(n) > max_raw {
                    return Err((
                        HttpErrorCode::HttpResponseBodySize(Some(max_body_bytes as u64)),
                        true,
                    ));
                }
                raw_resp.extend_from_slice(&tmp[..n]);
            }
            Err(e) if e.kind() == io::ErrorKind::TimedOut => {
                return Err((HttpErrorCode::ConnectionReadTimeout, received_first_byte));
            }
            Err(_) => {
                return Err((HttpErrorCode::ConnectionTerminated, received_first_byte));
            }
        }
    };

    if raw_resp.is_empty() {
        return Err((HttpErrorCode::ConnectionTerminated, false));
    }

    let mut cursor = Cursor::new(&raw_resp);
    let (resp, trailers) = parse_http1_response(
        &mut cursor,
        is_head,
        max_headers,
        max_header_bytes,
        max_body_bytes,
    )
    .map_err(|e| (e, true))?;
    let clean_framing = keep_alive_eligible && (cursor.position() as usize) == raw_resp.len();
    Ok((resp, trailers, clean_framing))
}

/// Executes a plain HTTP/1.1 outbound request cooperatively on [`crate::AsyncComponentRuntime`]'s
/// [`OsReactor`] + [`TimerRegistration`], sharing [`HttpConnectionPool`] for HTTP/1.1 Keep-Alive
/// connection reuse while enforcing `connect_timeout`, `write_timeout`, `first_byte_timeout`, and
/// per-chunk `between_bytes_timeout` independently.
#[allow(clippy::too_many_arguments)]
async fn execute_http1_plain_async(
    h1_pool: &HttpConnectionPool,
    host: &str,
    port: u16,
    allow_keep_alive: bool,
    addrs: Vec<SocketAddr>,
    wire_req: Vec<u8>,
    is_head: bool,
    connect_timeout: Duration,
    write_timeout: Duration,
    first_byte_timeout: Duration,
    between_bytes_timeout: Duration,
    max_headers: usize,
    max_header_bytes: usize,
    max_body_bytes: usize,
) -> HttpClientOutcome {
    if let Some(pooled_stream) = h1_pool.take_plain_tcp(host, port) {
        match exchange_http1_on_plain_stream(
            &pooled_stream,
            &wire_req,
            is_head,
            write_timeout,
            first_byte_timeout,
            between_bytes_timeout,
            max_headers,
            max_header_bytes,
            max_body_bytes,
        )
        .await
        {
            Ok((resp, trailers, clean_framing)) => {
                if allow_keep_alive && clean_framing {
                    h1_pool.put_plain_tcp(host, port, pooled_stream);
                }
                return Ok((resp, trailers));
            }
            // Stale idle keep-alive socket closed by peer before returning any response bytes:
            // transparently retry once on a fresh TCP connection.
            Err((_, false)) => {}
            Err((err, true)) => return Err(err),
        }
    }

    let mut stream_opt = None;
    let mut last_err = HttpErrorCode::ConnectionRefused;
    for addr in addrs {
        match AsyncTcpConnectFuture::start(addr, connect_timeout).await {
            Ok(s) => {
                stream_opt = Some(s);
                break;
            }
            Err(P3SocketErrorCode::Timeout) => last_err = HttpErrorCode::ConnectionTimeout,
            Err(P3SocketErrorCode::ConnectionRefused) => {
                last_err = HttpErrorCode::ConnectionRefused;
            }
            Err(_) => last_err = HttpErrorCode::ConnectionTerminated,
        }
    }
    let stream = stream_opt.ok_or(last_err)?;
    match exchange_http1_on_plain_stream(
        &stream,
        &wire_req,
        is_head,
        write_timeout,
        first_byte_timeout,
        between_bytes_timeout,
        max_headers,
        max_header_bytes,
        max_body_bytes,
    )
    .await
    {
        Ok((resp, trailers, clean_framing)) => {
            if allow_keep_alive && clean_framing {
                h1_pool.put_plain_tcp(host, port, stream);
            }
            Ok((resp, trailers))
        }
        Err((err, _)) => Err(err),
    }
}

#[cfg(feature = "tls")]
struct TimedTlsReader<'a> {
    tls: &'a mut rustls::StreamOwned<rustls::ClientConnection, TcpStream>,
    first_byte_deadline: Instant,
    between_bytes_timeout: Duration,
    received_first_byte: bool,
}

#[cfg(feature = "tls")]
impl Read for TimedTlsReader<'_> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        let timeout = if self.received_first_byte {
            self.between_bytes_timeout
        } else {
            let now = Instant::now();
            if now >= self.first_byte_deadline {
                return Err(io::Error::new(
                    io::ErrorKind::TimedOut,
                    "first-byte timeout",
                ));
            }
            self.first_byte_deadline.saturating_duration_since(now)
        };
        let _ = self
            .tls
            .sock
            .set_read_timeout(Some(timeout.max(Duration::from_millis(1))));
        let n = self.tls.read(buf)?;
        if n > 0 {
            self.received_first_byte = true;
        }
        Ok(n)
    }
}

#[cfg(feature = "tls")]
#[allow(clippy::too_many_arguments)]
async fn execute_http1_on_tls_stream_async(
    tcp: TcpStream,
    conn: rustls::ClientConnection,
    wire_req: Vec<u8>,
    is_head: bool,
    write_timeout: Duration,
    first_byte_timeout: Duration,
    between_bytes_timeout: Duration,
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
            let _ = tcp.set_nonblocking(false);
            let _ = tcp.set_read_timeout(Some(write_timeout));
            let _ = tcp.set_write_timeout(Some(write_timeout));
            let mut tls = rustls::StreamOwned::new(conn, tcp);
            tls.write_all(&wire_req).map_err(|e| {
                if matches!(
                    e.kind(),
                    io::ErrorKind::TimedOut | io::ErrorKind::WouldBlock
                ) {
                    HttpErrorCode::ConnectionWriteTimeout
                } else {
                    HttpErrorCode::TlsProtocolError
                }
            })?;
            tls.flush().map_err(|e| {
                if matches!(
                    e.kind(),
                    io::ErrorKind::TimedOut | io::ErrorKind::WouldBlock
                ) {
                    HttpErrorCode::ConnectionWriteTimeout
                } else {
                    HttpErrorCode::TlsProtocolError
                }
            })?;
            let mut timed = TimedTlsReader {
                tls: &mut tls,
                first_byte_deadline: Instant::now() + first_byte_timeout,
                between_bytes_timeout,
                received_first_byte: false,
            };
            parse_http1_response(
                &mut timed,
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

#[cfg(feature = "tls")]
#[allow(clippy::too_many_arguments)]
async fn execute_https_h2_or_http1_async(
    h2_pool: &H2ClientPool,
    host: String,
    port: u16,
    addrs: Vec<SocketAddr>,
    method: &str,
    authority: &str,
    target: &str,
    orig_headers: &[(String, Vec<u8>)],
    body: &[u8],
    req_trailers: Option<&[(String, Vec<u8>)]>,
    wire_req: Vec<u8>,
    connect_timeout: Duration,
    write_timeout: Duration,
    first_byte_timeout: Duration,
    between_bytes_timeout: Duration,
    config: WasiP2Config,
) -> HttpClientOutcome {
    let is_head = method == "HEAD";
    let is_connect = method == "CONNECT";
    let is_idempotent = matches!(
        method,
        "GET" | "HEAD" | "OPTIONS" | "PUT" | "DELETE" | "TRACE"
    );

    if !is_connect
        && let Some((h2_conn, permit)) = h2_pool.acquire_existing_permit("https", &host, port)
    {
        match execute_h2_outbound_on_conn(
            &h2_conn,
            Some(permit),
            method,
            "https",
            authority,
            target,
            orig_headers,
            body,
            req_trailers,
            write_timeout,
            first_byte_timeout,
            between_bytes_timeout,
            config.max_http_headers,
            config.max_http_header_bytes,
            config.max_http_body_bytes,
        )
        .await
        {
            Ok(outcome) => return Ok(outcome),
            Err(err)
                if is_idempotent
                    && (h2_conn.is_closed() || h2_conn.is_draining())
                    && matches!(
                        err,
                        HttpErrorCode::ConnectionTerminated | HttpErrorCode::HttpResponseIncomplete
                    ) =>
            {
                // Fall through and open a fresh TLS connection below.
            }
            Err(err) => return Err(err),
        }
    }

    let tls_cfg = build_tls_client_config_with_alpn(
        config.tls_use_webpki_roots,
        &config.extra_tls_root_ca_pems,
        !is_connect,
    )?;
    let server_name = rustls_pki_types::ServerName::try_from(host.clone())
        .map_err(|_| HttpErrorCode::TlsProtocolError)?;

    let mut stream_opt = None;
    let mut last_err = HttpErrorCode::ConnectionRefused;
    for addr in addrs {
        match AsyncTcpConnectFuture::start(addr, connect_timeout).await {
            Ok(s) => {
                stream_opt = Some(s);
                break;
            }
            Err(P3SocketErrorCode::Timeout) => last_err = HttpErrorCode::ConnectionTimeout,
            Err(P3SocketErrorCode::ConnectionRefused) => {
                last_err = HttpErrorCode::ConnectionRefused;
            }
            Err(_) => last_err = HttpErrorCode::ConnectionTerminated,
        }
    }
    let tcp = stream_opt.ok_or(last_err)?;
    let mut transport =
        H2Transport::tls_client(tcp, tls_cfg, server_name).map_err(map_tls_handshake_io_error)?;
    transport
        .handshake(connect_timeout)
        .await
        .map_err(map_tls_handshake_io_error)?;

    if !is_connect && transport.negotiated_alpn() == Some(b"h2".as_slice()) {
        let h2_cfg = H2Config {
            io_timeout: first_byte_timeout
                .max(between_bytes_timeout)
                .max(write_timeout),
            max_header_list_size: config.max_http_header_bytes.clamp(256, u32::MAX as usize) as u32,
            ..H2Config::default()
        };
        let h2_conn = H2ClientConn::from_transport(transport, h2_cfg);
        h2_pool.register_connection("https", &host, port, h2_conn.clone());
        return execute_h2_outbound_on_conn(
            &h2_conn,
            None,
            method,
            "https",
            authority,
            target,
            orig_headers,
            body,
            req_trailers,
            write_timeout,
            first_byte_timeout,
            between_bytes_timeout,
            config.max_http_headers,
            config.max_http_header_bytes,
            config.max_http_body_bytes,
        )
        .await;
    }

    let Some((tcp, conn)) = transport.into_tls_client_connection() else {
        return Err(HttpErrorCode::TlsProtocolError);
    };
    execute_http1_on_tls_stream_async(
        tcp,
        conn,
        wire_req,
        is_head,
        write_timeout,
        first_byte_timeout,
        between_bytes_timeout,
        config,
    )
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
    register_p3_types(types);

    register_clocks(linker, &factory)?;
    register_random(linker, &factory)?;
    register_cli(linker, &factory, &config, types)?;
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
        {
            let mut store_ctx = store.as_context_mut();
            flush_pending_io_for_resources(&mut store_ctx, instance.resources(), &get_ctx, true);
        }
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
// 1. `wasi:clocks/{types,monotonic-clock,system-clock}@0.3.0`
// -----------------------------------------------------------------------------

fn register_clocks<T: Send + 'static>(
    linker: &mut NativeComponentLinker<T>,
    factory: &Arc<P3BridgeFactory<T>>,
) -> Result<()> {
    {
        let inst = linker.instance(WASI_P3_CLOCKS_TYPES);
        inst.ty("duration", ComponentType::Val(ValType::U64));
    }

    {
        let inst = linker.instance(WASI_P3_CLOCKS_MONOTONIC);
        inst.ty("mark", ComponentType::Val(ValType::U64))
            .ty("duration", ComponentType::Val(ValType::U64));

        let f = Arc::clone(factory);
        inst.func(
            "now",
            ComponentFuncType::new(vec![], Some(ValType::U64)),
            move |ctx, _args| {
                let (mut store, resources) = ctx.split();
                let handles = f.handles_for(&mut store, resources)?;
                let ns = handles.clock_time(&mut store, f.get_ctx.as_ref(), ClockId::Monotonic)?;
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
                let ns = handles.clock_res(&mut store, f.get_ctx.as_ref(), ClockId::Monotonic)?;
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
                        handles.clock_time(&mut store, f.get_ctx.as_ref(), ClockId::Monotonic)?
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
        let inst = linker.instance(WASI_P3_CLOCKS_SYSTEM);
        inst.ty("duration", ComponentType::Val(ValType::U64))
            .ty("instant", ComponentType::Val(instant_type()));

        let f = Arc::clone(factory);
        inst.func(
            "now",
            ComponentFuncType::new(vec![], Some(instant_type())),
            move |ctx, _args| {
                let (mut store, resources) = ctx.split();
                let handles = f.handles_for(&mut store, resources)?;
                let ns = handles.clock_time(&mut store, f.get_ctx.as_ref(), ClockId::Realtime)?;
                Ok(Some(ns_to_instant_val(ns)))
            },
        )?;

        let f = Arc::clone(factory);
        inst.func(
            "get-resolution",
            ComponentFuncType::new(vec![], Some(ValType::U64)),
            move |ctx, _args| {
                let (mut store, resources) = ctx.split();
                let handles = f.handles_for(&mut store, resources)?;
                let ns = handles.clock_res(&mut store, f.get_ctx.as_ref(), ClockId::Realtime)?;
                Ok(Some(ComponentVal::U64(ns)))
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
        inst.func(
            "get-random-bytes",
            ComponentFuncType::new(
                vec![("max-len".into(), ValType::U64)],
                Some(ValType::list(ValType::U8)),
            ),
            move |_ctx, args| {
                let max_len = expect_u64(args.first(), "max-len")?;
                // Clamp before usize conversion so legal requests > MAX_RANDOM_BYTES return a
                // valid short chunk instead of trapping. Always uses host OS CSPRNG.
                let len = max_len.min(MAX_RANDOM_BYTES as u64) as usize;
                let bytes = os_csprng_bytes(len)?;
                Ok(Some(ComponentVal::bytes(&bytes)))
            },
        )?;

        inst.func(
            "get-random-u64",
            ComponentFuncType::new(vec![], Some(ValType::U64)),
            move |_ctx, _args| {
                let bytes = os_csprng_bytes(8)?;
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
                vec![("max-len".into(), ValType::U64)],
                Some(ValType::list(ValType::U8)),
            ),
            move |ctx, args| {
                let max_len = expect_u64(args.first(), "max-len")?;
                let len = max_len.min(MAX_RANDOM_BYTES as u64) as usize;
                let (mut store, resources) = ctx.split();
                let (_, state) = ensure_insecure_seed(&f, &mut store, resources)?;
                let mut out = Vec::with_capacity(len);
                while out.len() < len {
                    let word = splitmix64_next(&state.prng_state).to_le_bytes();
                    let take = (len - out.len()).min(8);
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
// 3. `wasi:cli/{types,environment,exit,stdin,stdout,stderr,terminal-*}@0.3.0`
// -----------------------------------------------------------------------------

struct P3TerminalInput;
struct P3TerminalOutput;

#[allow(clippy::too_many_lines)]
fn register_cli<T: Send + 'static>(
    linker: &mut NativeComponentLinker<T>,
    factory: &Arc<P3BridgeFactory<T>>,
    config: &WasiP2Config,
    types: WasiP3Types,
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
                let pairs = handles.get_env(&mut store, f.get_ctx.as_ref())?;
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
                let args = handles.get_args(&mut store, f.get_ctx.as_ref())?;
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
                handles.proc_exit(&mut store, f.get_ctx.as_ref(), code)?;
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
                handles.proc_exit(&mut store, f.get_ctx.as_ref(), code)?;
                Ok(None)
            },
        )?;
    }

    // `wasi:cli/terminal-{input,output,stdin,stdout,stderr}@0.3.0`
    {
        let inst = linker.instance(WASI_P3_CLI_TERMINAL_INPUT);
        inst.resource(
            "terminal-input",
            types.terminal_input,
            NativeResourceDestructor::None,
        )?;
    }
    {
        let inst = linker.instance(WASI_P3_CLI_TERMINAL_OUTPUT);
        inst.resource(
            "terminal-output",
            types.terminal_output,
            NativeResourceDestructor::None,
        )?;
    }
    {
        let detect = config.detect_host_terminals;
        let override_flag = config.terminal_stdin;
        let inst = linker.instance(WASI_P3_CLI_TERMINAL_STDIN);
        inst.func(
            "get-terminal-stdin",
            ComponentFuncType::new(
                vec![],
                Some(ValType::option(ValType::Own(types.terminal_input))),
            ),
            move |ctx, _args| {
                let is_tty = override_flag.unwrap_or_else(|| detect && io::stdin().is_terminal());
                if is_tty {
                    let h = ctx.with_resources(|table| {
                        table.new_host_own(types.terminal_input, P3TerminalInput)
                    })?;
                    Ok(Some(ComponentVal::some(ComponentVal::Own(h))))
                } else {
                    Ok(Some(ComponentVal::none()))
                }
            },
        )?;
    }
    {
        let detect = config.detect_host_terminals;
        let override_flag = config.terminal_stdout;
        let inst = linker.instance(WASI_P3_CLI_TERMINAL_STDOUT);
        inst.func(
            "get-terminal-stdout",
            ComponentFuncType::new(
                vec![],
                Some(ValType::option(ValType::Own(types.terminal_output))),
            ),
            move |ctx, _args| {
                let is_tty = override_flag.unwrap_or_else(|| detect && io::stdout().is_terminal());
                if is_tty {
                    let h = ctx.with_resources(|table| {
                        table.new_host_own(types.terminal_output, P3TerminalOutput)
                    })?;
                    Ok(Some(ComponentVal::some(ComponentVal::Own(h))))
                } else {
                    Ok(Some(ComponentVal::none()))
                }
            },
        )?;
    }
    {
        let detect = config.detect_host_terminals;
        let override_flag = config.terminal_stderr;
        let inst = linker.instance(WASI_P3_CLI_TERMINAL_STDERR);
        inst.func(
            "get-terminal-stderr",
            ComponentFuncType::new(
                vec![],
                Some(ValType::option(ValType::Own(types.terminal_output))),
            ),
            move |ctx, _args| {
                let is_tty = override_flag.unwrap_or_else(|| detect && io::stderr().is_terminal());
                if is_tty {
                    let h = ctx.with_resources(|table| {
                        table.new_host_own(types.terminal_output, P3TerminalOutput)
                    })?;
                    Ok(Some(ComponentVal::some(ComponentVal::Own(h))))
                } else {
                    Ok(Some(ComponentVal::none()))
                }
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

                // Inherited host stdin can block indefinitely; return handles immediately and
                // drive blocking reads on a background feeder thread that exits on reader drop.
                if handles.poll_stdio_is_inherited(&mut store, f.get_ctx.as_ref(), 0, false) {
                    let (sr, fr) = spawn_inherited_stdin_feeder(&async_state, res_ty.clone())?;
                    return Ok(Some(ComponentVal::Tuple(vec![
                        ComponentVal::Stream(sr),
                        ComponentVal::Future(fr),
                    ])));
                }

                // In-memory pipe or Null stdin: drain to true EOF without arbitrary truncation.
                let mut data = Vec::new();
                let mut completion = ComponentVal::ok(None);
                loop {
                    match handles.fd_read(&mut store, f.get_ctx.as_ref(), 0, IO_CHUNK_BYTES) {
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
    // Per official `cli.wit`, BOTH are synchronous functions returning `future<result<_, error-code>>`.
    for &(iface_name, fd) in &[(WASI_P3_CLI_STDOUT, 1u32), (WASI_P3_CLI_STDERR, 2u32)] {
        let inst = linker.instance(iface_name);
        inst.ty("error-code", ComponentType::Val(cli_error_code_type()));
        let f = Arc::clone(factory);
        let res_ty = ValType::result(None, Some(cli_error_code_type()));
        inst.func(
            "write-via-stream",
            ComponentFuncType::new(
                vec![("data".into(), ValType::stream(Some(ValType::U8)))],
                Some(ValType::future(Some(res_ty.clone()))),
            ),
            move |ctx, args| {
                let readable = expect_stream(args.first(), "data")?;
                let (mut store, resources) = ctx.split();
                let async_state = require_async_state(resources)?;
                let (handles, pending_io) = f.handles_and_queue_for(&mut store, resources)?;

                let (fut_r, fut_w) = {
                    let mut ag = async_state.lock().map_err(|_| {
                        component_err(ComponentError::resource("async state lock poisoned"))
                    })?;
                    alloc_completion_future(&mut ag, res_ty.clone())?
                };

                // Validate destination fd upfront.
                let fdstat = handles.fd_fdstat_get(&mut store, f.get_ctx.as_ref(), fd);
                match fdstat {
                    Ok(st) if (st.rights_base & rights::FD_WRITE) != 0 => {}
                    Ok(_) => {
                        if let Ok(mut ag) = async_state.lock() {
                            let _ = ag.stream_drop_readable(readable);
                        }
                        write_future_reliably_sync(
                            &async_state,
                            fut_w,
                            ComponentVal::err(Some(errno_to_cli_error_val(Errno::NotCapable))),
                        );
                        return Ok(Some(ComponentVal::Future(fut_r)));
                    }
                    Err(e) => {
                        if let Ok(mut ag) = async_state.lock() {
                            let _ = ag.stream_drop_readable(readable);
                        }
                        write_future_reliably_sync(
                            &async_state,
                            fut_w,
                            ComponentVal::err(Some(errno_to_cli_error_val(e))),
                        );
                        return Ok(Some(ComponentVal::Future(fut_r)));
                    }
                }

                // Fast-path: synchronously drain any already-buffered chunks so already-populated
                // closed streams complete inline with zero threads and exact error propagation.
                let mut stream_done = false;
                let mut sync_err: Option<Errno> = None;
                loop {
                    let step = {
                        let mut ag = async_state.lock().map_err(|_| {
                            component_err(ComponentError::resource("async state lock poisoned"))
                        })?;
                        match ag.stream_read(readable, STREAM_CHUNK_ITEMS) {
                            Ok((code, _)) if AsyncResultCode::is_blocked(code) => {
                                let _ = ag.stream_cancel_read(readable);
                                None
                            }
                            Ok((code, items)) => {
                                if !items.is_empty() {
                                    let mut bytes = Vec::with_capacity(items.len());
                                    if decode_u8_items(items, &mut bytes).is_err() {
                                        let _ = ag.stream_drop_readable(readable);
                                        Some(Err(Errno::Inval))
                                    } else {
                                        Some(Ok(bytes))
                                    }
                                } else {
                                    let status = AsyncResultCode::status(code);
                                    if status == AsyncResultCode::DROPPED
                                        || status == AsyncResultCode::CANCELLED
                                    {
                                        let _ = ag.stream_drop_readable(readable);
                                        stream_done = true;
                                        None
                                    } else {
                                        None
                                    }
                                }
                            }
                            Err(_) => {
                                let _ = ag.stream_drop_readable(readable);
                                stream_done = true;
                                None
                            }
                        }
                    };
                    match step {
                        Some(Ok(bytes)) => {
                            if let Err(e) =
                                handles.fd_write(&mut store, f.get_ctx.as_ref(), fd, &bytes)
                            {
                                if let Ok(mut ag) = async_state.lock() {
                                    let _ = ag.stream_drop_readable(readable);
                                }
                                sync_err = Some(e);
                                stream_done = true;
                                break;
                            }
                        }
                        Some(Err(e)) => {
                            sync_err = Some(e);
                            stream_done = true;
                            break;
                        }
                        None => break,
                    }
                }

                if stream_done {
                    let completion = match sync_err {
                        None => ComponentVal::ok(None),
                        Some(e) => ComponentVal::err(Some(errno_to_cli_error_val(e))),
                    };
                    write_future_reliably_sync(&async_state, fut_w, completion);
                    return Ok(Some(ComponentVal::Future(fut_r)));
                }

                // Stream is still open (`BLOCKED`): return `fut_r` immediately and drain asynchronously.
                let is_inherited =
                    handles.poll_stdio_is_inherited(&mut store, f.get_ctx.as_ref(), fd, true);
                if is_inherited {
                    spawn_byte_stream_sink(
                        async_state,
                        readable,
                        fut_w,
                        move |chunk| {
                            let res = if fd == 1 {
                                let mut out = io::stdout().lock();
                                out.write_all(&chunk).and_then(|()| out.flush())
                            } else {
                                let mut out = io::stderr().lock();
                                out.write_all(&chunk).and_then(|()| out.flush())
                            };
                            res.map_err(|e| io_err_to_cli_error_val(&e))
                        },
                        || {},
                    );
                } else {
                    pending_io.begin_sink();
                    let q_chunk = Arc::clone(&pending_io);
                    let q_done = Arc::clone(&pending_io);
                    spawn_byte_stream_sink(
                        async_state,
                        readable,
                        fut_w,
                        move |chunk| {
                            q_chunk.push(P3PendingIoOp::StdioWrite { fd, bytes: chunk });
                            Ok(())
                        },
                        move || {
                            q_done.end_sink();
                        },
                    );
                }

                Ok(Some(ComponentVal::Future(fut_r)))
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
            desc.pending_io
                .flush(store, &desc.handles, get_for_dtor.as_ref());
            desc.shared.release(store, &get_for_dtor);
        }
        Ok(())
    });

    let err_ty = fs_error_code_variant();
    let res_void_err = ValType::result(None, Some(err_ty.clone()));
    let dir_entry_ty = directory_entry_type();

    {
        let inst = linker.instance(WASI_P3_FILESYSTEM_TYPES);
        inst.resource("descriptor", types.descriptor, descriptor_dtor)?;
        inst.ty("instant", ComponentType::Val(instant_type()))
            .ty("filesize", ComponentType::Val(ValType::U64))
            .ty(
                "descriptor-type",
                ComponentType::Val(descriptor_type_variant()),
            )
            .ty(
                "descriptor-flags",
                ComponentType::Val(descriptor_flags_type()),
            )
            .ty("path-flags", ComponentType::Val(path_flags_type()))
            .ty("open-flags", ComponentType::Val(open_flags_type()))
            .ty("link-count", ComponentType::Val(ValType::U64))
            .ty("error-code", ComponentType::Val(err_ty.clone()))
            .ty(
                "descriptor-stat",
                ComponentType::Val(descriptor_stat_type()),
            )
            .ty("new-timestamp", ComponentType::Val(new_timestamp_type()))
            .ty("directory-entry", ComponentType::Val(dir_entry_ty.clone()))
            .ty("advice", ComponentType::Val(advice_enum()))
            .ty(
                "metadata-hash-value",
                ComponentType::Val(metadata_hash_value_type()),
            );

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
                    match handles.fd_pread(
                        &mut store,
                        f.get_ctx.as_ref(),
                        shared.fd,
                        cur_off,
                        IO_CHUNK_BYTES,
                    ) {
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
        // Per official `filesystem.wit`, synchronous returning `future<result<_, error-code>>`.
        let f = Arc::clone(factory);
        let write_fut_res_ty = res_void_err.clone();
        inst.func(
            "[method]descriptor.write-via-stream",
            ComponentFuncType::new(
                vec![
                    ("self".into(), ValType::Borrow(types.descriptor)),
                    ("data".into(), ValType::stream(Some(ValType::U8))),
                    ("offset".into(), ValType::U64),
                ],
                Some(ValType::future(Some(write_fut_res_ty.clone()))),
            ),
            move |ctx, args| {
                let handle = expect_borrow_handle(args.first(), types.descriptor, "descriptor")?;
                let readable = expect_stream(args.get(1), "data")?;
                let mut cur_off = expect_u64(args.get(2), "offset")?;
                let shared = get_descriptor_shared(ctx, handle)?;
                let (mut store, resources) = ctx.split();
                let async_state = require_async_state(resources)?;
                let (handles, pending_io) = f.handles_and_queue_for(&mut store, resources)?;

                let (fut_r, fut_w) = {
                    let mut ag = async_state.lock().map_err(|_| {
                        component_err(ComponentError::resource("async state lock poisoned"))
                    })?;
                    alloc_completion_future(&mut ag, write_fut_res_ty.clone())?
                };

                // Validate write permissions and file type upfront.
                let fdstat = handles.fd_fdstat_get(&mut store, f.get_ctx.as_ref(), shared.fd);
                let invalid_err = match fdstat {
                    Ok(st) if st.filetype == 3 => Some(Errno::IsDir),
                    Ok(st) if (st.rights_base & rights::FD_WRITE) == 0 => Some(Errno::NotCapable),
                    Ok(_) => None,
                    Err(e) => Some(e),
                };
                if let Some(e) = invalid_err {
                    if let Ok(mut ag) = async_state.lock() {
                        let _ = ag.stream_drop_readable(readable);
                    }
                    write_future_reliably_sync(
                        &async_state,
                        fut_w,
                        ComponentVal::err(Some(errno_to_fs_error_val(e))),
                    );
                    return Ok(Some(ComponentVal::Future(fut_r)));
                }

                // Fast-path: synchronously drain any already-buffered chunks directly via fd_pwrite.
                let mut stream_done = false;
                let mut sync_err: Option<Errno> = None;
                loop {
                    let step = {
                        let mut ag = async_state.lock().map_err(|_| {
                            component_err(ComponentError::resource("async state lock poisoned"))
                        })?;
                        match ag.stream_read(readable, STREAM_CHUNK_ITEMS) {
                            Ok((code, _)) if AsyncResultCode::is_blocked(code) => {
                                let _ = ag.stream_cancel_read(readable);
                                None
                            }
                            Ok((code, items)) => {
                                if !items.is_empty() {
                                    let mut bytes = Vec::with_capacity(items.len());
                                    if decode_u8_items(items, &mut bytes).is_err() {
                                        let _ = ag.stream_drop_readable(readable);
                                        Some(Err(Errno::Inval))
                                    } else {
                                        Some(Ok(bytes))
                                    }
                                } else {
                                    let status = AsyncResultCode::status(code);
                                    if status == AsyncResultCode::DROPPED
                                        || status == AsyncResultCode::CANCELLED
                                    {
                                        let _ = ag.stream_drop_readable(readable);
                                        stream_done = true;
                                        None
                                    } else {
                                        None
                                    }
                                }
                            }
                            Err(_) => {
                                let _ = ag.stream_drop_readable(readable);
                                stream_done = true;
                                None
                            }
                        }
                    };
                    match step {
                        Some(Ok(bytes)) => {
                            match handles.fd_pwrite(
                                &mut store,
                                f.get_ctx.as_ref(),
                                shared.fd,
                                cur_off,
                                &bytes,
                            ) {
                                Ok(n) => cur_off = cur_off.saturating_add(n as u64),
                                Err(e) => {
                                    if let Ok(mut ag) = async_state.lock() {
                                        let _ = ag.stream_drop_readable(readable);
                                    }
                                    sync_err = Some(e);
                                    stream_done = true;
                                    break;
                                }
                            }
                        }
                        Some(Err(e)) => {
                            sync_err = Some(e);
                            stream_done = true;
                            break;
                        }
                        None => break,
                    }
                }

                if stream_done {
                    let completion = match sync_err {
                        None => ComponentVal::ok(None),
                        Some(e) => ComponentVal::err(Some(errno_to_fs_error_val(e))),
                    };
                    write_future_reliably_sync(&async_state, fut_w, completion);
                    return Ok(Some(ComponentVal::Future(fut_r)));
                }

                // Stream is still open (`BLOCKED`): keep fd alive until background drain completes.
                shared.retain();
                pending_io.begin_sink();
                let fd_num = shared.fd;
                let q_chunk = Arc::clone(&pending_io);
                let q_done = Arc::clone(&pending_io);
                let shared_for_done = Arc::clone(&shared);
                spawn_byte_stream_sink(
                    async_state,
                    readable,
                    fut_w,
                    move |chunk| {
                        let len = chunk.len() as u64;
                        let Some(next_off) = cur_off.checked_add(len) else {
                            return Err(errno_to_fs_error_val(Errno::Overflow));
                        };
                        q_chunk.push(P3PendingIoOp::FilePwrite {
                            fd: fd_num,
                            offset: cur_off,
                            bytes: chunk,
                        });
                        cur_off = next_off;
                        Ok(())
                    },
                    move || {
                        q_done.push(P3PendingIoOp::ReleaseFd(shared_for_done));
                        q_done.end_sink();
                    },
                );
                Ok(Some(ComponentVal::Future(fut_r)))
            },
        )?;

        // `[method]descriptor.append-via-stream`
        // Per official `filesystem.wit`, synchronous returning `future<result<_, error-code>>`.
        let f = Arc::clone(factory);
        let append_fut_res_ty = res_void_err.clone();
        inst.func(
            "[method]descriptor.append-via-stream",
            ComponentFuncType::new(
                vec![
                    ("self".into(), ValType::Borrow(types.descriptor)),
                    ("data".into(), ValType::stream(Some(ValType::U8))),
                ],
                Some(ValType::future(Some(append_fut_res_ty.clone()))),
            ),
            move |ctx, args| {
                let handle = expect_borrow_handle(args.first(), types.descriptor, "descriptor")?;
                let readable = expect_stream(args.get(1), "data")?;
                let shared = get_descriptor_shared(ctx, handle)?;
                let (mut store, resources) = ctx.split();
                let async_state = require_async_state(resources)?;
                let (handles, pending_io) = f.handles_and_queue_for(&mut store, resources)?;

                let (fut_r, fut_w) = {
                    let mut ag = async_state.lock().map_err(|_| {
                        component_err(ComponentError::resource("async state lock poisoned"))
                    })?;
                    alloc_completion_future(&mut ag, append_fut_res_ty.clone())?
                };

                // Validate write permissions and enable O_APPEND upfront.
                let fdstat = handles.fd_fdstat_get(&mut store, f.get_ctx.as_ref(), shared.fd);
                let invalid_err = match fdstat {
                    Ok(st) if st.filetype == 3 => Some(Errno::IsDir),
                    Ok(st) if (st.rights_base & rights::FD_WRITE) == 0 => Some(Errno::NotCapable),
                    Ok(st) => {
                        if (st.flags & fdflags::APPEND) == 0 {
                            let _ = handles.fd_fdstat_set_flags(
                                &mut store,
                                f.get_ctx.as_ref(),
                                shared.fd,
                                st.flags | fdflags::APPEND,
                            );
                        }
                        None
                    }
                    Err(e) => Some(e),
                };
                if let Some(e) = invalid_err {
                    if let Ok(mut ag) = async_state.lock() {
                        let _ = ag.stream_drop_readable(readable);
                    }
                    write_future_reliably_sync(
                        &async_state,
                        fut_w,
                        ComponentVal::err(Some(errno_to_fs_error_val(e))),
                    );
                    return Ok(Some(ComponentVal::Future(fut_r)));
                }

                // Fast-path: synchronously drain any already-buffered chunks directly via fd_write.
                let mut stream_done = false;
                let mut sync_err: Option<Errno> = None;
                loop {
                    let step = {
                        let mut ag = async_state.lock().map_err(|_| {
                            component_err(ComponentError::resource("async state lock poisoned"))
                        })?;
                        match ag.stream_read(readable, STREAM_CHUNK_ITEMS) {
                            Ok((code, _)) if AsyncResultCode::is_blocked(code) => {
                                let _ = ag.stream_cancel_read(readable);
                                None
                            }
                            Ok((code, items)) => {
                                if !items.is_empty() {
                                    let mut bytes = Vec::with_capacity(items.len());
                                    if decode_u8_items(items, &mut bytes).is_err() {
                                        let _ = ag.stream_drop_readable(readable);
                                        Some(Err(Errno::Inval))
                                    } else {
                                        Some(Ok(bytes))
                                    }
                                } else {
                                    let status = AsyncResultCode::status(code);
                                    if status == AsyncResultCode::DROPPED
                                        || status == AsyncResultCode::CANCELLED
                                    {
                                        let _ = ag.stream_drop_readable(readable);
                                        stream_done = true;
                                        None
                                    } else {
                                        None
                                    }
                                }
                            }
                            Err(_) => {
                                let _ = ag.stream_drop_readable(readable);
                                stream_done = true;
                                None
                            }
                        }
                    };
                    match step {
                        Some(Ok(bytes)) => {
                            if let Err(e) =
                                handles.fd_write(&mut store, f.get_ctx.as_ref(), shared.fd, &bytes)
                            {
                                if let Ok(mut ag) = async_state.lock() {
                                    let _ = ag.stream_drop_readable(readable);
                                }
                                sync_err = Some(e);
                                stream_done = true;
                                break;
                            }
                        }
                        Some(Err(e)) => {
                            sync_err = Some(e);
                            stream_done = true;
                            break;
                        }
                        None => break,
                    }
                }

                if stream_done {
                    let completion = match sync_err {
                        None => ComponentVal::ok(None),
                        Some(e) => ComponentVal::err(Some(errno_to_fs_error_val(e))),
                    };
                    write_future_reliably_sync(&async_state, fut_w, completion);
                    return Ok(Some(ComponentVal::Future(fut_r)));
                }

                shared.retain();
                pending_io.begin_sink();
                let fd_num = shared.fd;
                let q_chunk = Arc::clone(&pending_io);
                let q_done = Arc::clone(&pending_io);
                let shared_for_done = Arc::clone(&shared);
                spawn_byte_stream_sink(
                    async_state,
                    readable,
                    fut_w,
                    move |chunk| {
                        q_chunk.push(P3PendingIoOp::FileAppend {
                            fd: fd_num,
                            bytes: chunk,
                        });
                        Ok(())
                    },
                    move || {
                        q_done.push(P3PendingIoOp::ReleaseFd(shared_for_done));
                        q_done.end_sink();
                    },
                );
                Ok(Some(ComponentVal::Future(fut_r)))
            },
        )?;

        // `[method]descriptor.read-directory`
        // Drives `DirReadCursor` incrementally until true EOF (NO 16,384-entry truncation!).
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
                // Flush any pending directory/file ops first.
                let _ = f.handles_for(&mut store, resources)?;

                let cursor_res: std::result::Result<DirReadCursor, Errno> =
                    (f.get_ctx)(store.data_mut()).open_dir_cursor(shared.fd);
                let (sr, fr) = match cursor_res {
                    Ok(cursor) => match cursor
                        .read_batch(DIR_READDIR_MAX_ENTRIES, DIR_READDIR_CHUNK_BYTES)
                    {
                        Ok((batch, true)) => {
                            let entries: Vec<ComponentVal> = batch
                                .into_iter()
                                .map(|entry| {
                                    ComponentVal::Record(vec![
                                        ("type".into(), p1_filetype_to_val(entry.filetype as u8)),
                                        ("name".into(), ComponentVal::String(entry.name)),
                                    ])
                                })
                                .collect();
                            create_populated_stream_and_future(
                                &async_state,
                                dir_elem_ty.clone(),
                                dir_fut_ty.clone(),
                                entries,
                                ComponentVal::ok(None),
                            )?
                        }
                        Ok((batch, false)) => {
                            let initial: Vec<ComponentVal> = batch
                                .into_iter()
                                .map(|entry| {
                                    ComponentVal::Record(vec![
                                        ("type".into(), p1_filetype_to_val(entry.filetype as u8)),
                                        ("name".into(), ComponentVal::String(entry.name)),
                                    ])
                                })
                                .collect();
                            spawn_dir_cursor_feeder(
                                &async_state,
                                dir_elem_ty.clone(),
                                dir_fut_ty.clone(),
                                cursor,
                                initial,
                            )?
                        }
                        Err(e) => create_populated_stream_and_future(
                            &async_state,
                            dir_elem_ty.clone(),
                            dir_fut_ty.clone(),
                            Vec::new(),
                            ComponentVal::err(Some(errno_to_fs_error_val(e))),
                        )?,
                    },
                    Err(e) => create_populated_stream_and_future(
                        &async_state,
                        dir_elem_ty.clone(),
                        dir_fut_ty.clone(),
                        Vec::new(),
                        ComponentVal::err(Some(errno_to_fs_error_val(e))),
                    )?,
                };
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
                    // IMPORTANT: do NOT request `FD_SYNC | FD_DATASYNC` on read-only opens, as
                    // `wtime-wasi-host` treats sync rights as write capabilities and would reject
                    // read-only opens under read-only preopens with `NotCapable`.
                    let mut p1_rights: u64 = rights::FD_FILESTAT_GET
                        | rights::FD_FDSTAT_SET_FLAGS
                        | rights::FD_READDIR
                        | rights::PATH_OPEN
                        | rights::PATH_FILESTAT_GET
                        | rights::PATH_READLINK;
                    if (dflags & 1) != 0 {
                        p1_rights |=
                            rights::FD_READ | rights::FD_SEEK | rights::FD_TELL | rights::FD_ADVISE;
                    }
                    if (dflags & 2) != 0 {
                        p1_rights |= rights::FD_WRITE
                            | rights::FD_SEEK
                            | rights::FD_TELL
                            | rights::FD_FILESTAT_SET_SIZE
                            | rights::FD_FILESTAT_SET_TIMES
                            | rights::FD_SYNC
                            | rights::FD_DATASYNC;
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
                            | rights::PATH_SYMLINK
                            | rights::PATH_FILESTAT_SET_TIMES
                            | rights::FD_SYNC
                            | rights::FD_DATASYNC;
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
                    let (handles, pending_io) = f.handles_and_queue_for(&mut store, resources)?;
                    let fd = match handles.path_open(
                        &mut store,
                        f.get_ctx.as_ref(),
                        shared.fd,
                        dirflags,
                        &path,
                        oflags,
                        p1_rights,
                        p1_rights,
                        p1_fdflags,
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
                                    handles,
                                    pending_io,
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

        // `[method]descriptor.readlink-at`
        let f = Arc::clone(factory);
        inst.func_async(
            "[method]descriptor.readlink-at",
            ComponentFuncType::new_async(
                vec![
                    ("self".into(), ValType::Borrow(types.descriptor)),
                    ("path".into(), ValType::String),
                ],
                Some(ValType::result(Some(ValType::String), Some(err_ty.clone()))),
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
                    let out = match handles.path_readlink(
                        &mut store,
                        f.get_ctx.as_ref(),
                        shared.fd,
                        &path,
                    ) {
                        Ok(target) => ComponentVal::ok(Some(ComponentVal::String(target))),
                        Err(e) => ComponentVal::err(Some(errno_to_fs_error_val(e))),
                    };
                    Ok((ctx, Some(out)))
                })
            },
        )?;

        // `[method]descriptor.symlink-at`
        let f = Arc::clone(factory);
        inst.func_async(
            "[method]descriptor.symlink-at",
            ComponentFuncType::new_async(
                vec![
                    ("self".into(), ValType::Borrow(types.descriptor)),
                    ("old-path".into(), ValType::String),
                    ("new-path".into(), ValType::String),
                ],
                Some(res_void_err.clone()),
            ),
            move |mut ctx, args| {
                let f = Arc::clone(&f);
                Box::pin(async move {
                    let handle =
                        expect_borrow_handle(args.first(), types.descriptor, "descriptor")?;
                    let old_path = expect_string(args.get(1), "old-path")?.to_owned();
                    let new_path = expect_string(args.get(2), "new-path")?.to_owned();
                    let shared = get_descriptor_shared_async(&ctx, handle)?;
                    let (mut store, resources) = ctx.split();
                    let handles = f.handles_for(&mut store, resources)?;
                    let out = match handles.path_symlink(
                        &mut store,
                        f.get_ctx.as_ref(),
                        &old_path,
                        shared.fd,
                        &new_path,
                    ) {
                        Ok(()) => ComponentVal::ok(None),
                        Err(e) => ComponentVal::err(Some(errno_to_fs_error_val(e))),
                    };
                    Ok((ctx, Some(out)))
                })
            },
        )?;

        // `[method]descriptor.link-at`
        let f = Arc::clone(factory);
        inst.func_async(
            "[method]descriptor.link-at",
            ComponentFuncType::new_async(
                vec![
                    ("self".into(), ValType::Borrow(types.descriptor)),
                    ("old-path-flags".into(), path_flags_type()),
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
                    let old_pflags = flags_word(args.get(1))?;
                    let old_path = expect_string(args.get(2), "old-path")?.to_owned();
                    let new_h = expect_borrow_handle(args.get(3), types.descriptor, "descriptor")?;
                    let new_path = expect_string(args.get(4), "new-path")?.to_owned();
                    let old_shared = get_descriptor_shared_async(&ctx, old_h)?;
                    let new_shared = get_descriptor_shared_async(&ctx, new_h)?;
                    let lookup = if (old_pflags & 1) != 0 {
                        lookupflags::SYMLINK_FOLLOW
                    } else {
                        0
                    };
                    let (mut store, resources) = ctx.split();
                    let handles = f.handles_for(&mut store, resources)?;
                    let out = match handles.path_link(
                        &mut store,
                        f.get_ctx.as_ref(),
                        old_shared.fd,
                        lookup,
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

        // `[method]descriptor.advise`
        let f = Arc::clone(factory);
        inst.func_async(
            "[method]descriptor.advise",
            ComponentFuncType::new_async(
                vec![
                    ("self".into(), ValType::Borrow(types.descriptor)),
                    ("offset".into(), ValType::U64),
                    ("length".into(), ValType::U64),
                    ("advice".into(), advice_enum()),
                ],
                Some(res_void_err.clone()),
            ),
            move |mut ctx, args| {
                let f = Arc::clone(&f);
                Box::pin(async move {
                    let handle =
                        expect_borrow_handle(args.first(), types.descriptor, "descriptor")?;
                    let offset = expect_u64(args.get(1), "offset")?;
                    let length = expect_u64(args.get(2), "length")?;
                    let advice = match args.get(3) {
                        Some(ComponentVal::Enum { discriminant, .. }) if *discriminant <= 5 => {
                            *discriminant
                        }
                        _ => {
                            return Err(component_err(ComponentError::canon(
                                "expected advice enum",
                            )));
                        }
                    };
                    let shared = get_descriptor_shared_async(&ctx, handle)?;
                    let (mut store, resources) = ctx.split();
                    let handles = f.handles_for(&mut store, resources)?;
                    let out = match handles.fd_advise(
                        &mut store,
                        f.get_ctx.as_ref(),
                        shared.fd,
                        offset,
                        length,
                        advice,
                    ) {
                        Ok(()) => ComponentVal::ok(None),
                        Err(e) => ComponentVal::err(Some(errno_to_fs_error_val(e))),
                    };
                    Ok((ctx, Some(out)))
                })
            },
        )?;

        // `[method]descriptor.set-times`
        let f = Arc::clone(factory);
        inst.func_async(
            "[method]descriptor.set-times",
            ComponentFuncType::new_async(
                vec![
                    ("self".into(), ValType::Borrow(types.descriptor)),
                    ("data-access-timestamp".into(), new_timestamp_type()),
                    ("data-modification-timestamp".into(), new_timestamp_type()),
                ],
                Some(res_void_err.clone()),
            ),
            move |mut ctx, args| {
                let f = Arc::clone(&f);
                Box::pin(async move {
                    let handle =
                        expect_borrow_handle(args.first(), types.descriptor, "descriptor")?;
                    let atim_parsed = parse_new_timestamp(args.get(1), false)?;
                    let mtim_parsed = parse_new_timestamp(args.get(2), true)?;
                    let (atim, aflag) = match atim_parsed {
                        Ok(v) => v,
                        Err(e) => {
                            return Ok((
                                ctx,
                                Some(ComponentVal::err(Some(errno_to_fs_error_val(e)))),
                            ));
                        }
                    };
                    let (mtim, mflag) = match mtim_parsed {
                        Ok(v) => v,
                        Err(e) => {
                            return Ok((
                                ctx,
                                Some(ComponentVal::err(Some(errno_to_fs_error_val(e)))),
                            ));
                        }
                    };
                    let shared = get_descriptor_shared_async(&ctx, handle)?;
                    let (mut store, resources) = ctx.split();
                    let handles = f.handles_for(&mut store, resources)?;
                    let out = match handles.fd_filestat_set_times(
                        &mut store,
                        f.get_ctx.as_ref(),
                        shared.fd,
                        atim,
                        mtim,
                        aflag | mflag,
                    ) {
                        Ok(()) => ComponentVal::ok(None),
                        Err(e) => ComponentVal::err(Some(errno_to_fs_error_val(e))),
                    };
                    Ok((ctx, Some(out)))
                })
            },
        )?;

        // `[method]descriptor.set-times-at`
        let f = Arc::clone(factory);
        inst.func_async(
            "[method]descriptor.set-times-at",
            ComponentFuncType::new_async(
                vec![
                    ("self".into(), ValType::Borrow(types.descriptor)),
                    ("path-flags".into(), path_flags_type()),
                    ("path".into(), ValType::String),
                    ("data-access-timestamp".into(), new_timestamp_type()),
                    ("data-modification-timestamp".into(), new_timestamp_type()),
                ],
                Some(res_void_err.clone()),
            ),
            move |mut ctx, args| {
                let f = Arc::clone(&f);
                Box::pin(async move {
                    let handle =
                        expect_borrow_handle(args.first(), types.descriptor, "descriptor")?;
                    let pflags = flags_word(args.get(1))?;
                    let path = expect_string(args.get(2), "path")?.to_owned();
                    let atim_parsed = parse_new_timestamp(args.get(3), false)?;
                    let mtim_parsed = parse_new_timestamp(args.get(4), true)?;
                    let (atim, aflag) = match atim_parsed {
                        Ok(v) => v,
                        Err(e) => {
                            return Ok((
                                ctx,
                                Some(ComponentVal::err(Some(errno_to_fs_error_val(e)))),
                            ));
                        }
                    };
                    let (mtim, mflag) = match mtim_parsed {
                        Ok(v) => v,
                        Err(e) => {
                            return Ok((
                                ctx,
                                Some(ComponentVal::err(Some(errno_to_fs_error_val(e)))),
                            ));
                        }
                    };
                    let lookup = if (pflags & 1) != 0 {
                        lookupflags::SYMLINK_FOLLOW
                    } else {
                        0
                    };
                    let shared = get_descriptor_shared_async(&ctx, handle)?;
                    let (mut store, resources) = ctx.split();
                    let handles = f.handles_for(&mut store, resources)?;
                    let out = match handles.path_filestat_set_times(
                        &mut store,
                        f.get_ctx.as_ref(),
                        shared.fd,
                        lookup,
                        &path,
                        atim,
                        mtim,
                        aflag | mflag,
                    ) {
                        Ok(()) => ComponentVal::ok(None),
                        Err(e) => ComponentVal::err(Some(errno_to_fs_error_val(e))),
                    };
                    Ok((ctx, Some(out)))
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
                    let out =
                        match handles.fd_filestat_get(&mut store, f.get_ctx.as_ref(), shared.fd) {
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
                    let out = match handles.path_filestat_get(
                        &mut store,
                        f.get_ctx.as_ref(),
                        shared.fd,
                        lookup,
                        &path,
                    ) {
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
                    Some(descriptor_type_variant()),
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
                    let out = match handles.fd_fdstat_get(&mut store, f.get_ctx.as_ref(), shared.fd)
                    {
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
                    let out = match handles.fd_fdstat_get(&mut store, f.get_ctx.as_ref(), shared.fd)
                    {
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

        // `[method]descriptor.is-same-object`
        let f = Arc::clone(factory);
        inst.func_async(
            "[method]descriptor.is-same-object",
            ComponentFuncType::new_async(
                vec![
                    ("self".into(), ValType::Borrow(types.descriptor)),
                    ("other".into(), ValType::Borrow(types.descriptor)),
                ],
                Some(ValType::Bool),
            ),
            move |mut ctx, args| {
                let f = Arc::clone(&f);
                Box::pin(async move {
                    let h1 = expect_borrow_handle(args.first(), types.descriptor, "descriptor")?;
                    let h2 = expect_borrow_handle(args.get(1), types.descriptor, "descriptor")?;
                    let s1 = get_descriptor_shared_async(&ctx, h1)?;
                    let s2 = get_descriptor_shared_async(&ctx, h2)?;
                    if s1.fd == s2.fd {
                        return Ok((ctx, Some(ComponentVal::Bool(true))));
                    }
                    let (mut store, resources) = ctx.split();
                    let handles = f.handles_for(&mut store, resources)?;
                    let same = match (
                        handles.fd_filestat_get(&mut store, f.get_ctx.as_ref(), s1.fd),
                        handles.fd_filestat_get(&mut store, f.get_ctx.as_ref(), s2.fd),
                    ) {
                        (Ok(a), Ok(b)) => a.dev == b.dev && a.ino == b.ino && a.ino != 0,
                        _ => false,
                    };
                    Ok((ctx, Some(ComponentVal::Bool(same))))
                })
            },
        )?;

        // `[method]descriptor.metadata-hash`
        let f = Arc::clone(factory);
        inst.func_async(
            "[method]descriptor.metadata-hash",
            ComponentFuncType::new_async(
                vec![("self".into(), ValType::Borrow(types.descriptor))],
                Some(ValType::result(
                    Some(metadata_hash_value_type()),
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
                    let out =
                        match handles.fd_filestat_get(&mut store, f.get_ctx.as_ref(), shared.fd) {
                            Ok(info) => ComponentVal::ok(Some(ComponentVal::Record(vec![
                                ("lower".into(), ComponentVal::U64(info.ino)),
                                ("upper".into(), ComponentVal::U64(info.dev)),
                            ]))),
                            Err(e) => ComponentVal::err(Some(errno_to_fs_error_val(e))),
                        };
                    Ok((ctx, Some(out)))
                })
            },
        )?;

        // `[method]descriptor.metadata-hash-at`
        let f = Arc::clone(factory);
        inst.func_async(
            "[method]descriptor.metadata-hash-at",
            ComponentFuncType::new_async(
                vec![
                    ("self".into(), ValType::Borrow(types.descriptor)),
                    ("path-flags".into(), path_flags_type()),
                    ("path".into(), ValType::String),
                ],
                Some(ValType::result(
                    Some(metadata_hash_value_type()),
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
                    let out = match handles.path_filestat_get(
                        &mut store,
                        f.get_ctx.as_ref(),
                        shared.fd,
                        lookup,
                        &path,
                    ) {
                        Ok(info) => ComponentVal::ok(Some(ComponentVal::Record(vec![
                            ("lower".into(), ComponentVal::U64(info.ino)),
                            ("upper".into(), ComponentVal::U64(info.dev)),
                        ]))),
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
                    let out = match handles.path_create_directory(
                        &mut store,
                        f.get_ctx.as_ref(),
                        shared.fd,
                        &path,
                    ) {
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
                    let out = match handles.path_unlink_file(
                        &mut store,
                        f.get_ctx.as_ref(),
                        shared.fd,
                        &path,
                    ) {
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
                    let out = match handles.path_remove_directory(
                        &mut store,
                        f.get_ctx.as_ref(),
                        shared.fd,
                        &path,
                    ) {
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
                        f.get_ctx.as_ref(),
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
                    let out = match handles.fd_filestat_set_size(
                        &mut store,
                        f.get_ctx.as_ref(),
                        shared.fd,
                        size,
                    ) {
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
                    let out = match handles.fd_fdstat_get(&mut store, f.get_ctx.as_ref(), shared.fd)
                    {
                        Ok(st) if (st.rights_base & rights::FD_SYNC) == 0 => ComponentVal::ok(None),
                        Ok(_) => match handles.fd_sync(&mut store, f.get_ctx.as_ref(), shared.fd) {
                            Ok(()) => ComponentVal::ok(None),
                            Err(e) => ComponentVal::err(Some(errno_to_fs_error_val(e))),
                        },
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
                    let out = match handles.fd_fdstat_get(&mut store, f.get_ctx.as_ref(), shared.fd)
                    {
                        Ok(st) if (st.rights_base & rights::FD_DATASYNC) == 0 => {
                            ComponentVal::ok(None)
                        }
                        Ok(_) => {
                            match handles.fd_datasync(&mut store, f.get_ctx.as_ref(), shared.fd) {
                                Ok(()) => ComponentVal::ok(None),
                                Err(e) => ComponentVal::err(Some(errno_to_fs_error_val(e))),
                            }
                        }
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
                let (handles, pending_io) = f.handles_and_queue_for(&mut store, resources)?;
                let dirs = handles.preopens(&mut store, f.get_ctx.as_ref());
                let mut rguard = resources.lock().map_err(|_| {
                    component_err(ComponentError::resource("resource table lock poisoned"))
                })?;
                let mut out = Vec::with_capacity(dirs.len());
                for (fd, guest_path) in dirs {
                    let shared = P3SharedFd::new(fd, true, handles.fd_close, handles.mem);
                    let handle = rguard
                        .new_host_own(
                            types.descriptor,
                            P3Descriptor {
                                shared,
                                handles,
                                pending_io: Arc::clone(&pending_io),
                            },
                        )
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

    let sock_err_ty = p3_socket_error_type();
    let res_void_sock_err = ValType::result(None, Some(sock_err_ty.clone()));
    let sock_addr_ty = ip_socket_address_type();
    let dns_err_ty = p3_dns_error_type();

    {
        let inst = linker.instance(WASI_P3_SOCKETS_TYPES);
        inst.resource(
            "tcp-socket",
            types.tcp_socket,
            NativeResourceDestructor::None,
        )?;
        inst.resource(
            "udp-socket",
            types.udp_socket,
            NativeResourceDestructor::None,
        )?;
        inst.ty("duration", ComponentType::Val(ValType::U64))
            .ty("error-code", ComponentType::Val(sock_err_ty.clone()))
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
            );

        // --- `tcp-socket` ---

        // `[static]tcp-socket.create`
        let q = quota.clone();
        inst.func(
            "[static]tcp-socket.create",
            ComponentFuncType::new(
                vec![("address-family".into(), ip_address_family_type())],
                Some(ValType::result(
                    Some(ValType::Own(types.tcp_socket)),
                    Some(sock_err_ty.clone()),
                )),
            ),
            move |ctx, args| {
                let family = P3IpAddressFamily::from_val(args.first())?;
                let slot = match q.try_acquire() {
                    Ok(s) => s,
                    Err(_) => {
                        return Ok(Some(ComponentVal::err(Some(
                            P3SocketErrorCode::OutOfMemory.to_val(),
                        ))));
                    }
                };
                let sock = P3TcpSocket {
                    inner: Arc::new(Mutex::new(P3TcpSocketInner {
                        family,
                        state: P3TcpState::Unbound,
                        opts: P3TcpSocketOptions::default(),
                        slot: Arc::new(slot),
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
                Some(res_void_sock_err.clone()),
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
                    return Ok(Some(ComponentVal::err(Some(
                        P3SocketErrorCode::InvalidState.to_val(),
                    ))));
                }
                if !guard.family.matches_addr(addr) {
                    return Ok(Some(ComponentVal::err(Some(
                        P3SocketErrorCode::InvalidArgument.to_val(),
                    ))));
                }
                if !pol.permits_socket_addr(addr) {
                    return Ok(Some(ComponentVal::err(Some(
                        P3SocketErrorCode::AccessDenied.to_val(),
                    ))));
                }
                let listener = match TcpListener::bind(addr) {
                    Ok(l) => l,
                    Err(e) => {
                        return Ok(Some(ComponentVal::err(Some(
                            io_err_to_p3_socket_error(&e).to_val(),
                        ))));
                    }
                };
                if let Err(e) = listener.set_nonblocking(true) {
                    return Ok(Some(ComponentVal::err(Some(
                        io_err_to_p3_socket_error(&e).to_val(),
                    ))));
                }
                let _ = listener.set_ttl(u32::from(guard.opts.hop_limit));
                guard.state = P3TcpState::Bound(listener);
                Ok(Some(ComponentVal::ok(None)))
            },
        )?;

        // `[method]tcp-socket.listen`
        // Allows BOTH explicitly `Bound` sockets and `Unbound` sockets (performing a policy-checked
        // implicit bind per `sockets.wit`). Dropping the parent `tcp-socket` handle does NOT kill
        // the returned accept stream.
        let q = quota.clone();
        let pol = policy.clone();
        inst.func(
            "[method]tcp-socket.listen",
            ComponentFuncType::new(
                vec![("self".into(), ValType::Borrow(types.tcp_socket))],
                Some(ValType::result(
                    Some(ValType::stream(Some(ValType::Own(types.tcp_socket)))),
                    Some(sock_err_ty.clone()),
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
                let family = guard.family;
                let opts = guard.opts;
                let slot = Arc::clone(&guard.slot);
                let prev = std::mem::replace(&mut guard.state, P3TcpState::Closed);
                let listener = match prev {
                    P3TcpState::Bound(l) => l,
                    P3TcpState::Unbound => {
                        let bind_addr = match implicit_bind_addr_for_policy(family, &pol) {
                            Ok(a) => a,
                            Err(code) => {
                                guard.state = P3TcpState::Unbound;
                                return Ok(Some(ComponentVal::err(Some(code.to_val()))));
                            }
                        };
                        let l = match TcpListener::bind(bind_addr) {
                            Ok(l) => l,
                            Err(e) => {
                                guard.state = P3TcpState::Unbound;
                                return Ok(Some(ComponentVal::err(Some(
                                    io_err_to_p3_socket_error(&e).to_val(),
                                ))));
                            }
                        };
                        if let Err(e) = l.set_nonblocking(true) {
                            guard.state = P3TcpState::Unbound;
                            return Ok(Some(ComponentVal::err(Some(
                                io_err_to_p3_socket_error(&e).to_val(),
                            ))));
                        }
                        let _ = l.set_ttl(u32::from(opts.hop_limit));
                        l
                    }
                    other => {
                        guard.state = other;
                        return Ok(Some(ComponentVal::err(Some(
                            P3SocketErrorCode::InvalidState.to_val(),
                        ))));
                    }
                };
                let (sr, sw) = match async_state
                    .lock()
                    .map_err(|_| {
                        component_err(ComponentError::resource("async state lock poisoned"))
                    })?
                    .stream_new(Some(ValType::Own(types.tcp_socket)))
                {
                    Ok(pair) => pair,
                    Err(e) => {
                        guard.state = P3TcpState::Bound(listener);
                        return Err(component_err(e));
                    }
                };
                let listener = Arc::new(listener);
                guard.state = P3TcpState::Listening {
                    listener: Arc::clone(&listener),
                };
                drop(guard);

                spawn_tcp_accept_pump(
                    listener,
                    slot,
                    family,
                    opts,
                    q.clone(),
                    types.tcp_socket,
                    Arc::clone(ctx.resources()),
                    async_state,
                    sw,
                );
                Ok(Some(ComponentVal::ok(Some(ComponentVal::Stream(sr)))))
            },
        )?;

        // `[method]tcp-socket.connect`
        // Allows BOTH `Unbound` and explicitly `Bound` sockets per `sockets.wit`.
        let pol = policy.clone();
        inst.func_async(
            "[method]tcp-socket.connect",
            ComponentFuncType::new_async(
                vec![
                    ("self".into(), ValType::Borrow(types.tcp_socket)),
                    ("remote-address".into(), sock_addr_ty.clone()),
                ],
                Some(res_void_sock_err.clone()),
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

                    let hop_limit = {
                        let mut guard = inner.lock().map_err(|_| {
                            component_err(ComponentError::resource("tcp-socket lock poisoned"))
                        })?;
                        if !matches!(guard.state, P3TcpState::Unbound | P3TcpState::Bound(_)) {
                            return Ok((
                                ctx,
                                Some(ComponentVal::err(Some(
                                    P3SocketErrorCode::InvalidState.to_val(),
                                ))),
                            ));
                        }
                        if !guard.family.matches_addr(addr)
                            || addr.port() == 0
                            || addr.ip().is_unspecified()
                        {
                            return Ok((
                                ctx,
                                Some(ComponentVal::err(Some(
                                    P3SocketErrorCode::InvalidArgument.to_val(),
                                ))),
                            ));
                        }
                        if !pol.permits_socket_addr(addr) {
                            return Ok((
                                ctx,
                                Some(ComponentVal::err(Some(
                                    P3SocketErrorCode::AccessDenied.to_val(),
                                ))),
                            ));
                        }
                        // Releases any pre-bound `TcpListener` placeholder before dialing.
                        guard.state = P3TcpState::Connecting;
                        guard.opts.hop_limit
                    };

                    let outcome = AsyncTcpConnectFuture::start(addr, connect_timeout).await;
                    let mut guard = inner.lock().map_err(|_| {
                        component_err(ComponentError::resource("tcp-socket lock poisoned"))
                    })?;
                    match outcome {
                        Ok(stream) => {
                            let _ = stream.set_ttl(u32::from(hop_limit));
                            guard.state = P3TcpState::Connected {
                                stream: Arc::new(stream),
                                sending: false,
                                receiving: false,
                            };
                            Ok((ctx, Some(ComponentVal::ok(None))))
                        }
                        Err(code) => {
                            guard.state = P3TcpState::Closed;
                            Ok((ctx, Some(ComponentVal::err(Some(code.to_val())))))
                        }
                    }
                })
            },
        )?;

        // `[method]tcp-socket.send`
        // Per official `sockets.wit`, synchronous returning `future<result<_, error-code>>`,
        // enforcing at-most-once `send` per socket and issuing `Shutdown::Write` on stream EOF.
        let send_fut_res_ty = res_void_sock_err.clone();
        inst.func(
            "[method]tcp-socket.send",
            ComponentFuncType::new(
                vec![
                    ("self".into(), ValType::Borrow(types.tcp_socket)),
                    ("data".into(), ValType::stream(Some(ValType::U8))),
                ],
                Some(ValType::future(Some(send_fut_res_ty.clone()))),
            ),
            move |ctx, args| {
                let handle = expect_borrow_handle(args.first(), types.tcp_socket, "tcp-socket")?;
                let readable = expect_stream(args.get(1), "data")?;
                let async_state = require_async_state(ctx.resources())?;
                let inner = ctx.with_resources(|table| {
                    Ok(Arc::clone(
                        &table.get_host_payload::<P3TcpSocket>(handle)?.inner,
                    ))
                })?;

                let (fut_r, fut_w) = {
                    let mut ag = async_state.lock().map_err(|_| {
                        component_err(ComponentError::resource("async state lock poisoned"))
                    })?;
                    alloc_completion_future(&mut ag, send_fut_res_ty.clone())?
                };

                let stream_and_slot = {
                    let mut guard = inner.lock().map_err(|_| {
                        component_err(ComponentError::resource("tcp-socket lock poisoned"))
                    })?;
                    let slot = Arc::clone(&guard.slot);
                    match &mut guard.state {
                        P3TcpState::Connected {
                            stream, sending, ..
                        } if !*sending => {
                            *sending = true;
                            Some((Arc::clone(stream), slot))
                        }
                        _ => None,
                    }
                };

                let Some((stream, slot)) = stream_and_slot else {
                    if let Ok(mut ag) = async_state.lock() {
                        let _ = ag.stream_drop_readable(readable);
                    }
                    write_future_reliably_sync(
                        &async_state,
                        fut_w,
                        ComponentVal::err(Some(P3SocketErrorCode::InvalidState.to_val())),
                    );
                    return Ok(Some(ComponentVal::Future(fut_r)));
                };

                spawn_tcp_send_pump(stream, slot, async_state, readable, fut_w, io_timeout);
                Ok(Some(ComponentVal::Future(fut_r)))
            },
        )?;

        // `[method]tcp-socket.receive`
        let rx_fut_ty = res_void_sock_err.clone();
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

                let stream_and_slot = {
                    let mut guard = inner.lock().map_err(|_| {
                        component_err(ComponentError::resource("tcp-socket lock poisoned"))
                    })?;
                    let slot = Arc::clone(&guard.slot);
                    match &mut guard.state {
                        P3TcpState::Connected {
                            stream, receiving, ..
                        } if !*receiving => {
                            *receiving = true;
                            Some((Arc::clone(stream), slot))
                        }
                        _ => None,
                    }
                };

                let Some((stream, slot)) = stream_and_slot else {
                    let (sr, fr) = create_populated_byte_stream_and_future(
                        &async_state,
                        rx_fut_ty.clone(),
                        Vec::new(),
                        ComponentVal::err(Some(P3SocketErrorCode::InvalidState.to_val())),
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
                            done_status = Some(ComponentVal::err(Some(
                                io_err_to_p3_socket_error(&e).to_val(),
                            )));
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
                    let (fr, fw) = match alloc_completion_future(&mut ag, rx_fut_ty.clone()) {
                        Ok(pair) => pair,
                        Err(e) => {
                            let _ = ag.stream_drop_writable(sw);
                            let _ = ag.stream_drop_readable(sr);
                            return Err(e);
                        }
                    };
                    (sr, sw, fr, fw)
                };

                // Hand `initial` directly into the pump's pending queue so buffer pressure can
                // NEVER drop initial bytes.
                spawn_tcp_rx_pump(stream, slot, async_state, sw, fw, initial);
                Ok(Some(ComponentVal::Tuple(vec![
                    ComponentVal::Stream(sr),
                    ComponentVal::Future(fr),
                ])))
            },
        )?;

        // `[method]tcp-socket.get-local-address`
        inst.func(
            "[method]tcp-socket.get-local-address",
            ComponentFuncType::new(
                vec![("self".into(), ValType::Borrow(types.tcp_socket))],
                Some(ValType::result(
                    Some(sock_addr_ty.clone()),
                    Some(sock_err_ty.clone()),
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
                    P3TcpState::Bound(l) => {
                        l.local_addr().map_err(|e| io_err_to_p3_socket_error(&e))
                    }
                    P3TcpState::Listening { listener } => listener
                        .local_addr()
                        .map_err(|e| io_err_to_p3_socket_error(&e)),
                    P3TcpState::Connected { stream, .. } => stream
                        .local_addr()
                        .map_err(|e| io_err_to_p3_socket_error(&e)),
                    _ => Err(P3SocketErrorCode::InvalidState),
                };
                Ok(Some(match addr_res {
                    Ok(a) => ComponentVal::ok(Some(socket_addr_to_val(a))),
                    Err(c) => ComponentVal::err(Some(c.to_val())),
                }))
            },
        )?;

        // `[method]tcp-socket.get-remote-address`
        inst.func(
            "[method]tcp-socket.get-remote-address",
            ComponentFuncType::new(
                vec![("self".into(), ValType::Borrow(types.tcp_socket))],
                Some(ValType::result(
                    Some(sock_addr_ty.clone()),
                    Some(sock_err_ty.clone()),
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
                    P3TcpState::Connected { stream, .. } => stream
                        .peer_addr()
                        .map_err(|e| io_err_to_p3_socket_error(&e)),
                    _ => Err(P3SocketErrorCode::InvalidState),
                };
                Ok(Some(match addr_res {
                    Ok(a) => ComponentVal::ok(Some(socket_addr_to_val(a))),
                    Err(c) => ComponentVal::err(Some(c.to_val())),
                }))
            },
        )?;

        // `[method]tcp-socket.get-is-listening`
        inst.func(
            "[method]tcp-socket.get-is-listening",
            ComponentFuncType::new(
                vec![("self".into(), ValType::Borrow(types.tcp_socket))],
                Some(ValType::Bool),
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
                Ok(Some(ComponentVal::Bool(matches!(
                    guard.state,
                    P3TcpState::Listening { .. }
                ))))
            },
        )?;

        // `[method]tcp-socket.get-address-family`
        inst.func(
            "[method]tcp-socket.get-address-family",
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

        // `[method]tcp-socket.set-listen-backlog-size`
        inst.func(
            "[method]tcp-socket.set-listen-backlog-size",
            ComponentFuncType::new(
                vec![
                    ("self".into(), ValType::Borrow(types.tcp_socket)),
                    ("value".into(), ValType::U64),
                ],
                Some(res_void_sock_err.clone()),
            ),
            move |ctx, args| {
                let handle = expect_borrow_handle(args.first(), types.tcp_socket, "tcp-socket")?;
                let value = expect_u64(args.get(1), "value")?;
                if value == 0 {
                    return Ok(Some(ComponentVal::err(Some(
                        P3SocketErrorCode::InvalidArgument.to_val(),
                    ))));
                }
                let inner = ctx.with_resources(|table| {
                    Ok(Arc::clone(
                        &table.get_host_payload::<P3TcpSocket>(handle)?.inner,
                    ))
                })?;
                let mut guard = inner.lock().map_err(|_| {
                    component_err(ComponentError::resource("tcp-socket lock poisoned"))
                })?;
                match guard.state {
                    P3TcpState::Unbound | P3TcpState::Bound(_) => {
                        guard.opts.listen_backlog = value;
                        Ok(Some(ComponentVal::ok(None)))
                    }
                    P3TcpState::Listening { .. } => Ok(Some(ComponentVal::err(Some(
                        P3SocketErrorCode::NotSupported.to_val(),
                    )))),
                    _ => Ok(Some(ComponentVal::err(Some(
                        P3SocketErrorCode::InvalidState.to_val(),
                    )))),
                }
            },
        )?;

        // `[method]tcp-socket.get/set-keep-alive-*`, `hop-limit`, `receive/send-buffer-size`
        inst.func(
            "[method]tcp-socket.get-keep-alive-enabled",
            ComponentFuncType::new(
                vec![("self".into(), ValType::Borrow(types.tcp_socket))],
                Some(ValType::result(
                    Some(ValType::Bool),
                    Some(sock_err_ty.clone()),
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
                if matches!(guard.state, P3TcpState::Closed) {
                    return Ok(Some(ComponentVal::err(Some(
                        P3SocketErrorCode::InvalidState.to_val(),
                    ))));
                }
                Ok(Some(ComponentVal::ok(Some(ComponentVal::Bool(
                    guard.opts.keep_alive_enabled,
                )))))
            },
        )?;

        inst.func(
            "[method]tcp-socket.set-keep-alive-enabled",
            ComponentFuncType::new(
                vec![
                    ("self".into(), ValType::Borrow(types.tcp_socket)),
                    ("value".into(), ValType::Bool),
                ],
                Some(res_void_sock_err.clone()),
            ),
            move |ctx, args| {
                let handle = expect_borrow_handle(args.first(), types.tcp_socket, "tcp-socket")?;
                let value = expect_bool(args.get(1), "value")?;
                let inner = ctx.with_resources(|table| {
                    Ok(Arc::clone(
                        &table.get_host_payload::<P3TcpSocket>(handle)?.inner,
                    ))
                })?;
                let mut guard = inner.lock().map_err(|_| {
                    component_err(ComponentError::resource("tcp-socket lock poisoned"))
                })?;
                if matches!(guard.state, P3TcpState::Closed) {
                    return Ok(Some(ComponentVal::err(Some(
                        P3SocketErrorCode::InvalidState.to_val(),
                    ))));
                }
                guard.opts.keep_alive_enabled = value;
                Ok(Some(ComponentVal::ok(None)))
            },
        )?;

        inst.func(
            "[method]tcp-socket.get-keep-alive-idle-time",
            ComponentFuncType::new(
                vec![("self".into(), ValType::Borrow(types.tcp_socket))],
                Some(ValType::result(
                    Some(ValType::U64),
                    Some(sock_err_ty.clone()),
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
                if matches!(guard.state, P3TcpState::Closed) {
                    return Ok(Some(ComponentVal::err(Some(
                        P3SocketErrorCode::InvalidState.to_val(),
                    ))));
                }
                Ok(Some(ComponentVal::ok(Some(ComponentVal::U64(
                    guard.opts.keep_alive_idle_ns,
                )))))
            },
        )?;

        inst.func(
            "[method]tcp-socket.set-keep-alive-idle-time",
            ComponentFuncType::new(
                vec![
                    ("self".into(), ValType::Borrow(types.tcp_socket)),
                    ("value".into(), ValType::U64),
                ],
                Some(res_void_sock_err.clone()),
            ),
            move |ctx, args| {
                let handle = expect_borrow_handle(args.first(), types.tcp_socket, "tcp-socket")?;
                let value = expect_u64(args.get(1), "value")?;
                if value == 0 {
                    return Ok(Some(ComponentVal::err(Some(
                        P3SocketErrorCode::InvalidArgument.to_val(),
                    ))));
                }
                let inner = ctx.with_resources(|table| {
                    Ok(Arc::clone(
                        &table.get_host_payload::<P3TcpSocket>(handle)?.inner,
                    ))
                })?;
                let mut guard = inner.lock().map_err(|_| {
                    component_err(ComponentError::resource("tcp-socket lock poisoned"))
                })?;
                if matches!(guard.state, P3TcpState::Closed) {
                    return Ok(Some(ComponentVal::err(Some(
                        P3SocketErrorCode::InvalidState.to_val(),
                    ))));
                }
                guard.opts.keep_alive_idle_ns = value;
                Ok(Some(ComponentVal::ok(None)))
            },
        )?;

        inst.func(
            "[method]tcp-socket.get-keep-alive-interval",
            ComponentFuncType::new(
                vec![("self".into(), ValType::Borrow(types.tcp_socket))],
                Some(ValType::result(
                    Some(ValType::U64),
                    Some(sock_err_ty.clone()),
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
                if matches!(guard.state, P3TcpState::Closed) {
                    return Ok(Some(ComponentVal::err(Some(
                        P3SocketErrorCode::InvalidState.to_val(),
                    ))));
                }
                Ok(Some(ComponentVal::ok(Some(ComponentVal::U64(
                    guard.opts.keep_alive_interval_ns,
                )))))
            },
        )?;

        inst.func(
            "[method]tcp-socket.set-keep-alive-interval",
            ComponentFuncType::new(
                vec![
                    ("self".into(), ValType::Borrow(types.tcp_socket)),
                    ("value".into(), ValType::U64),
                ],
                Some(res_void_sock_err.clone()),
            ),
            move |ctx, args| {
                let handle = expect_borrow_handle(args.first(), types.tcp_socket, "tcp-socket")?;
                let value = expect_u64(args.get(1), "value")?;
                if value == 0 {
                    return Ok(Some(ComponentVal::err(Some(
                        P3SocketErrorCode::InvalidArgument.to_val(),
                    ))));
                }
                let inner = ctx.with_resources(|table| {
                    Ok(Arc::clone(
                        &table.get_host_payload::<P3TcpSocket>(handle)?.inner,
                    ))
                })?;
                let mut guard = inner.lock().map_err(|_| {
                    component_err(ComponentError::resource("tcp-socket lock poisoned"))
                })?;
                if matches!(guard.state, P3TcpState::Closed) {
                    return Ok(Some(ComponentVal::err(Some(
                        P3SocketErrorCode::InvalidState.to_val(),
                    ))));
                }
                guard.opts.keep_alive_interval_ns = value;
                Ok(Some(ComponentVal::ok(None)))
            },
        )?;

        inst.func(
            "[method]tcp-socket.get-keep-alive-count",
            ComponentFuncType::new(
                vec![("self".into(), ValType::Borrow(types.tcp_socket))],
                Some(ValType::result(
                    Some(ValType::U32),
                    Some(sock_err_ty.clone()),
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
                if matches!(guard.state, P3TcpState::Closed) {
                    return Ok(Some(ComponentVal::err(Some(
                        P3SocketErrorCode::InvalidState.to_val(),
                    ))));
                }
                Ok(Some(ComponentVal::ok(Some(ComponentVal::U32(
                    guard.opts.keep_alive_count,
                )))))
            },
        )?;

        inst.func(
            "[method]tcp-socket.set-keep-alive-count",
            ComponentFuncType::new(
                vec![
                    ("self".into(), ValType::Borrow(types.tcp_socket)),
                    ("value".into(), ValType::U32),
                ],
                Some(res_void_sock_err.clone()),
            ),
            move |ctx, args| {
                let handle = expect_borrow_handle(args.first(), types.tcp_socket, "tcp-socket")?;
                let value = expect_u32(args.get(1), "value")?;
                if value == 0 {
                    return Ok(Some(ComponentVal::err(Some(
                        P3SocketErrorCode::InvalidArgument.to_val(),
                    ))));
                }
                let inner = ctx.with_resources(|table| {
                    Ok(Arc::clone(
                        &table.get_host_payload::<P3TcpSocket>(handle)?.inner,
                    ))
                })?;
                let mut guard = inner.lock().map_err(|_| {
                    component_err(ComponentError::resource("tcp-socket lock poisoned"))
                })?;
                if matches!(guard.state, P3TcpState::Closed) {
                    return Ok(Some(ComponentVal::err(Some(
                        P3SocketErrorCode::InvalidState.to_val(),
                    ))));
                }
                guard.opts.keep_alive_count = value;
                Ok(Some(ComponentVal::ok(None)))
            },
        )?;

        inst.func(
            "[method]tcp-socket.get-hop-limit",
            ComponentFuncType::new(
                vec![("self".into(), ValType::Borrow(types.tcp_socket))],
                Some(ValType::result(
                    Some(ValType::U8),
                    Some(sock_err_ty.clone()),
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
                if matches!(guard.state, P3TcpState::Closed) {
                    return Ok(Some(ComponentVal::err(Some(
                        P3SocketErrorCode::InvalidState.to_val(),
                    ))));
                }
                let live_ttl = match &guard.state {
                    P3TcpState::Bound(l) => l.ttl().ok().and_then(|v| u8::try_from(v).ok()),
                    P3TcpState::Listening { listener } => {
                        listener.ttl().ok().and_then(|v| u8::try_from(v).ok())
                    }
                    P3TcpState::Connected { stream, .. } => {
                        stream.ttl().ok().and_then(|v| u8::try_from(v).ok())
                    }
                    _ => None,
                };
                Ok(Some(ComponentVal::ok(Some(ComponentVal::U8(
                    live_ttl.unwrap_or(guard.opts.hop_limit),
                )))))
            },
        )?;

        inst.func(
            "[method]tcp-socket.set-hop-limit",
            ComponentFuncType::new(
                vec![
                    ("self".into(), ValType::Borrow(types.tcp_socket)),
                    ("value".into(), ValType::U8),
                ],
                Some(res_void_sock_err.clone()),
            ),
            move |ctx, args| {
                let handle = expect_borrow_handle(args.first(), types.tcp_socket, "tcp-socket")?;
                let value = expect_u8(args.get(1), "value")?;
                if value == 0 {
                    return Ok(Some(ComponentVal::err(Some(
                        P3SocketErrorCode::InvalidArgument.to_val(),
                    ))));
                }
                let inner = ctx.with_resources(|table| {
                    Ok(Arc::clone(
                        &table.get_host_payload::<P3TcpSocket>(handle)?.inner,
                    ))
                })?;
                let mut guard = inner.lock().map_err(|_| {
                    component_err(ComponentError::resource("tcp-socket lock poisoned"))
                })?;
                if matches!(guard.state, P3TcpState::Closed) {
                    return Ok(Some(ComponentVal::err(Some(
                        P3SocketErrorCode::InvalidState.to_val(),
                    ))));
                }
                let res = match &guard.state {
                    P3TcpState::Bound(l) => l.set_ttl(u32::from(value)),
                    P3TcpState::Listening { listener } => listener.set_ttl(u32::from(value)),
                    P3TcpState::Connected { stream, .. } => stream.set_ttl(u32::from(value)),
                    _ => Ok(()),
                };
                if let Err(e) = res {
                    return Ok(Some(ComponentVal::err(Some(
                        io_err_to_p3_socket_error(&e).to_val(),
                    ))));
                }
                guard.opts.hop_limit = value;
                Ok(Some(ComponentVal::ok(None)))
            },
        )?;

        inst.func(
            "[method]tcp-socket.get-receive-buffer-size",
            ComponentFuncType::new(
                vec![("self".into(), ValType::Borrow(types.tcp_socket))],
                Some(ValType::result(
                    Some(ValType::U64),
                    Some(sock_err_ty.clone()),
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
                if matches!(guard.state, P3TcpState::Closed) {
                    return Ok(Some(ComponentVal::err(Some(
                        P3SocketErrorCode::InvalidState.to_val(),
                    ))));
                }
                Ok(Some(ComponentVal::ok(Some(ComponentVal::U64(
                    guard.opts.recv_buf_size,
                )))))
            },
        )?;

        inst.func(
            "[method]tcp-socket.set-receive-buffer-size",
            ComponentFuncType::new(
                vec![
                    ("self".into(), ValType::Borrow(types.tcp_socket)),
                    ("value".into(), ValType::U64),
                ],
                Some(res_void_sock_err.clone()),
            ),
            move |ctx, args| {
                let handle = expect_borrow_handle(args.first(), types.tcp_socket, "tcp-socket")?;
                let value = expect_u64(args.get(1), "value")?;
                if value == 0 {
                    return Ok(Some(ComponentVal::err(Some(
                        P3SocketErrorCode::InvalidArgument.to_val(),
                    ))));
                }
                let inner = ctx.with_resources(|table| {
                    Ok(Arc::clone(
                        &table.get_host_payload::<P3TcpSocket>(handle)?.inner,
                    ))
                })?;
                let mut guard = inner.lock().map_err(|_| {
                    component_err(ComponentError::resource("tcp-socket lock poisoned"))
                })?;
                if matches!(guard.state, P3TcpState::Closed) {
                    return Ok(Some(ComponentVal::err(Some(
                        P3SocketErrorCode::InvalidState.to_val(),
                    ))));
                }
                guard.opts.recv_buf_size = value;
                Ok(Some(ComponentVal::ok(None)))
            },
        )?;

        inst.func(
            "[method]tcp-socket.get-send-buffer-size",
            ComponentFuncType::new(
                vec![("self".into(), ValType::Borrow(types.tcp_socket))],
                Some(ValType::result(
                    Some(ValType::U64),
                    Some(sock_err_ty.clone()),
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
                if matches!(guard.state, P3TcpState::Closed) {
                    return Ok(Some(ComponentVal::err(Some(
                        P3SocketErrorCode::InvalidState.to_val(),
                    ))));
                }
                Ok(Some(ComponentVal::ok(Some(ComponentVal::U64(
                    guard.opts.send_buf_size,
                )))))
            },
        )?;

        inst.func(
            "[method]tcp-socket.set-send-buffer-size",
            ComponentFuncType::new(
                vec![
                    ("self".into(), ValType::Borrow(types.tcp_socket)),
                    ("value".into(), ValType::U64),
                ],
                Some(res_void_sock_err.clone()),
            ),
            move |ctx, args| {
                let handle = expect_borrow_handle(args.first(), types.tcp_socket, "tcp-socket")?;
                let value = expect_u64(args.get(1), "value")?;
                if value == 0 {
                    return Ok(Some(ComponentVal::err(Some(
                        P3SocketErrorCode::InvalidArgument.to_val(),
                    ))));
                }
                let inner = ctx.with_resources(|table| {
                    Ok(Arc::clone(
                        &table.get_host_payload::<P3TcpSocket>(handle)?.inner,
                    ))
                })?;
                let mut guard = inner.lock().map_err(|_| {
                    component_err(ComponentError::resource("tcp-socket lock poisoned"))
                })?;
                if matches!(guard.state, P3TcpState::Closed) {
                    return Ok(Some(ComponentVal::err(Some(
                        P3SocketErrorCode::InvalidState.to_val(),
                    ))));
                }
                guard.opts.send_buf_size = value;
                Ok(Some(ComponentVal::ok(None)))
            },
        )?;

        // --- `udp-socket` ---

        let q = quota;
        inst.func(
            "[static]udp-socket.create",
            ComponentFuncType::new(
                vec![("address-family".into(), ip_address_family_type())],
                Some(ValType::result(
                    Some(ValType::Own(types.udp_socket)),
                    Some(sock_err_ty.clone()),
                )),
            ),
            move |ctx, args| {
                let family = P3IpAddressFamily::from_val(args.first())?;
                let slot = match q.try_acquire() {
                    Ok(s) => s,
                    Err(_) => {
                        return Ok(Some(ComponentVal::err(Some(
                            P3SocketErrorCode::OutOfMemory.to_val(),
                        ))));
                    }
                };
                let sock = P3UdpSocket {
                    inner: Arc::new(Mutex::new(P3UdpSocketInner {
                        family,
                        state: P3UdpState::Unbound,
                        unicast_hop_limit: 64,
                        recv_buf_size: 65_536,
                        send_buf_size: 65_536,
                        _slot: slot,
                    })),
                };
                let handle =
                    ctx.with_resources(|table| table.new_host_own(types.udp_socket, sock))?;
                Ok(Some(ComponentVal::ok(Some(ComponentVal::Own(handle)))))
            },
        )?;

        let pol = policy.clone();
        inst.func(
            "[method]udp-socket.bind",
            ComponentFuncType::new(
                vec![
                    ("self".into(), ValType::Borrow(types.udp_socket)),
                    ("local-address".into(), sock_addr_ty.clone()),
                ],
                Some(res_void_sock_err.clone()),
            ),
            move |ctx, args| {
                let handle = expect_borrow_handle(args.first(), types.udp_socket, "udp-socket")?;
                let addr = val_to_socket_addr(args.get(1))?;
                let inner = ctx.with_resources(|table| {
                    Ok(Arc::clone(
                        &table.get_host_payload::<P3UdpSocket>(handle)?.inner,
                    ))
                })?;
                let mut guard = inner.lock().map_err(|_| {
                    component_err(ComponentError::resource("udp-socket lock poisoned"))
                })?;
                if !matches!(guard.state, P3UdpState::Unbound) {
                    return Ok(Some(ComponentVal::err(Some(
                        P3SocketErrorCode::InvalidState.to_val(),
                    ))));
                }
                if !guard.family.matches_addr(addr) {
                    return Ok(Some(ComponentVal::err(Some(
                        P3SocketErrorCode::InvalidArgument.to_val(),
                    ))));
                }
                if !pol.permits_socket_addr(addr) {
                    return Ok(Some(ComponentVal::err(Some(
                        P3SocketErrorCode::AccessDenied.to_val(),
                    ))));
                }
                let sock = match UdpSocket::bind(addr) {
                    Ok(s) => s,
                    Err(e) => {
                        return Ok(Some(ComponentVal::err(Some(
                            io_err_to_p3_socket_error(&e).to_val(),
                        ))));
                    }
                };
                if let Err(e) = sock.set_nonblocking(true) {
                    return Ok(Some(ComponentVal::err(Some(
                        io_err_to_p3_socket_error(&e).to_val(),
                    ))));
                }
                let _ = sock.set_ttl(u32::from(guard.unicast_hop_limit));
                guard.state = P3UdpState::Bound {
                    socket: Arc::new(sock),
                    remote: None,
                };
                Ok(Some(ComponentVal::ok(None)))
            },
        )?;

        let pol = policy.clone();
        inst.func(
            "[method]udp-socket.connect",
            ComponentFuncType::new(
                vec![
                    ("self".into(), ValType::Borrow(types.udp_socket)),
                    ("remote-address".into(), sock_addr_ty.clone()),
                ],
                Some(res_void_sock_err.clone()),
            ),
            move |ctx, args| {
                let handle = expect_borrow_handle(args.first(), types.udp_socket, "udp-socket")?;
                let addr = val_to_socket_addr(args.get(1))?;
                let inner = ctx.with_resources(|table| {
                    Ok(Arc::clone(
                        &table.get_host_payload::<P3UdpSocket>(handle)?.inner,
                    ))
                })?;
                let mut guard = inner.lock().map_err(|_| {
                    component_err(ComponentError::resource("udp-socket lock poisoned"))
                })?;
                if !guard.family.matches_addr(addr)
                    || addr.port() == 0
                    || addr.ip().is_unspecified()
                {
                    return Ok(Some(ComponentVal::err(Some(
                        P3SocketErrorCode::InvalidArgument.to_val(),
                    ))));
                }
                if !pol.permits_socket_addr(addr) {
                    return Ok(Some(ComponentVal::err(Some(
                        P3SocketErrorCode::AccessDenied.to_val(),
                    ))));
                }
                if matches!(guard.state, P3UdpState::Unbound) {
                    let bind_addr = match implicit_bind_addr_for_policy(guard.family, &pol) {
                        Ok(a) => a,
                        Err(code) => return Ok(Some(ComponentVal::err(Some(code.to_val())))),
                    };
                    let sock = match UdpSocket::bind(bind_addr) {
                        Ok(s) => s,
                        Err(e) => {
                            return Ok(Some(ComponentVal::err(Some(
                                io_err_to_p3_socket_error(&e).to_val(),
                            ))));
                        }
                    };
                    if let Err(e) = sock.set_nonblocking(true) {
                        return Ok(Some(ComponentVal::err(Some(
                            io_err_to_p3_socket_error(&e).to_val(),
                        ))));
                    }
                    let _ = sock.set_ttl(u32::from(guard.unicast_hop_limit));
                    guard.state = P3UdpState::Bound {
                        socket: Arc::new(sock),
                        remote: Some(addr),
                    };
                } else if let P3UdpState::Bound { remote, .. } = &mut guard.state {
                    *remote = Some(addr);
                }
                Ok(Some(ComponentVal::ok(None)))
            },
        )?;

        inst.func(
            "[method]udp-socket.disconnect",
            ComponentFuncType::new(
                vec![("self".into(), ValType::Borrow(types.udp_socket))],
                Some(res_void_sock_err.clone()),
            ),
            move |ctx, args| {
                let handle = expect_borrow_handle(args.first(), types.udp_socket, "udp-socket")?;
                let inner = ctx.with_resources(|table| {
                    Ok(Arc::clone(
                        &table.get_host_payload::<P3UdpSocket>(handle)?.inner,
                    ))
                })?;
                let mut guard = inner.lock().map_err(|_| {
                    component_err(ComponentError::resource("udp-socket lock poisoned"))
                })?;
                match &mut guard.state {
                    P3UdpState::Bound { remote, .. } if remote.is_some() => {
                        *remote = None;
                        Ok(Some(ComponentVal::ok(None)))
                    }
                    _ => Ok(Some(ComponentVal::err(Some(
                        P3SocketErrorCode::InvalidState.to_val(),
                    )))),
                }
            },
        )?;

        let pol = policy.clone();
        inst.func_async(
            "[method]udp-socket.send",
            ComponentFuncType::new_async(
                vec![
                    ("self".into(), ValType::Borrow(types.udp_socket)),
                    ("data".into(), ValType::list(ValType::U8)),
                    (
                        "remote-address".into(),
                        ValType::option(sock_addr_ty.clone()),
                    ),
                ],
                Some(res_void_sock_err.clone()),
            ),
            move |ctx, args| {
                let pol = pol.clone();
                Box::pin(async move {
                    let handle =
                        expect_borrow_handle(args.first(), types.udp_socket, "udp-socket")?;
                    let data = args
                        .get(1)
                        .ok_or_else(|| component_err(ComponentError::canon("missing udp data")))?
                        .as_bytes()
                        .map_err(component_err)?;
                    let explicit_remote = match args.get(2) {
                        Some(ComponentVal::Option(None)) => None,
                        Some(ComponentVal::Option(Some(inner))) => {
                            Some(val_to_socket_addr(Some(inner.as_ref()))?)
                        }
                        _ => {
                            return Err(component_err(ComponentError::canon(
                                "expected option<ip-socket-address>",
                            )));
                        }
                    };
                    if data.len() > MAX_UDP_DATAGRAM_BYTES {
                        return Ok((
                            ctx,
                            Some(ComponentVal::err(Some(
                                P3SocketErrorCode::DatagramTooLarge.to_val(),
                            ))),
                        ));
                    }
                    let inner = ctx.with_resources(|table| {
                        Ok(Arc::clone(
                            &table.get_host_payload::<P3UdpSocket>(handle)?.inner,
                        ))
                    })?;
                    let (socket, target) = {
                        let mut guard = inner.lock().map_err(|_| {
                            component_err(ComponentError::resource("udp-socket lock poisoned"))
                        })?;
                        let connected_remote = match &guard.state {
                            P3UdpState::Bound { remote, .. } => *remote,
                            P3UdpState::Unbound => None,
                        };
                        let target = match (connected_remote, explicit_remote) {
                            (Some(c), None) => c,
                            (Some(c), Some(r)) if c == r => c,
                            (Some(_), Some(_)) => {
                                return Ok((
                                    ctx,
                                    Some(ComponentVal::err(Some(
                                        P3SocketErrorCode::InvalidArgument.to_val(),
                                    ))),
                                ));
                            }
                            (None, Some(r)) => r,
                            (None, None) => {
                                return Ok((
                                    ctx,
                                    Some(ComponentVal::err(Some(
                                        P3SocketErrorCode::InvalidArgument.to_val(),
                                    ))),
                                ));
                            }
                        };
                        if !guard.family.matches_addr(target)
                            || target.port() == 0
                            || target.ip().is_unspecified()
                        {
                            return Ok((
                                ctx,
                                Some(ComponentVal::err(Some(
                                    P3SocketErrorCode::InvalidArgument.to_val(),
                                ))),
                            ));
                        }
                        if !pol.permits_socket_addr(target) {
                            return Ok((
                                ctx,
                                Some(ComponentVal::err(Some(
                                    P3SocketErrorCode::AccessDenied.to_val(),
                                ))),
                            ));
                        }
                        if matches!(guard.state, P3UdpState::Unbound) {
                            let bind_addr = match implicit_bind_addr_for_policy(guard.family, &pol)
                            {
                                Ok(a) => a,
                                Err(code) => {
                                    return Ok((ctx, Some(ComponentVal::err(Some(code.to_val())))));
                                }
                            };
                            let sock = match UdpSocket::bind(bind_addr) {
                                Ok(s) => s,
                                Err(e) => {
                                    return Ok((
                                        ctx,
                                        Some(ComponentVal::err(Some(
                                            io_err_to_p3_socket_error(&e).to_val(),
                                        ))),
                                    ));
                                }
                            };
                            if let Err(e) = sock.set_nonblocking(true) {
                                return Ok((
                                    ctx,
                                    Some(ComponentVal::err(Some(
                                        io_err_to_p3_socket_error(&e).to_val(),
                                    ))),
                                ));
                            }
                            let _ = sock.set_ttl(u32::from(guard.unicast_hop_limit));
                            guard.state = P3UdpState::Bound {
                                socket: Arc::new(sock),
                                remote: None,
                            };
                        }
                        let P3UdpState::Bound { socket, .. } = &guard.state else {
                            unreachable!();
                        };
                        (Arc::clone(socket), target)
                    };
                    let deadline = Some(Instant::now() + io_timeout);
                    let out = match AsyncUdpSendFuture::new(&socket, &data, Some(target), deadline)
                        .await
                    {
                        Ok(()) => ComponentVal::ok(None),
                        Err(code) => ComponentVal::err(Some(code.to_val())),
                    };
                    Ok((ctx, Some(out)))
                })
            },
        )?;

        inst.func_async(
            "[method]udp-socket.receive",
            ComponentFuncType::new_async(
                vec![("self".into(), ValType::Borrow(types.udp_socket))],
                Some(ValType::result(
                    Some(ValType::Tuple(vec![
                        ValType::list(ValType::U8),
                        sock_addr_ty.clone(),
                    ])),
                    Some(sock_err_ty.clone()),
                )),
            ),
            move |ctx, args| {
                Box::pin(async move {
                    let handle =
                        expect_borrow_handle(args.first(), types.udp_socket, "udp-socket")?;
                    let inner = ctx.with_resources(|table| {
                        Ok(Arc::clone(
                            &table.get_host_payload::<P3UdpSocket>(handle)?.inner,
                        ))
                    })?;
                    let (socket, connected_remote) = {
                        let guard = inner.lock().map_err(|_| {
                            component_err(ComponentError::resource("udp-socket lock poisoned"))
                        })?;
                        match &guard.state {
                            P3UdpState::Bound { socket, remote } => (Arc::clone(socket), *remote),
                            P3UdpState::Unbound => {
                                return Ok((
                                    ctx,
                                    Some(ComponentVal::err(Some(
                                        P3SocketErrorCode::InvalidState.to_val(),
                                    ))),
                                ));
                            }
                        }
                    };
                    let deadline = Some(Instant::now() + io_timeout);
                    loop {
                        match AsyncUdpRecvFuture::new(&socket, None, deadline).await {
                            Ok((bytes, peer)) => {
                                if let Some(expected) = connected_remote
                                    && peer != expected
                                {
                                    continue;
                                }
                                return Ok((
                                    ctx,
                                    Some(ComponentVal::ok(Some(ComponentVal::Tuple(vec![
                                        ComponentVal::bytes(&bytes),
                                        socket_addr_to_val(peer),
                                    ])))),
                                ));
                            }
                            Err(code) => {
                                return Ok((ctx, Some(ComponentVal::err(Some(code.to_val())))));
                            }
                        }
                    }
                })
            },
        )?;

        inst.func(
            "[method]udp-socket.get-local-address",
            ComponentFuncType::new(
                vec![("self".into(), ValType::Borrow(types.udp_socket))],
                Some(ValType::result(
                    Some(sock_addr_ty.clone()),
                    Some(sock_err_ty.clone()),
                )),
            ),
            move |ctx, args| {
                let handle = expect_borrow_handle(args.first(), types.udp_socket, "udp-socket")?;
                let inner = ctx.with_resources(|table| {
                    Ok(Arc::clone(
                        &table.get_host_payload::<P3UdpSocket>(handle)?.inner,
                    ))
                })?;
                let guard = inner.lock().map_err(|_| {
                    component_err(ComponentError::resource("udp-socket lock poisoned"))
                })?;
                let res = match &guard.state {
                    P3UdpState::Bound { socket, .. } => socket
                        .local_addr()
                        .map_err(|e| io_err_to_p3_socket_error(&e)),
                    P3UdpState::Unbound => Err(P3SocketErrorCode::InvalidState),
                };
                Ok(Some(match res {
                    Ok(a) => ComponentVal::ok(Some(socket_addr_to_val(a))),
                    Err(c) => ComponentVal::err(Some(c.to_val())),
                }))
            },
        )?;

        inst.func(
            "[method]udp-socket.get-remote-address",
            ComponentFuncType::new(
                vec![("self".into(), ValType::Borrow(types.udp_socket))],
                Some(ValType::result(
                    Some(sock_addr_ty),
                    Some(sock_err_ty.clone()),
                )),
            ),
            move |ctx, args| {
                let handle = expect_borrow_handle(args.first(), types.udp_socket, "udp-socket")?;
                let inner = ctx.with_resources(|table| {
                    Ok(Arc::clone(
                        &table.get_host_payload::<P3UdpSocket>(handle)?.inner,
                    ))
                })?;
                let guard = inner.lock().map_err(|_| {
                    component_err(ComponentError::resource("udp-socket lock poisoned"))
                })?;
                let res = match &guard.state {
                    P3UdpState::Bound {
                        remote: Some(a), ..
                    } => Ok(*a),
                    _ => Err(P3SocketErrorCode::InvalidState),
                };
                Ok(Some(match res {
                    Ok(a) => ComponentVal::ok(Some(socket_addr_to_val(a))),
                    Err(c) => ComponentVal::err(Some(c.to_val())),
                }))
            },
        )?;

        inst.func(
            "[method]udp-socket.get-address-family",
            ComponentFuncType::new(
                vec![("self".into(), ValType::Borrow(types.udp_socket))],
                Some(ip_address_family_type()),
            ),
            move |ctx, args| {
                let handle = expect_borrow_handle(args.first(), types.udp_socket, "udp-socket")?;
                let inner = ctx.with_resources(|table| {
                    Ok(Arc::clone(
                        &table.get_host_payload::<P3UdpSocket>(handle)?.inner,
                    ))
                })?;
                let guard = inner.lock().map_err(|_| {
                    component_err(ComponentError::resource("udp-socket lock poisoned"))
                })?;
                Ok(Some(guard.family.to_val()))
            },
        )?;

        inst.func(
            "[method]udp-socket.get-unicast-hop-limit",
            ComponentFuncType::new(
                vec![("self".into(), ValType::Borrow(types.udp_socket))],
                Some(ValType::result(
                    Some(ValType::U8),
                    Some(sock_err_ty.clone()),
                )),
            ),
            move |ctx, args| {
                let handle = expect_borrow_handle(args.first(), types.udp_socket, "udp-socket")?;
                let inner = ctx.with_resources(|table| {
                    Ok(Arc::clone(
                        &table.get_host_payload::<P3UdpSocket>(handle)?.inner,
                    ))
                })?;
                let guard = inner.lock().map_err(|_| {
                    component_err(ComponentError::resource("udp-socket lock poisoned"))
                })?;
                let live_ttl = match &guard.state {
                    P3UdpState::Bound { socket, .. } => {
                        socket.ttl().ok().and_then(|v| u8::try_from(v).ok())
                    }
                    P3UdpState::Unbound => None,
                };
                Ok(Some(ComponentVal::ok(Some(ComponentVal::U8(
                    live_ttl.unwrap_or(guard.unicast_hop_limit),
                )))))
            },
        )?;

        inst.func(
            "[method]udp-socket.set-unicast-hop-limit",
            ComponentFuncType::new(
                vec![
                    ("self".into(), ValType::Borrow(types.udp_socket)),
                    ("value".into(), ValType::U8),
                ],
                Some(res_void_sock_err.clone()),
            ),
            move |ctx, args| {
                let handle = expect_borrow_handle(args.first(), types.udp_socket, "udp-socket")?;
                let value = expect_u8(args.get(1), "value")?;
                if value == 0 {
                    return Ok(Some(ComponentVal::err(Some(
                        P3SocketErrorCode::InvalidArgument.to_val(),
                    ))));
                }
                let inner = ctx.with_resources(|table| {
                    Ok(Arc::clone(
                        &table.get_host_payload::<P3UdpSocket>(handle)?.inner,
                    ))
                })?;
                let mut guard = inner.lock().map_err(|_| {
                    component_err(ComponentError::resource("udp-socket lock poisoned"))
                })?;
                if let P3UdpState::Bound { socket, .. } = &guard.state
                    && let Err(e) = socket.set_ttl(u32::from(value))
                {
                    return Ok(Some(ComponentVal::err(Some(
                        io_err_to_p3_socket_error(&e).to_val(),
                    ))));
                }
                guard.unicast_hop_limit = value;
                Ok(Some(ComponentVal::ok(None)))
            },
        )?;

        inst.func(
            "[method]udp-socket.get-receive-buffer-size",
            ComponentFuncType::new(
                vec![("self".into(), ValType::Borrow(types.udp_socket))],
                Some(ValType::result(
                    Some(ValType::U64),
                    Some(sock_err_ty.clone()),
                )),
            ),
            move |ctx, args| {
                let handle = expect_borrow_handle(args.first(), types.udp_socket, "udp-socket")?;
                let inner = ctx.with_resources(|table| {
                    Ok(Arc::clone(
                        &table.get_host_payload::<P3UdpSocket>(handle)?.inner,
                    ))
                })?;
                let guard = inner.lock().map_err(|_| {
                    component_err(ComponentError::resource("udp-socket lock poisoned"))
                })?;
                Ok(Some(ComponentVal::ok(Some(ComponentVal::U64(
                    guard.recv_buf_size,
                )))))
            },
        )?;

        inst.func(
            "[method]udp-socket.set-receive-buffer-size",
            ComponentFuncType::new(
                vec![
                    ("self".into(), ValType::Borrow(types.udp_socket)),
                    ("value".into(), ValType::U64),
                ],
                Some(res_void_sock_err.clone()),
            ),
            move |ctx, args| {
                let handle = expect_borrow_handle(args.first(), types.udp_socket, "udp-socket")?;
                let value = expect_u64(args.get(1), "value")?;
                if value == 0 {
                    return Ok(Some(ComponentVal::err(Some(
                        P3SocketErrorCode::InvalidArgument.to_val(),
                    ))));
                }
                let inner = ctx.with_resources(|table| {
                    Ok(Arc::clone(
                        &table.get_host_payload::<P3UdpSocket>(handle)?.inner,
                    ))
                })?;
                let mut guard = inner.lock().map_err(|_| {
                    component_err(ComponentError::resource("udp-socket lock poisoned"))
                })?;
                guard.recv_buf_size = value;
                Ok(Some(ComponentVal::ok(None)))
            },
        )?;

        inst.func(
            "[method]udp-socket.get-send-buffer-size",
            ComponentFuncType::new(
                vec![("self".into(), ValType::Borrow(types.udp_socket))],
                Some(ValType::result(Some(ValType::U64), Some(sock_err_ty))),
            ),
            move |ctx, args| {
                let handle = expect_borrow_handle(args.first(), types.udp_socket, "udp-socket")?;
                let inner = ctx.with_resources(|table| {
                    Ok(Arc::clone(
                        &table.get_host_payload::<P3UdpSocket>(handle)?.inner,
                    ))
                })?;
                let guard = inner.lock().map_err(|_| {
                    component_err(ComponentError::resource("udp-socket lock poisoned"))
                })?;
                Ok(Some(ComponentVal::ok(Some(ComponentVal::U64(
                    guard.send_buf_size,
                )))))
            },
        )?;

        inst.func(
            "[method]udp-socket.set-send-buffer-size",
            ComponentFuncType::new(
                vec![
                    ("self".into(), ValType::Borrow(types.udp_socket)),
                    ("value".into(), ValType::U64),
                ],
                Some(res_void_sock_err),
            ),
            move |ctx, args| {
                let handle = expect_borrow_handle(args.first(), types.udp_socket, "udp-socket")?;
                let value = expect_u64(args.get(1), "value")?;
                if value == 0 {
                    return Ok(Some(ComponentVal::err(Some(
                        P3SocketErrorCode::InvalidArgument.to_val(),
                    ))));
                }
                let inner = ctx.with_resources(|table| {
                    Ok(Arc::clone(
                        &table.get_host_payload::<P3UdpSocket>(handle)?.inner,
                    ))
                })?;
                let mut guard = inner.lock().map_err(|_| {
                    component_err(ComponentError::resource("udp-socket lock poisoned"))
                })?;
                guard.send_buf_size = value;
                Ok(Some(ComponentVal::ok(None)))
            },
        )?;
    }

    // `wasi:sockets/ip-name-lookup@0.3.0::resolve-addresses`
    {
        let inst = linker.instance(WASI_P3_SOCKETS_IP_NAME_LOOKUP);
        inst.ty("error-code", ComponentType::Val(dns_err_ty.clone()))
            .ty("ip-address", ComponentType::Val(ip_address_type()));

        let pol = policy;
        inst.func_async(
            "resolve-addresses",
            ComponentFuncType::new_async(
                vec![("name".into(), ValType::String)],
                Some(ValType::result(
                    Some(ValType::list(ip_address_type())),
                    Some(dns_err_ty),
                )),
            ),
            move |ctx, args| {
                let pol = pol.clone();
                Box::pin(async move {
                    let name = expect_string(args.first(), "name")?.to_owned();
                    if name.is_empty() || name.contains('\0') || name.contains('/') {
                        return Ok((
                            ctx,
                            Some(ComponentVal::err(Some(
                                P3DnsErrorCode::InvalidArgument.to_val(),
                            ))),
                        ));
                    }
                    if !pol.permits_hostname(&name) {
                        return Ok((
                            ctx,
                            Some(ComponentVal::err(Some(
                                P3DnsErrorCode::AccessDenied.to_val(),
                            ))),
                        ));
                    }
                    let trimmed = name
                        .strip_prefix('[')
                        .and_then(|s| s.strip_suffix(']'))
                        .unwrap_or(name.as_str());
                    if let Ok(ip) = trimmed.parse::<IpAddr>() {
                        if matches!(ip, IpAddr::V6(v6) if v6.to_ipv4_mapped().is_some()) {
                            return Ok((
                                ctx,
                                Some(ComponentVal::err(Some(
                                    P3DnsErrorCode::InvalidArgument.to_val(),
                                ))),
                            ));
                        }
                        if !policy_permits_ip_any_port(&pol, ip, Some(&name)) {
                            return Ok((
                                ctx,
                                Some(ComponentVal::err(Some(
                                    P3DnsErrorCode::AccessDenied.to_val(),
                                ))),
                            ));
                        }
                        return Ok((
                            ctx,
                            Some(ComponentVal::ok(Some(ComponentVal::List(vec![
                                ip_addr_to_val(ip),
                            ])))),
                        ));
                    }
                    let outcome = AsyncResolveFuture::start(name, pol, None).await;
                    let val = match outcome {
                        Ok(ips) => ComponentVal::ok(Some(ComponentVal::List(
                            ips.into_iter().map(ip_addr_to_val).collect(),
                        ))),
                        Err(code) => ComponentVal::err(Some(code.to_val())),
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
    let h1_pool = HttpConnectionPool::new();
    #[cfg(feature = "tls")]
    let h2_pool = H2ClientPool::new(H2Config::default());
    let http_err_ty = http_error_code_type();
    let header_err_ty = http_header_error_type();
    let req_opts_err_ty = http_request_options_error_type();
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
            .ty(
                "request-options-error",
                ComponentType::Val(req_opts_err_ty.clone()),
            )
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
            "[method]fields.copy-all",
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
            "[method]request-options.clone",
            ComponentFuncType::new(
                vec![("self".into(), ValType::Borrow(types.http_request_options))],
                Some(ValType::Own(types.http_request_options)),
            ),
            move |ctx, args| {
                let h = expect_borrow_handle(
                    args.first(),
                    types.http_request_options,
                    "request-options",
                )?;
                let cloned = ctx.with_resources(|table| {
                    let mut opts = table.get_host_payload::<P3HttpRequestOptions>(h)?.clone();
                    opts.immutable = false;
                    table.new_host_own(types.http_request_options, opts)
                })?;
                Ok(Some(ComponentVal::Own(cloned)))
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
                Some(ValType::result(None, Some(req_opts_err_ty.clone()))),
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
                let out = ctx.with_resources(|table| {
                    let opts = table.get_host_payload_mut::<P3HttpRequestOptions>(h)?;
                    if opts.immutable {
                        return Ok(ComponentVal::err(Some(request_options_err_immutable())));
                    }
                    opts.connect_timeout_ns = val;
                    Ok(ComponentVal::ok(None))
                })?;
                Ok(Some(out))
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
                Some(ValType::result(None, Some(req_opts_err_ty.clone()))),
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
                let out = ctx.with_resources(|table| {
                    let opts = table.get_host_payload_mut::<P3HttpRequestOptions>(h)?;
                    if opts.immutable {
                        return Ok(ComponentVal::err(Some(request_options_err_immutable())));
                    }
                    opts.first_byte_timeout_ns = val;
                    Ok(ComponentVal::ok(None))
                })?;
                Ok(Some(out))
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
                Some(ValType::result(None, Some(req_opts_err_ty))),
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
                let out = ctx.with_resources(|table| {
                    let opts = table.get_host_payload_mut::<P3HttpRequestOptions>(h)?;
                    if opts.immutable {
                        return Ok(ComponentVal::err(Some(request_options_err_immutable())));
                    }
                    opts.between_bytes_timeout_ns = val;
                    Ok(ComponentVal::ok(None))
                })?;
                Ok(Some(out))
            },
        )?;

        // --- `request` ---
        let req_done_ty = done_fut_ty.clone();
        let req_done_val_arc = Arc::new(ValType::result(None, Some(http_err_ty.clone())));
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

                let (headers, _drop_hdrs) = ctx.with_resources(|table| {
                    let entries = std::mem::take(
                        &mut table
                            .get_host_payload_mut::<P3HttpFields>(headers_h)?
                            .entries,
                    );
                    let dtor = table.drop_handle(headers_h.type_id, headers_h.table_id)?;
                    Ok((entries, dtor))
                })?;
                drop(_drop_hdrs);
                let options = if let Some(oh) = opts_h {
                    let (mut o, _drop_opts) = ctx.with_resources(|table| {
                        let o = table.get_host_payload::<P3HttpRequestOptions>(oh)?.clone();
                        let dtor = table.drop_handle(oh.type_id, oh.table_id)?;
                        Ok((o, dtor))
                    })?;
                    drop(_drop_opts);
                    o.immutable = true;
                    Some(o)
                } else {
                    None
                };

                let (done_r, done_w) = {
                    let mut ag = async_state.lock().map_err(|_| {
                        component_err(ComponentError::resource("async state lock poisoned"))
                    })?;
                    alloc_completion_future_arc(&mut ag, Arc::clone(&req_done_val_arc))?
                };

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

        inst.func(
            "[method]request.get-options",
            ComponentFuncType::new(
                vec![("self".into(), ValType::Borrow(types.http_request))],
                Some(ValType::option(ValType::Own(types.http_request_options))),
            ),
            move |ctx, args| {
                let h = expect_borrow_handle(args.first(), types.http_request, "request")?;
                let opt_h = ctx.with_resources(|table| {
                    let Some(mut opts) =
                        table.get_host_payload::<P3HttpRequest>(h)?.options.clone()
                    else {
                        return Ok(None);
                    };
                    opts.immutable = true;
                    table
                        .new_host_own(types.http_request_options, opts)
                        .map(Some)
                })?;
                Ok(Some(match opt_h {
                    Some(oh) => ComponentVal::some(ComponentVal::Own(oh)),
                    None => ComponentVal::none(),
                }))
            },
        )?;

        // `[static]request.consume-body`
        // Forwards the consumer's `res` future outcome directly to the producer's completion future
        // and preserves the real `trailers` future independently of whether `contents` is `none`.
        let req_consume_done_ty = done_fut_ty.clone();
        let req_consume_tr_ty = trailers_fut_ty.clone();
        let req_consume_tr_val_arc = Arc::new(ValType::result(
            Some(ValType::option(ValType::Own(types.http_fields))),
            Some(http_err_ty.clone()),
        ));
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

                let ((contents, trailers, done_w), _drop_req) = ctx.with_resources(|table| {
                    let req = table.get_host_payload_mut::<P3HttpRequest>(req_h)?;
                    let pair = (req.contents.take(), req.trailers.take(), req.done_w.take());
                    let dtor = table.drop_handle(req_h.type_id, req_h.table_id)?;
                    Ok((pair, dtor))
                })?;
                drop(_drop_req);

                forward_http_consume_res(&async_state, res_fut, done_w);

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
                        let (fr, fw) = {
                            let mut ag = async_state.lock().map_err(|_| {
                                component_err(ComponentError::resource("async state lock poisoned"))
                            })?;
                            alloc_completion_future_arc(
                                &mut ag,
                                Arc::clone(&req_consume_tr_val_arc),
                            )?
                        };
                        write_future_reliably_sync(
                            &async_state,
                            fw,
                            ComponentVal::ok(Some(ComponentVal::none())),
                        );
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
        let resp_done_val_arc = Arc::new(ValType::result(None, Some(http_err_ty.clone())));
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

                let (headers, _drop_hdrs) = ctx.with_resources(|table| {
                    let entries = std::mem::take(
                        &mut table
                            .get_host_payload_mut::<P3HttpFields>(headers_h)?
                            .entries,
                    );
                    let dtor = table.drop_handle(headers_h.type_id, headers_h.table_id)?;
                    Ok((entries, dtor))
                })?;
                drop(_drop_hdrs);

                let (done_r, done_w) = {
                    let mut ag = async_state.lock().map_err(|_| {
                        component_err(ComponentError::resource("async state lock poisoned"))
                    })?;
                    alloc_completion_future_arc(&mut ag, Arc::clone(&resp_done_val_arc))?
                };

                let (resp, _shared_state) = P3HttpResponse::new(
                    P3HttpResponseState {
                        status: 200,
                        headers,
                        body_bytes: None,
                        body_stream: contents,
                        trailers_data: None,
                        trailers_future: Some(trailers),
                        done_w: Some(done_w),
                        consumed_by_guest: false,
                        dropped: false,
                        claimed_by_server: false,
                    },
                    Some(Arc::downgrade(&async_state)),
                );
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
                    let state = &table.get_host_payload::<P3HttpResponse>(h)?.state;
                    Ok(state.lock().unwrap_or_else(|e| e.into_inner()).status)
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
                    let state = &table.get_host_payload::<P3HttpResponse>(h)?.state;
                    state.lock().unwrap_or_else(|e| e.into_inner()).status = status;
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
                    let entries = table
                        .get_host_payload::<P3HttpResponse>(h)?
                        .state
                        .lock()
                        .unwrap_or_else(|e| e.into_inner())
                        .headers
                        .clone();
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
        // Forwards caller's `res` future outcome to the producer's completion future AND preserves
        // the real `trailers_future` even when a guest-created response has `contents: none`.
        let trailers_val_arc = Arc::new(ValType::result(
            Some(ValType::option(ValType::Own(types.http_fields))),
            Some(http_err_ty.clone()),
        ));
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

                let ((body_bytes, body_stream, trailers_data, trailers_future, done_w), _drop_resp) =
                    ctx.with_resources(|table| {
                        let data = {
                            let resp = table.get_host_payload::<P3HttpResponse>(resp_h)?;
                            let mut st = resp.state.lock().unwrap_or_else(|e| e.into_inner());
                            st.consumed_by_guest = true;
                            (
                                st.body_bytes.take(),
                                st.body_stream.take(),
                                st.trailers_data.take(),
                                st.trailers_future.take(),
                                st.done_w.take(),
                            )
                        };
                        let dtor = table.drop_handle(resp_h.type_id, resp_h.table_id)?;
                        Ok((data, dtor))
                    })?;
                drop(_drop_resp);

                forward_http_consume_res(&async_state, res_fut, done_w);

                // Case A: guest-constructed response (carries a real `trailers_future` and/or
                // `body_stream`, never `body_bytes`). Handle `body_stream` and `trailers_future`
                // independently so `contents: none` preserves the real `trailers_future`!
                if body_stream.is_some() || trailers_future.is_some() {
                    let sr = match body_stream {
                        Some(s) => s,
                        None => {
                            let mut ag = async_state.lock().map_err(|_| {
                                component_err(ComponentError::resource("async state lock poisoned"))
                            })?;
                            let (sr, sw) =
                                ag.stream_new(Some(ValType::U8)).map_err(component_err)?;
                            let _ = ag.stream_drop_writable(sw);
                            sr
                        }
                    };
                    let tr = match trailers_future {
                        Some(t) => t,
                        None => {
                            let (fr, fw) = {
                                let mut ag = async_state.lock().map_err(|_| {
                                    component_err(ComponentError::resource(
                                        "async state lock poisoned",
                                    ))
                                })?;
                                alloc_completion_future_arc(&mut ag, Arc::clone(&trailers_val_arc))?
                            };
                            write_future_reliably_sync(
                                &async_state,
                                fw,
                                ComponentVal::ok(Some(ComponentVal::none())),
                            );
                            fr
                        }
                    };
                    return Ok(Some(ComponentVal::Tuple(vec![
                        ComponentVal::Stream(sr),
                        ComponentVal::Future(tr),
                    ])));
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
                    (*trailers_val_arc).clone(),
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
                let h1_pool = Arc::clone(&h1_pool);
                #[cfg(feature = "tls")]
                let h2_pool = h2_pool.clone();
                Box::pin(async move {
                    let req_h = expect_own_handle(args.first(), types.http_request, "request")?;
                    let async_state = require_async_state(ctx.resources())?;

                    // Extract and remove the request resource immediately (dropping PendingDtor
                    // outside the resource table lock).
                    let (req, _drop_req) = ctx.with_resources(|table| {
                        let r = table.get_host_payload_mut::<P3HttpRequest>(req_h)?;
                        let extracted = (
                            std::mem::take(&mut r.method),
                            r.scheme.take(),
                            r.authority.take(),
                            r.path_with_query.take(),
                            std::mem::take(&mut r.headers),
                            r.contents.take(),
                            r.trailers.take(),
                            r.done_w.take(),
                            r.options.take().unwrap_or_default(),
                        );
                        let dtor = table.drop_handle(req_h.type_id, req_h.table_id)?;
                        Ok((extracted, dtor))
                    })?;
                    drop(_drop_req);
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

                    // RAII guard ensures `contents`, `trailers`, and `done_w` are ALWAYS cleaned
                    // up and resolved even on early `?` returns or async cancellation!
                    let mut send_guard = P3HttpSendGuard::new(
                        Arc::clone(&async_state),
                        contents_opt,
                        trailers_opt,
                        done_w_opt,
                    );

                    let _inflight_guard =
                        match try_acquire_inflight(&inflight, cfg.max_inflight_http_requests) {
                            Some(g) => g,
                            None => {
                                let err = HttpErrorCode::ConnectionLimitReached;
                                send_guard.resolve_done_code(Some(&err));
                                return Ok((ctx, Some(ComponentVal::err(Some(err.to_val())))));
                            }
                        };

                    let scheme = scheme_opt.unwrap_or_else(|| "http".to_owned());
                    let is_https = if scheme.eq_ignore_ascii_case("http") {
                        false
                    } else if scheme.eq_ignore_ascii_case("https") {
                        true
                    } else {
                        let err = HttpErrorCode::HttpRequestUriInvalid;
                        send_guard.resolve_done_code(Some(&err));
                        return Ok((ctx, Some(ComponentVal::err(Some(err.to_val())))));
                    };

                    let Some(authority) = authority_opt else {
                        let err = HttpErrorCode::HttpRequestUriInvalid;
                        send_guard.resolve_done_code(Some(&err));
                        return Ok((ctx, Some(ComponentVal::err(Some(err.to_val())))));
                    };
                    let default_port = if is_https { 443 } else { 80 };
                    let (host, port) = match parse_authority(&authority, default_port) {
                        Ok(hp) => hp,
                        Err(err) => {
                            send_guard.resolve_done_code(Some(&err));
                            return Ok((ctx, Some(ComponentVal::err(Some(err.to_val())))));
                        }
                    };

                    if !cfg.net_policy.permits_host_port(&host, port) {
                        let err = HttpErrorCode::HttpRequestDenied;
                        send_guard.resolve_done_code(Some(&err));
                        return Ok((ctx, Some(ComponentVal::err(Some(err.to_val())))));
                    }

                    // Drain optional request body stream cooperatively.
                    let body = if let Some(sr) = send_guard.take_contents() {
                        match read_all_bytes_from_stream_async(
                            Arc::clone(&async_state),
                            sr,
                            cfg.max_http_body_bytes,
                        )
                        .await?
                        {
                            Ok(bytes) => bytes,
                            Err(limit) => {
                                let err = HttpErrorCode::HttpRequestBodySize(Some(limit as u64));
                                send_guard.resolve_done_code(Some(&err));
                                return Ok((ctx, Some(ComponentVal::err(Some(err.to_val())))));
                            }
                        }
                    } else {
                        Vec::new()
                    };

                    // Cooperatively await trailers after the body stream closes, propagating any
                    // trailer error back to both `client.send` and the request's completion future.
                    let req_trailers: Option<Vec<(String, Vec<u8>)>> = if let Some(tf) =
                        send_guard.take_trailers()
                    {
                        match read_future_async(Arc::clone(&async_state), tf).await? {
                            Some(ComponentVal::Result(Ok(Some(inner)))) => {
                                if let ComponentVal::Option(Some(h_val)) = *inner
                                    && let ComponentVal::Own(fh) = *h_val
                                {
                                    let (entries, _drop_tr) = ctx.with_resources(|table| {
                                        let entries = table
                                            .get_host_payload::<P3HttpFields>(fh)?
                                            .entries
                                            .clone();
                                        let dtor = table.drop_handle(fh.type_id, fh.table_id)?;
                                        Ok((entries, dtor))
                                    })?;
                                    drop(_drop_tr);
                                    Some(entries)
                                } else {
                                    None
                                }
                            }
                            Some(ComponentVal::Result(Err(Some(err_val)))) => {
                                let err_inner = *err_val;
                                send_guard.resolve_done(ComponentVal::err(Some(err_inner.clone())));
                                return Ok((ctx, Some(ComponentVal::err(Some(err_inner)))));
                            }
                            _ => None,
                        }
                    } else {
                        None
                    };

                    // Resolve host addresses asynchronously using the ACTUAL destination port and
                    // re-verify against WasiNetPolicy (DNS rebinding defense).
                    let resolved_ips: Vec<IpAddr> = if let Ok(ip) = host.parse::<IpAddr>() {
                        if !cfg
                            .net_policy
                            .permits_socket_addr(SocketAddr::new(ip, port))
                        {
                            let err = HttpErrorCode::DestinationIpProhibited;
                            send_guard.resolve_done_code(Some(&err));
                            return Ok((ctx, Some(ComponentVal::err(Some(err.to_val())))));
                        }
                        vec![ip]
                    } else {
                        match AsyncResolveFuture::start(
                            host.clone(),
                            cfg.net_policy.clone(),
                            Some(port),
                        )
                        .await
                        {
                            Ok(ips) => {
                                let allowed: Vec<IpAddr> = ips
                                    .into_iter()
                                    .filter(|&ip| {
                                        policy_permits_resolved_ip_port(
                                            &cfg.net_policy,
                                            ip,
                                            &host,
                                            port,
                                        )
                                    })
                                    .collect();
                                if allowed.is_empty() {
                                    let err = HttpErrorCode::DestinationIpProhibited;
                                    send_guard.resolve_done_code(Some(&err));
                                    return Ok((ctx, Some(ComponentVal::err(Some(err.to_val())))));
                                }
                                allowed
                            }
                            Err(_) => {
                                let err = HttpErrorCode::DestinationNotFound;
                                send_guard.resolve_done_code(Some(&err));
                                return Ok((ctx, Some(ComponentVal::err(Some(err.to_val())))));
                            }
                        }
                    };
                    let addrs: Vec<SocketAddr> = resolved_ips
                        .into_iter()
                        .map(|ip| SocketAddr::new(ip, port))
                        .collect();

                    #[cfg(feature = "tls")]
                    let orig_headers = headers.clone();
                    let (req_has_close, _) = connection_header_tokens(&headers);
                    let allow_keep_alive = !req_has_close;
                    if is_https
                        && !headers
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
                            send_guard.resolve_done_code(Some(&err));
                            return Ok((ctx, Some(ComponentVal::err(Some(err.to_val())))));
                        }
                    };

                    // Track connect, write, first-byte, and between-bytes timeouts independently.
                    let connect_timeout = req_opts
                        .connect_timeout_ns
                        .map(Duration::from_nanos)
                        .unwrap_or(cfg.connect_timeout)
                        .min(cfg.connect_timeout);
                    let write_timeout = cfg.io_timeout;
                    let first_byte_timeout = req_opts
                        .first_byte_timeout_ns
                        .map(Duration::from_nanos)
                        .unwrap_or(cfg.io_timeout)
                        .min(cfg.io_timeout);
                    let between_bytes_timeout = req_opts
                        .between_bytes_timeout_ns
                        .map(Duration::from_nanos)
                        .unwrap_or(cfg.io_timeout)
                        .min(cfg.io_timeout);
                    let is_head = method == "HEAD";

                    let outcome = if is_https {
                        #[cfg(feature = "tls")]
                        {
                            execute_https_h2_or_http1_async(
                                &h2_pool,
                                host,
                                port,
                                addrs,
                                &method,
                                &authority,
                                &target,
                                &orig_headers,
                                &body,
                                req_trailers.as_deref(),
                                wire_req,
                                connect_timeout,
                                write_timeout,
                                first_byte_timeout,
                                between_bytes_timeout,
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
                            &h1_pool,
                            &host,
                            port,
                            allow_keep_alive,
                            addrs,
                            wire_req,
                            is_head,
                            connect_timeout,
                            write_timeout,
                            first_byte_timeout,
                            between_bytes_timeout,
                            cfg.max_http_headers,
                            cfg.max_http_header_bytes,
                            cfg.max_http_body_bytes,
                        )
                        .await
                    };

                    match outcome {
                        Ok((resp, resp_trailers)) => {
                            send_guard.resolve_done_code(None);
                            let (p3_resp, _shared_state) = P3HttpResponse::new(
                                P3HttpResponseState {
                                    status: resp.status,
                                    headers: resp.headers,
                                    body_bytes: Some(resp.body),
                                    body_stream: None,
                                    trailers_data: resp_trailers,
                                    trailers_future: None,
                                    done_w: None,
                                    consumed_by_guest: false,
                                    dropped: false,
                                    claimed_by_server: false,
                                },
                                Some(Arc::downgrade(&async_state)),
                            );
                            let resp_h = ctx.with_resources(|table| {
                                table.new_host_own(types.http_response, p3_resp)
                            })?;
                            Ok((ctx, Some(ComponentVal::ok(Some(ComponentVal::Own(resp_h))))))
                        }
                        Err(err) => {
                            send_guard.resolve_done_code(Some(&err));
                            Ok((ctx, Some(ComponentVal::err(Some(err.to_val())))))
                        }
                    }
                })
            },
        )?;
    }

    Ok(())
}

// -----------------------------------------------------------------------------
// 7. WASI Preview 3 (`0.3.0`) HTTP Server (`wasi:http/handler@0.3.0`)
// -----------------------------------------------------------------------------

type P3HeaderList = Vec<(String, Vec<u8>)>;
type P3DrainedResponse = (Vec<u8>, Option<P3HeaderList>);
type P3GuestCallFuture<'a> = Pin<Box<dyn Future<Output = Result<Option<ComponentVal>>> + 'a>>;

/// Validates request/response header count, byte size, and RFC 9110 syntax against `WasiP2Config`
/// limits and normalizes header names to lowercase.
fn validate_p3_headers(
    mut headers: Vec<(String, Vec<u8>)>,
    max_headers: usize,
    max_header_bytes: usize,
) -> std::result::Result<P3HeaderList, &'static str> {
    if headers.len() > max_headers {
        return Err("HTTP header count exceeded max_http_headers");
    }
    let mut total_bytes = 0usize;
    for (k, v) in &mut headers {
        if !is_valid_http_header_name(k) || !is_valid_http_header_value(v) {
            return Err("invalid HTTP header name or value");
        }
        total_bytes = total_bytes
            .saturating_add(k.len())
            .saturating_add(v.len())
            .saturating_add(4);
        if total_bytes > max_header_bytes {
            return Err("HTTP header block exceeded max_http_header_bytes");
        }
        k.make_ascii_lowercase();
    }
    Ok(headers)
}

/// Resolves the component's exported `wasi:http/handler@0.3.0::handle` (or SemVer-compatible
/// `0.3.*`) async function, validates its async lift and nominal `request`/`response`/`error-code`
/// signature, and resolves its associated `fields` resource type ID.
#[allow(clippy::type_complexity)]
fn resolve_p3_http_handler_func<T>(
    instance: &NativeComponentInstance<T>,
    explicit_types: Option<WasiP3Types>,
) -> Result<(
    NativeComponentFunc<T>,
    ResourceTypeId,
    ResourceTypeId,
    Option<ResourceTypeId>,
)> {
    let iface = instance.get_instance(WASI_P3_HTTP_HANDLER)?;
    let handle_fn = iface.get_func("handle").ok_or_else(|| {
        component_err(ComponentError::link(format!(
            "missing 'handle' function on exported interface '{WASI_P3_HTTP_HANDLER}'"
        )))
    })?;
    if !handle_fn.is_async_lift() {
        return Err(component_err(ComponentError::link(
            "wasi:http/handler@0.3.0::handle must be lifted with CanonOpt::Async",
        )));
    }
    let ty = handle_fn.ty();
    if ty.params.len() != 1 {
        return Err(component_err(ComponentError::link(
            "wasi:http/handler@0.3.0::handle must take 1 parameter",
        )));
    }
    let ValType::Own(req_ty) = ty.params[0].1 else {
        return Err(component_err(ComponentError::link(
            "wasi:http/handler@0.3.0::handle param 0 must be own<request>",
        )));
    };
    let (resp_ty, err_ty) = match ty.result.as_ref() {
        Some(ValType::Result {
            ok: Some(ok_ty),
            err: Some(err_ty),
        }) => match ok_ty.as_ref() {
            ValType::Own(id) => (*id, err_ty.as_ref()),
            _ => {
                return Err(component_err(ComponentError::link(
                    "wasi:http/handler@0.3.0::handle ok result must be own<response>",
                )));
            }
        },
        _ => {
            return Err(component_err(ComponentError::link(
                "wasi:http/handler@0.3.0::handle must return result<own<response>, error-code>",
            )));
        }
    };
    if err_ty != http_error_code_type_ref() {
        return Err(component_err(ComponentError::link(
            "wasi:http/handler@0.3.0::handle error result must match wasi:http/types@0.3.0::error-code",
        )));
    }
    let resolved_types = explicit_types.or_else(|| lookup_registered_p3_types(req_ty));
    if let Some(expected) = resolved_types
        && (req_ty != expected.http_request || resp_ty != expected.http_response)
    {
        return Err(component_err(ComponentError::link(
            "wasi:http/handler@0.3.0::handle resource types do not match linked wasi:http/types@0.3.0",
        )));
    }
    Ok((
        handle_fn.clone(),
        req_ty,
        resp_ty,
        resolved_types.map(|t| t.http_fields),
    ))
}

fn trailers_future_val_type(fields_ty: Option<ResourceTypeId>) -> Arc<ValType> {
    static CACHE: OnceLock<
        Mutex<std::collections::BTreeMap<Option<ResourceTypeId>, Arc<ValType>>>,
    > = OnceLock::new();
    let cache = CACHE.get_or_init(|| Mutex::new(std::collections::BTreeMap::new()));
    if let Ok(guard) = cache.lock()
        && let Some(cached) = guard.get(&fields_ty)
    {
        return Arc::clone(cached);
    }
    let inner = match fields_ty {
        Some(ty) => ValType::option(ValType::Own(ty)),
        None => ValType::option(ValType::U32),
    };
    let val = Arc::new(ValType::result(
        Some(inner),
        Some(http_error_code_type_ref().clone()),
    ));
    if let Ok(mut guard) = cache.lock()
        && guard.len() < 64
    {
        guard.insert(fields_ty, Arc::clone(&val));
    }
    val
}

enum P3IncomingFeedStep {
    Progress,
    Backpressured,
    Idle,
    Done,
}

/// Non-blocking, zero-thread feeder pumping incoming HTTP request body chunks and trailers into
/// a WASI `0.3.0` guest's `stream<u8>` (`contents`) and `future<result<option<fields>, error-code>>`
/// (`trailers`).
struct P3IncomingBodyFeeder {
    async_state: Arc<Mutex<AsyncStateTable>>,
    resources: Arc<Mutex<ResourceTable>>,
    fields_ty: Option<ResourceTypeId>,
    max_headers: usize,
    max_header_bytes: usize,
    req_body_w: Option<u32>,
    req_tr_w: Option<u32>,
    pending_bytes: VecDeque<u8>,
    write_ws: Option<u32>,
    ws_joined: bool,
    pending_stream_write: bool,
    ws_waker_tok: Option<u64>,
    buf_waker_tok: Option<u64>,
    source_eof: bool,
    source_trailers: Option<P3HeaderList>,
    source_error: Option<HttpErrorCode>,
    prepared_trailers: Option<(ComponentVal, Option<ResourceHandle>)>,
    trailers_resolved: bool,
}

impl P3IncomingBodyFeeder {
    #[allow(clippy::too_many_arguments)]
    fn new(
        async_state: Arc<Mutex<AsyncStateTable>>,
        resources: Arc<Mutex<ResourceTable>>,
        fields_ty: Option<ResourceTypeId>,
        max_headers: usize,
        max_header_bytes: usize,
        req_body_w: Option<u32>,
        req_tr_w: Option<u32>,
        initial_bytes: Vec<u8>,
        initial_eof: bool,
        initial_trailers: Option<P3HeaderList>,
    ) -> Self {
        Self {
            async_state,
            resources,
            fields_ty,
            max_headers,
            max_header_bytes,
            req_body_w,
            req_tr_w,
            pending_bytes: initial_bytes.into(),
            write_ws: None,
            ws_joined: false,
            pending_stream_write: false,
            ws_waker_tok: None,
            buf_waker_tok: None,
            source_eof: initial_eof,
            source_trailers: initial_trailers,
            source_error: None,
            prepared_trailers: None,
            trailers_resolved: false,
        }
    }

    /// Returns `true` while the incoming HTTP transport decoder still needs to pump request body
    /// bytes — including discard mode when the guest dropped the body stream early but still
    /// holds the trailers future open.
    fn needs_source_pump(&self) -> bool {
        !self.source_eof
            && self.source_error.is_none()
            && (self.req_body_w.is_some() || self.req_tr_w.is_some())
    }

    fn is_done(&self) -> bool {
        self.req_body_w.is_none() && self.req_tr_w.is_none()
    }

    fn unregister_wakers(&mut self, ag: &mut AsyncStateTable) {
        if let Some(tok) = self.buf_waker_tok.take() {
            ag.unregister_buffer_waker(tok);
        }
        if let (Some(set), Some(tok)) = (self.write_ws, self.ws_waker_tok.take()) {
            ag.unregister_waitable_set_waker_in(HOST_ASYNC_INSTANCE_ID, set, tok);
        }
    }

    fn drop_writable_stream(&mut self, ag: &mut AsyncStateTable) {
        if let Some(sw) = self.req_body_w.take() {
            if self.pending_stream_write {
                let _ = ag.stream_cancel_write(sw);
                self.pending_stream_write = false;
            }
            if self.ws_joined {
                let _ = ag.waitable_join(sw, 0);
                self.ws_joined = false;
            }
            let _ = ag.stream_drop_writable(sw);
        }
        if let Some(set) = self.write_ws.take() {
            let _ = ag.waitable_set_drop(set);
        }
        self.pending_bytes.clear();
    }

    fn ensure_write_ws(&mut self, ag: &mut AsyncStateTable, sw: u32) -> Option<u32> {
        if let Some(set) = self.write_ws {
            return Some(set);
        }
        let set = ag.waitable_set_new().ok()?;
        if ag.waitable_join(sw, set).is_err() {
            let _ = ag.waitable_set_drop(set);
            return None;
        }
        self.ws_joined = true;
        self.write_ws = Some(set);
        Some(set)
    }

    fn drop_prepared_trailers(&mut self) {
        if let Some((_, Some(fh))) = self.prepared_trailers.take()
            && let Ok(mut table) = self.resources.lock()
        {
            let dtor = table.drop_handle(fh.type_id, fh.table_id);
            drop(table);
            drop(dtor);
        }
    }

    fn prepare_trailers_val(&mut self) -> (ComponentVal, Option<ResourceHandle>) {
        if let Some(ref err) = self.source_error {
            return (ComponentVal::err(Some(err.to_val())), None);
        }
        if let Some(entries) = self.source_trailers.take()
            && !entries.is_empty()
        {
            let Some(fields_ty) = self.fields_ty else {
                return (
                    ComponentVal::err(Some(HttpErrorCode::InternalError(None).to_val())),
                    None,
                );
            };
            let Ok(mut table) = self.resources.lock() else {
                return (
                    ComponentVal::err(Some(HttpErrorCode::InternalError(None).to_val())),
                    None,
                );
            };
            return match table.new_host_own(
                fields_ty,
                P3HttpFields {
                    entries,
                    immutable: true,
                    max_headers: self.max_headers,
                    max_header_bytes: self.max_header_bytes,
                },
            ) {
                Ok(fh) => (
                    ComponentVal::ok(Some(ComponentVal::some(ComponentVal::Own(fh)))),
                    Some(fh),
                ),
                Err(_) => (
                    ComponentVal::err(Some(HttpErrorCode::InternalError(None).to_val())),
                    None,
                ),
            };
        }
        (ComponentVal::ok(Some(ComponentVal::none())), None)
    }

    fn try_resolve_trailers(&mut self, ag: &mut AsyncStateTable, cx: &Context<'_>) -> bool {
        let Some(tr_w) = self.req_tr_w else {
            self.trailers_resolved = true;
            return false;
        };
        if !ag.future_has_readable(tr_w).unwrap_or(false) {
            self.drop_prepared_trailers();
            let _ = ag.future_drop_writable(tr_w);
            self.req_tr_w = None;
            self.trailers_resolved = true;
            return true;
        }
        if self.prepared_trailers.is_none() {
            self.prepared_trailers = Some(self.prepare_trailers_val());
        }
        let (val, fh) = self
            .prepared_trailers
            .take()
            .expect("prepared trailers present");
        match ag.future_write(tr_w, Some(val.clone())) {
            Ok(_) => {
                let _ = ag.future_drop_writable(tr_w);
                self.req_tr_w = None;
                self.trailers_resolved = true;
                true
            }
            Err(e) if e.kind == ComponentErrorKind::LimitExceeded => {
                self.prepared_trailers = Some((val, fh));
                self.buf_waker_tok = Some(ag.register_buffer_waker(cx.waker().clone()));
                false
            }
            Err(_) => {
                if let Some(fh) = fh
                    && let Ok(mut table) = self.resources.lock()
                {
                    let dtor = table.drop_handle(fh.type_id, fh.table_id);
                    drop(table);
                    drop(dtor);
                }
                let _ = ag.future_drop_writable(tr_w);
                self.req_tr_w = None;
                self.trailers_resolved = true;
                true
            }
        }
    }

    /// Pulls any available bytes/EOF/error from `incoming_state` (when streaming from TCP) and
    /// advances writes into `req_body_w` and `req_tr_w` non-blockingly.
    fn step(
        &mut self,
        incoming_state: Option<&StreamingIncomingBodyState>,
        cx: &Context<'_>,
    ) -> P3IncomingFeedStep {
        if self.is_done() {
            return P3IncomingFeedStep::Done;
        }

        let mut progressed = false;

        // 1. Pull decoded chunks from `StreamingIncomingBodyState`. If the guest already dropped
        //    its body stream (`req_body_w.is_none()`) while still awaiting `req_tr_w`, drain and
        //    discard body bytes so decoding progresses through EOF and delivers trailers.
        if !self.source_eof
            && self.source_error.is_none()
            && let Some(inc) = incoming_state
        {
            if self.req_body_w.is_some() {
                if self.pending_bytes.len() < STREAM_BODY_HIGH_WATER {
                    let want = STREAM_BODY_HIGH_WATER.saturating_sub(self.pending_bytes.len());
                    match inc.try_read(want) {
                        Ok(Some((bytes, _would_wait))) => {
                            if !bytes.is_empty() {
                                self.pending_bytes.extend(bytes);
                                progressed = true;
                            }
                        }
                        Ok(None) => {
                            self.source_eof = true;
                            match inc.take_trailers() {
                                TakeTrailersOutcome::Ready(Ok(tr)) => self.source_trailers = tr,
                                TakeTrailersOutcome::Ready(Err(err)) => {
                                    self.source_error = Some(err);
                                }
                                TakeTrailersOutcome::Pending
                                | TakeTrailersOutcome::AlreadyTaken => {}
                            }
                            progressed = true;
                        }
                        Err(err) => {
                            self.source_error = Some(err);
                            progressed = true;
                        }
                    }
                }
            } else if self.req_tr_w.is_some() {
                loop {
                    match inc.try_read(STREAM_BODY_HIGH_WATER) {
                        Ok(Some((bytes, _would_wait))) => {
                            if bytes.is_empty() {
                                break;
                            }
                            progressed = true;
                        }
                        Ok(None) => {
                            self.source_eof = true;
                            match inc.take_trailers() {
                                TakeTrailersOutcome::Ready(Ok(tr)) => self.source_trailers = tr,
                                TakeTrailersOutcome::Ready(Err(err)) => {
                                    self.source_error = Some(err);
                                }
                                TakeTrailersOutcome::Pending
                                | TakeTrailersOutcome::AlreadyTaken => {}
                            }
                            progressed = true;
                            break;
                        }
                        Err(err) => {
                            self.source_error = Some(err);
                            progressed = true;
                            break;
                        }
                    }
                }
            }
        }

        let async_state = Arc::clone(&self.async_state);
        let Ok(mut ag) = async_state.lock() else {
            return P3IncomingFeedStep::Done;
        };
        self.unregister_wakers(&mut ag);

        // If the guest dropped the trailers future too, release `req_tr_w` early so we do not
        // stay in discard mode for a trailers future nobody is awaiting.
        if let Some(tr_w) = self.req_tr_w
            && !ag.future_has_readable(tr_w).unwrap_or(false)
        {
            self.drop_prepared_trailers();
            let _ = ag.future_drop_writable(tr_w);
            self.req_tr_w = None;
            self.trailers_resolved = true;
            progressed = true;
        }

        // 2. Poll any in-flight blocked `stream_write`.
        if self.pending_stream_write {
            if let Some(set) = self.write_ws {
                match ag.waitable_set_poll(set) {
                    Ok(Some(ev)) if ev.code == AsyncEventCode::StreamWrite => {
                        self.pending_stream_write = false;
                        let status = AsyncResultCode::status(ev.payload);
                        if status == AsyncResultCode::DROPPED
                            || status == AsyncResultCode::CANCELLED
                        {
                            self.drop_writable_stream(&mut ag);
                        }
                        progressed = true;
                    }
                    Ok(Some(_)) => {
                        progressed = true;
                    }
                    Ok(None) => {
                        self.ws_waker_tok = ag
                            .register_waitable_set_waker_in(
                                HOST_ASYNC_INSTANCE_ID,
                                set,
                                cx.waker().clone(),
                            )
                            .ok();
                        return if progressed {
                            P3IncomingFeedStep::Progress
                        } else {
                            P3IncomingFeedStep::Backpressured
                        };
                    }
                    Err(_) => {
                        self.drop_writable_stream(&mut ag);
                        progressed = true;
                    }
                }
            } else {
                self.pending_stream_write = false;
            }
        }

        // 3. Push buffered bytes into `req_body_w`.
        while let Some(sw) = self.req_body_w {
            if !ag.stream_has_readable(sw).unwrap_or(false) {
                self.drop_writable_stream(&mut ag);
                progressed = true;
                break;
            }
            if self.pending_bytes.is_empty() {
                break;
            }
            let free = ag.max_buffered_items().saturating_sub(ag.buffered_items());
            if free == 0 {
                self.buf_waker_tok = Some(ag.register_buffer_waker(cx.waker().clone()));
                return if progressed {
                    P3IncomingFeedStep::Progress
                } else {
                    P3IncomingFeedStep::Backpressured
                };
            }
            let max_chunk = self.pending_bytes.len().min(STREAM_CHUNK_ITEMS).min(free);
            let (front, back) = self.pending_bytes.as_slices();
            let slice = if !front.is_empty() {
                &front[..front.len().min(max_chunk)]
            } else {
                &back[..back.len().min(max_chunk)]
            };
            let chunk_len = slice.len();
            match ag.stream_write_bytes(sw, slice) {
                Ok(code) if AsyncResultCode::is_blocked(code) => {
                    self.pending_bytes.drain(..chunk_len);
                    self.pending_stream_write = true;
                    if let Some(set) = self.ensure_write_ws(&mut ag, sw) {
                        self.ws_waker_tok = ag
                            .register_waitable_set_waker_in(
                                HOST_ASYNC_INSTANCE_ID,
                                set,
                                cx.waker().clone(),
                            )
                            .ok();
                    }
                    return P3IncomingFeedStep::Progress;
                }
                Ok(code) => {
                    let written = (AsyncResultCode::count(code) as usize).min(chunk_len);
                    self.pending_bytes.drain(..written);
                    if written > 0 {
                        progressed = true;
                    }
                    let status = AsyncResultCode::status(code);
                    if status == AsyncResultCode::DROPPED || status == AsyncResultCode::CANCELLED {
                        self.drop_writable_stream(&mut ag);
                        progressed = true;
                        break;
                    }
                    if written == 0 {
                        break;
                    }
                }
                Err(e) if e.kind == ComponentErrorKind::LimitExceeded => {
                    self.buf_waker_tok = Some(ag.register_buffer_waker(cx.waker().clone()));
                    return if progressed {
                        P3IncomingFeedStep::Progress
                    } else {
                        P3IncomingFeedStep::Backpressured
                    };
                }
                Err(_) => {
                    self.drop_writable_stream(&mut ag);
                    progressed = true;
                    break;
                }
            }
        }

        // 4. Close stream & resolve trailers once source EOF or error is reached and drained.
        let source_finished =
            self.source_error.is_some() || (self.source_eof && self.pending_bytes.is_empty());
        if source_finished && !self.pending_stream_write {
            if self.req_body_w.is_some() {
                self.drop_writable_stream(&mut ag);
                progressed = true;
            }
            if self.req_tr_w.is_some() && self.try_resolve_trailers(&mut ag, cx) {
                progressed = true;
            }
        }

        if self.is_done() {
            P3IncomingFeedStep::Done
        } else if progressed {
            P3IncomingFeedStep::Progress
        } else {
            P3IncomingFeedStep::Idle
        }
    }
}

impl Drop for P3IncomingBodyFeeder {
    fn drop(&mut self) {
        self.drop_prepared_trailers();
        let async_state = Arc::clone(&self.async_state);
        if let Ok(mut ag) = async_state.lock() {
            self.unregister_wakers(&mut ag);
            self.drop_writable_stream(&mut ag);
        }
        if let Some(tr_w) = self.req_tr_w.take() {
            write_future_reliably_sync(
                &self.async_state,
                tr_w,
                ComponentVal::err(Some(HttpErrorCode::ConnectionTerminated.to_val())),
            );
        }
    }
}

enum P3OutgoingReadChunk {
    Bytes(Vec<u8>),
    Eof,
    Pending,
    Aborted(String),
}

enum P3TrailersPoll {
    Ready(Option<P3HeaderList>),
    Pending,
    Aborted(String),
}

/// Non-blocking, zero-thread reader draining a WASI `0.3.0` guest `response`'s `stream<u8>`
/// contents and `future<result<option<fields>, error-code>>` trailers, plus resolving its
/// transmission completion future (`done_w`).
struct P3OutgoingReader {
    async_state: Arc<Mutex<AsyncStateTable>>,
    resources: Arc<Mutex<ResourceTable>>,
    prefetched_bytes: VecDeque<u8>,
    body_bytes: Option<VecDeque<u8>>,
    body_stream: Option<u32>,
    body_ws: Option<u32>,
    body_ws_joined: bool,
    pending_body_read: bool,
    body_ws_waker_tok: Option<u64>,
    body_eof: bool,
    total_body_read: usize,
    max_body_bytes: usize,
    max_headers: usize,
    max_header_bytes: usize,
    trailers_data: Option<P3HeaderList>,
    trailers_future: Option<u32>,
    trailers_ws: Option<u32>,
    trailers_ws_joined: bool,
    pending_trailers_read: bool,
    trailers_ws_waker_tok: Option<u64>,
    done_w: Option<u32>,
}

impl P3OutgoingReader {
    fn from_extracted(
        async_state: Arc<Mutex<AsyncStateTable>>,
        resources: Arc<Mutex<ResourceTable>>,
        resp: P3ExtractedResponse,
        max_body_bytes: usize,
        max_headers: usize,
        max_header_bytes: usize,
    ) -> Self {
        let body_eof = resp.body_bytes.is_none() && resp.body_stream.is_none();
        Self {
            async_state,
            resources,
            prefetched_bytes: VecDeque::new(),
            body_bytes: resp.body_bytes.map(VecDeque::from),
            body_stream: resp.body_stream,
            body_ws: None,
            body_ws_joined: false,
            pending_body_read: false,
            body_ws_waker_tok: None,
            body_eof,
            total_body_read: 0,
            max_body_bytes,
            max_headers,
            max_header_bytes,
            trailers_data: resp.trailers_data,
            trailers_future: resp.trailers_future,
            trailers_ws: None,
            trailers_ws_joined: false,
            pending_trailers_read: false,
            trailers_ws_waker_tok: None,
            done_w: resp.done_w,
        }
    }

    fn resolve_done_ok(&mut self) {
        if let Some(dw) = self.done_w.take() {
            write_future_reliably_sync(&self.async_state, dw, ComponentVal::ok(None));
        }
    }

    fn resolve_done_err(&mut self, err: &HttpErrorCode) {
        if let Some(dw) = self.done_w.take() {
            write_future_reliably_sync(
                &self.async_state,
                dw,
                ComponentVal::err(Some(err.to_val())),
            );
        }
    }

    fn cleanup_body(&mut self, ag: &mut AsyncStateTable) {
        if let (Some(set), Some(tok)) = (self.body_ws, self.body_ws_waker_tok.take()) {
            ag.unregister_waitable_set_waker_in(HOST_ASYNC_INSTANCE_ID, set, tok);
        }
        if let Some(r) = self.body_stream.take() {
            if self.pending_body_read {
                let _ = ag.stream_cancel_read(r);
                self.pending_body_read = false;
            }
            if self.body_ws_joined {
                let _ = ag.waitable_join(r, 0);
                self.body_ws_joined = false;
            }
            let _ = ag.stream_drop_readable(r);
        }
        if let Some(set) = self.body_ws.take() {
            let _ = ag.waitable_set_drop(set);
        }
    }

    fn cleanup_trailers(&mut self, ag: &mut AsyncStateTable) {
        if let (Some(set), Some(tok)) = (self.trailers_ws, self.trailers_ws_waker_tok.take()) {
            ag.unregister_waitable_set_waker_in(HOST_ASYNC_INSTANCE_ID, set, tok);
        }
        if let Some(r) = self.trailers_future.take() {
            if self.pending_trailers_read {
                let _ = ag.future_cancel_read(r);
                self.pending_trailers_read = false;
            }
            if self.trailers_ws_joined {
                let _ = ag.waitable_join(r, 0);
                self.trailers_ws_joined = false;
            }
            let _ = ag.future_drop_readable(r);
        }
        if let Some(set) = self.trailers_ws.take() {
            let _ = ag.waitable_set_drop(set);
        }
    }

    fn ensure_body_ws(&mut self, ag: &mut AsyncStateTable, r: u32) -> Option<u32> {
        if let Some(set) = self.body_ws {
            return Some(set);
        }
        let set = ag.waitable_set_new().ok()?;
        if ag.waitable_join(r, set).is_err() {
            let _ = ag.waitable_set_drop(set);
            return None;
        }
        self.body_ws_joined = true;
        self.body_ws = Some(set);
        Some(set)
    }

    fn ensure_trailers_ws(&mut self, ag: &mut AsyncStateTable, r: u32) -> Option<u32> {
        if let Some(set) = self.trailers_ws {
            return Some(set);
        }
        let set = ag.waitable_set_new().ok()?;
        if ag.waitable_join(r, set).is_err() {
            let _ = ag.waitable_set_drop(set);
            return None;
        }
        self.trailers_ws_joined = true;
        self.trailers_ws = Some(set);
        Some(set)
    }

    fn account_bytes(&mut self, chunk: Vec<u8>) -> P3OutgoingReadChunk {
        let next_total = self.total_body_read.saturating_add(chunk.len());
        if next_total > self.max_body_bytes {
            return P3OutgoingReadChunk::Aborted(format!(
                "HTTP response body exceeded max_http_body_bytes ({})",
                self.max_body_bytes
            ));
        }
        self.total_body_read = next_total;
        P3OutgoingReadChunk::Bytes(chunk)
    }

    /// Attempts to pull the next chunk of response body bytes non-blockingly.
    fn poll_body_chunk(
        &mut self,
        max_bytes: usize,
        guest_done: bool,
        cx: &Context<'_>,
    ) -> P3OutgoingReadChunk {
        if !self.prefetched_bytes.is_empty() {
            let take = self.prefetched_bytes.len().min(max_bytes.max(1));
            let chunk: Vec<u8> = self.prefetched_bytes.drain(..take).collect();
            return P3OutgoingReadChunk::Bytes(chunk);
        }
        if self.body_eof {
            return P3OutgoingReadChunk::Eof;
        }
        if let Some(ref mut buf) = self.body_bytes {
            if !buf.is_empty() {
                let take = buf.len().min(max_bytes.max(1));
                let chunk: Vec<u8> = buf.drain(..take).collect();
                let next_total = self.total_body_read.saturating_add(chunk.len());
                if next_total > self.max_body_bytes {
                    self.body_bytes = None;
                    return P3OutgoingReadChunk::Aborted(format!(
                        "HTTP response body exceeded max_http_body_bytes ({})",
                        self.max_body_bytes
                    ));
                }
                self.total_body_read = next_total;
                return P3OutgoingReadChunk::Bytes(chunk);
            }
            self.body_bytes = None;
            if self.body_stream.is_none() {
                self.body_eof = true;
                return P3OutgoingReadChunk::Eof;
            }
        }

        let Some(br) = self.body_stream else {
            self.body_eof = true;
            return P3OutgoingReadChunk::Eof;
        };

        let async_state = Arc::clone(&self.async_state);
        let Ok(mut ag) = async_state.lock() else {
            return P3OutgoingReadChunk::Aborted("async state lock poisoned".to_owned());
        };
        if let (Some(set), Some(tok)) = (self.body_ws, self.body_ws_waker_tok.take()) {
            ag.unregister_waitable_set_waker_in(HOST_ASYNC_INSTANCE_ID, set, tok);
        }

        if self.pending_body_read {
            if let Some(set) = self.body_ws {
                match ag.waitable_set_poll(set) {
                    Ok(Some(ev)) if ev.code == AsyncEventCode::StreamRead => {
                        self.pending_body_read = false;
                        let count = AsyncResultCode::count(ev.payload);
                        if count > 0 {
                            match ag.stream_take_delivered_bytes(br) {
                                Ok(bytes) => return self.account_bytes(bytes),
                                Err(e) => {
                                    self.cleanup_body(&mut ag);
                                    return P3OutgoingReadChunk::Aborted(e.to_string());
                                }
                            }
                        }
                        let status = AsyncResultCode::status(ev.payload);
                        if status == AsyncResultCode::DROPPED
                            || status == AsyncResultCode::CANCELLED
                        {
                            self.cleanup_body(&mut ag);
                            self.body_eof = true;
                            return P3OutgoingReadChunk::Eof;
                        }
                    }
                    Ok(Some(_)) => {}
                    Ok(None) => {
                        let producer_dead =
                            guest_done && !ag.stream_writable_is_host(br).unwrap_or(false);
                        if producer_dead {
                            self.cleanup_body(&mut ag);
                            return P3OutgoingReadChunk::Aborted(
                                "WASI 0.3 HTTP handler exited without closing response body stream"
                                    .to_owned(),
                            );
                        }
                        self.body_ws_waker_tok = ag
                            .register_waitable_set_waker_in(
                                HOST_ASYNC_INSTANCE_ID,
                                set,
                                cx.waker().clone(),
                            )
                            .ok();
                        return P3OutgoingReadChunk::Pending;
                    }
                    Err(e) => {
                        self.cleanup_body(&mut ag);
                        return P3OutgoingReadChunk::Aborted(e.to_string());
                    }
                }
            } else {
                self.pending_body_read = false;
            }
        }

        let cap = max_bytes.clamp(1, STREAM_CHUNK_ITEMS);
        match ag.stream_read_bytes(br, cap) {
            Ok((code, _bytes)) if AsyncResultCode::is_blocked(code) => {
                self.pending_body_read = true;
                let producer_dead = guest_done && !ag.stream_writable_is_host(br).unwrap_or(false);
                if producer_dead {
                    self.cleanup_body(&mut ag);
                    return P3OutgoingReadChunk::Aborted(
                        "WASI 0.3 HTTP handler exited without closing response body stream"
                            .to_owned(),
                    );
                }
                if let Some(set) = self.ensure_body_ws(&mut ag, br) {
                    self.body_ws_waker_tok = ag
                        .register_waitable_set_waker_in(
                            HOST_ASYNC_INSTANCE_ID,
                            set,
                            cx.waker().clone(),
                        )
                        .ok();
                }
                P3OutgoingReadChunk::Pending
            }
            Ok((_, bytes)) if !bytes.is_empty() => self.account_bytes(bytes),
            Ok((code, _)) => {
                let status = AsyncResultCode::status(code);
                if status == AsyncResultCode::DROPPED || status == AsyncResultCode::CANCELLED {
                    self.cleanup_body(&mut ag);
                    self.body_eof = true;
                    P3OutgoingReadChunk::Eof
                } else {
                    P3OutgoingReadChunk::Pending
                }
            }
            Err(e) => {
                self.cleanup_body(&mut ag);
                P3OutgoingReadChunk::Aborted(e.to_string())
            }
        }
    }

    fn decode_trailers_val(&self, val: Option<ComponentVal>) -> P3TrailersPoll {
        match val {
            Some(ComponentVal::Result(Ok(Some(inner)))) => match *inner {
                ComponentVal::Option(None) => P3TrailersPoll::Ready(None),
                ComponentVal::Option(Some(h_val)) => match *h_val {
                    ComponentVal::Own(fh) => {
                        let extracted = {
                            let Ok(mut table) = self.resources.lock() else {
                                return P3TrailersPoll::Aborted(
                                    "resource table lock poisoned".to_owned(),
                                );
                            };
                            let entries = match table.get_host_payload::<P3HttpFields>(fh) {
                                Ok(f) => f.entries.clone(),
                                Err(e) => return P3TrailersPoll::Aborted(e.to_string()),
                            };
                            let dtor = table.drop_handle(fh.type_id, fh.table_id);
                            (entries, dtor)
                        };
                        drop(extracted.1);
                        match validate_p3_headers(
                            extracted.0,
                            self.max_headers,
                            self.max_header_bytes,
                        ) {
                            Ok(valid) => {
                                if valid.is_empty() {
                                    P3TrailersPoll::Ready(None)
                                } else {
                                    P3TrailersPoll::Ready(Some(valid))
                                }
                            }
                            Err(msg) => P3TrailersPoll::Aborted(msg.to_owned()),
                        }
                    }
                    _ => P3TrailersPoll::Aborted("invalid response trailers handle".to_owned()),
                },
                _ => P3TrailersPoll::Aborted("invalid response trailers option".to_owned()),
            },
            Some(ComponentVal::Result(Err(Some(err_val)))) => {
                P3TrailersPoll::Aborted(format!("response trailers future failed: {err_val:?}"))
            }
            Some(ComponentVal::Result(Err(None))) => {
                P3TrailersPoll::Aborted("response trailers future returned error".to_owned())
            }
            None => P3TrailersPoll::Aborted(
                "response trailers future dropped without resolving".to_owned(),
            ),
            _ => P3TrailersPoll::Aborted("unexpected response trailers value".to_owned()),
        }
    }

    /// Polls response trailers after `body_eof` has been reached.
    fn poll_trailers(&mut self, guest_done: bool, cx: &Context<'_>) -> P3TrailersPoll {
        if let Some(tr_data) = self.trailers_data.take() {
            return if tr_data.is_empty() {
                P3TrailersPoll::Ready(None)
            } else {
                P3TrailersPoll::Ready(Some(tr_data))
            };
        }
        let Some(tr_r) = self.trailers_future else {
            return P3TrailersPoll::Ready(None);
        };

        let val_opt = {
            let async_state = Arc::clone(&self.async_state);
            let Ok(mut ag) = async_state.lock() else {
                return P3TrailersPoll::Aborted("async state lock poisoned".to_owned());
            };
            if let (Some(set), Some(tok)) = (self.trailers_ws, self.trailers_ws_waker_tok.take()) {
                ag.unregister_waitable_set_waker_in(HOST_ASYNC_INSTANCE_ID, set, tok);
            }

            if self.pending_trailers_read {
                if let Some(set) = self.trailers_ws {
                    match ag.waitable_set_poll(set) {
                        Ok(Some(ev)) if ev.code == AsyncEventCode::FutureRead => {
                            self.pending_trailers_read = false;
                            let status = AsyncResultCode::status(ev.payload);
                            let out = if status == AsyncResultCode::COMPLETED {
                                ag.future_take_delivered(tr_r).ok().flatten()
                            } else {
                                None
                            };
                            self.cleanup_trailers(&mut ag);
                            out
                        }
                        Ok(Some(_)) => return P3TrailersPoll::Pending,
                        Ok(None) => {
                            let producer_dead =
                                guest_done && !ag.future_writable_is_host(tr_r).unwrap_or(false);
                            if producer_dead {
                                self.cleanup_trailers(&mut ag);
                                return P3TrailersPoll::Aborted(
                                    "WASI 0.3 HTTP handler exited without resolving response trailers future".to_owned(),
                                );
                            }
                            self.trailers_ws_waker_tok = ag
                                .register_waitable_set_waker_in(
                                    HOST_ASYNC_INSTANCE_ID,
                                    set,
                                    cx.waker().clone(),
                                )
                                .ok();
                            return P3TrailersPoll::Pending;
                        }
                        Err(e) => {
                            self.cleanup_trailers(&mut ag);
                            return P3TrailersPoll::Aborted(e.to_string());
                        }
                    }
                } else {
                    self.pending_trailers_read = false;
                    return P3TrailersPoll::Pending;
                }
            } else {
                match ag.future_read(tr_r) {
                    Ok((code, _)) if AsyncResultCode::is_blocked(code) => {
                        self.pending_trailers_read = true;
                        let producer_dead =
                            guest_done && !ag.future_writable_is_host(tr_r).unwrap_or(false);
                        if producer_dead {
                            self.cleanup_trailers(&mut ag);
                            return P3TrailersPoll::Aborted(
                                "WASI 0.3 HTTP handler exited without resolving response trailers future".to_owned(),
                            );
                        }
                        if let Some(set) = self.ensure_trailers_ws(&mut ag, tr_r) {
                            self.trailers_ws_waker_tok = ag
                                .register_waitable_set_waker_in(
                                    HOST_ASYNC_INSTANCE_ID,
                                    set,
                                    cx.waker().clone(),
                                )
                                .ok();
                        }
                        return P3TrailersPoll::Pending;
                    }
                    Ok((_, val)) => {
                        self.cleanup_trailers(&mut ag);
                        val
                    }
                    Err(e) => {
                        self.cleanup_trailers(&mut ag);
                        return P3TrailersPoll::Aborted(e.to_string());
                    }
                }
            }
        };
        self.decode_trailers_val(val_opt)
    }

    /// Fast buffered drain helper used when `guest_done == true` and all response body bytes and
    /// trailers are already sitting ready in `AsyncStateTable`. Returns `Some(Ok((body, trailers)))`
    /// if completely drained immediately, `Some(Err(msg))` on limit/protocol error, or `None` if
    /// still blocked (preserving any already-drained bytes in `self.prefetched_bytes`).
    fn try_drain_all_immediate(
        &mut self,
    ) -> Option<std::result::Result<P3DrainedResponse, String>> {
        // Fast single-lock path when neither body nor trailers have an armed pending read:
        // drains all buffered body chunks + trailers in ONE `async_state.lock()` acquisition.
        if !self.pending_body_read && !self.pending_trailers_read {
            let mut body = Vec::new();
            if !self.prefetched_bytes.is_empty() {
                body.extend(self.prefetched_bytes.drain(..));
            }
            if let Some(buf) = self.body_bytes.take() {
                if self.total_body_read.saturating_add(buf.len()) > self.max_body_bytes {
                    self.resolve_done_err(&HttpErrorCode::HttpResponseBodySize(Some(
                        self.max_body_bytes as u64,
                    )));
                    return Some(Err(
                        "HTTP response body exceeded max_http_body_bytes".to_owned()
                    ));
                }
                self.total_body_read += buf.len();
                body.extend(buf);
            }
            if self.body_stream.is_none() {
                self.body_eof = true;
            }
            if self.body_stream.is_some() || self.trailers_future.is_some() {
                let async_state = Arc::clone(&self.async_state);
                let Ok(mut ag) = async_state.lock() else {
                    return Some(Err("async state lock poisoned".to_owned()));
                };
                if let Some(br) = self.body_stream {
                    loop {
                        match ag.stream_read_bytes(br, STREAM_CHUNK_ITEMS) {
                            Ok((code, _)) if AsyncResultCode::is_blocked(code) => {
                                self.pending_body_read = true;
                                let producer_dead =
                                    !ag.stream_writable_is_host(br).unwrap_or(false);
                                if producer_dead {
                                    self.cleanup_body(&mut ag);
                                    return Some(Err(
                                        "WASI 0.3 HTTP handler exited without closing response body stream"
                                            .to_owned(),
                                    ));
                                }
                                let _ = self.ensure_body_ws(&mut ag, br);
                                if !body.is_empty() {
                                    self.prefetched_bytes = VecDeque::from(body);
                                    self.body_eof = false;
                                }
                                return None;
                            }
                            Ok((_, chunk)) if !chunk.is_empty() => {
                                if self.total_body_read.saturating_add(chunk.len())
                                    > self.max_body_bytes
                                {
                                    self.cleanup_body(&mut ag);
                                    drop(ag);
                                    self.resolve_done_err(&HttpErrorCode::HttpResponseBodySize(
                                        Some(self.max_body_bytes as u64),
                                    ));
                                    return Some(Err(
                                        "HTTP response body exceeded max_http_body_bytes"
                                            .to_owned(),
                                    ));
                                }
                                self.total_body_read += chunk.len();
                                if body.is_empty() {
                                    body = chunk;
                                } else {
                                    body.extend_from_slice(&chunk);
                                }
                            }
                            Ok((code, _)) => {
                                let status = AsyncResultCode::status(code);
                                if status == AsyncResultCode::DROPPED
                                    || status == AsyncResultCode::CANCELLED
                                {
                                    self.cleanup_body(&mut ag);
                                    self.body_eof = true;
                                    break;
                                }
                                if !body.is_empty() {
                                    self.prefetched_bytes = VecDeque::from(body);
                                    self.body_eof = false;
                                }
                                return None;
                            }
                            Err(e) => {
                                self.cleanup_body(&mut ag);
                                return Some(Err(e.to_string()));
                            }
                        }
                    }
                }
                if let Some(tr_data) = self.trailers_data.take() {
                    let tr = if tr_data.is_empty() {
                        None
                    } else {
                        Some(tr_data)
                    };
                    return Some(Ok((body, tr)));
                }
                if let Some(tr_r) = self.trailers_future {
                    let val_opt = match ag.future_read(tr_r) {
                        Ok((code, _)) if AsyncResultCode::is_blocked(code) => {
                            self.pending_trailers_read = true;
                            let producer_dead = !ag.future_writable_is_host(tr_r).unwrap_or(false);
                            if producer_dead {
                                self.cleanup_trailers(&mut ag);
                                return Some(Err(
                                    "WASI 0.3 HTTP handler exited without resolving response trailers future"
                                        .to_owned(),
                                ));
                            }
                            let _ = self.ensure_trailers_ws(&mut ag, tr_r);
                            if !body.is_empty() {
                                self.prefetched_bytes = VecDeque::from(body);
                                self.body_eof = false;
                            }
                            return None;
                        }
                        Ok((_, val)) => {
                            self.cleanup_trailers(&mut ag);
                            val
                        }
                        Err(e) => {
                            self.cleanup_trailers(&mut ag);
                            return Some(Err(e.to_string()));
                        }
                    };
                    drop(ag);
                    return match self.decode_trailers_val(val_opt) {
                        P3TrailersPoll::Ready(tr) => Some(Ok((body, tr))),
                        P3TrailersPoll::Pending => {
                            if !body.is_empty() {
                                self.prefetched_bytes = VecDeque::from(body);
                                self.body_eof = false;
                            }
                            None
                        }
                        P3TrailersPoll::Aborted(msg) => Some(Err(msg)),
                    };
                }
                return Some(Ok((body, None)));
            }
            let tr = self
                .trailers_data
                .take()
                .filter(|tr_data| !tr_data.is_empty());
            return Some(Ok((body, tr)));
        }

        let mut body = Vec::new();
        let noop_waker = Waker::noop();
        let cx = Context::from_waker(noop_waker);
        loop {
            match self.poll_body_chunk(STREAM_CHUNK_ITEMS, true, &cx) {
                P3OutgoingReadChunk::Bytes(chunk) => body.extend_from_slice(&chunk),
                P3OutgoingReadChunk::Eof => break,
                P3OutgoingReadChunk::Pending => {
                    if !body.is_empty() {
                        self.prefetched_bytes = VecDeque::from(body);
                        self.body_eof = false;
                    }
                    return None;
                }
                P3OutgoingReadChunk::Aborted(msg) => return Some(Err(msg)),
            }
        }
        match self.poll_trailers(true, &cx) {
            P3TrailersPoll::Ready(tr) => Some(Ok((body, tr))),
            P3TrailersPoll::Pending => {
                if !body.is_empty() {
                    self.prefetched_bytes = VecDeque::from(body);
                    self.body_eof = false;
                }
                None
            }
            P3TrailersPoll::Aborted(msg) => Some(Err(msg)),
        }
    }
}

impl Drop for P3OutgoingReader {
    fn drop(&mut self) {
        let async_state = Arc::clone(&self.async_state);
        if let Ok(mut ag) = async_state.lock() {
            self.cleanup_body(&mut ag);
            self.cleanup_trailers(&mut ag);
        }
        if let Some(dw) = self.done_w.take() {
            write_future_reliably_sync(
                &self.async_state,
                dw,
                ComponentVal::err(Some(HttpErrorCode::ConnectionTerminated.to_val())),
            );
        }
    }
}

fn extract_p3_response_from_result(
    resources: &Arc<Mutex<ResourceTable>>,
    resp_ty: ResourceTypeId,
    val: Option<ComponentVal>,
) -> std::result::Result<Option<P3ExtractedResponse>, String> {
    match val {
        Some(ComponentVal::Result(Ok(Some(inner)))) => match *inner {
            ComponentVal::Own(resp_h) => {
                if resp_h.type_id != resp_ty {
                    return Err(
                        "wasi:http/handler@0.3.0::handle returned wrong resource type".to_owned(),
                    );
                }
                let (extracted, _drop_resp) = {
                    let mut table = resources
                        .lock()
                        .map_err(|_| "resource table lock poisoned".to_owned())?;
                    let extracted = {
                        let resp = table
                            .get_host_payload::<P3HttpResponse>(resp_h)
                            .map_err(|e| e.to_string())?;
                        let mut st = resp.state.lock().unwrap_or_else(|e| e.into_inner());
                        st.extract_for_server()
                    };
                    let dtor = table
                        .drop_handle(resp_h.type_id, resp_h.table_id)
                        .map_err(|e| e.to_string())?;
                    (extracted, dtor)
                };
                drop(_drop_resp);
                Ok(extracted)
            }
            _ => Err("wasi:http/handler@0.3.0::handle ok value was not own<response>".to_owned()),
        },
        Some(ComponentVal::Result(Err(Some(err_val)))) => {
            Err(format!("handler returned error-code: {err_val:?}"))
        }
        Some(ComponentVal::Result(Err(None))) => Err("handler returned error-code".to_owned()),
        _ => Err("unexpected return value from wasi:http/handler@0.3.0::handle".to_owned()),
    }
}

/// Allocates a `wasi:http/types@0.3.0::request` resource plus host-owned writable body stream and
/// trailers future handles for invoking `wasi:http/handler@0.3.0::handle`.
#[allow(clippy::too_many_arguments)]
fn prepare_p3_incoming_request<T>(
    instance: &NativeComponentInstance<T>,
    req_ty: ResourceTypeId,
    fields_ty: Option<ResourceTypeId>,
    method: String,
    scheme: String,
    authority: String,
    path_with_query: String,
    headers: P3HeaderList,
    has_body: bool,
    has_trailers: bool,
    max_headers: usize,
    max_header_bytes: usize,
) -> Result<(ResourceHandle, Option<u32>, Option<u32>)> {
    let valid_headers = validate_p3_headers(headers, max_headers, max_header_bytes)
        .map_err(|msg| component_err(ComponentError::canon(msg)))?;
    let async_state = Arc::clone(instance.async_state());

    let (req_body_r, req_body_w, req_tr_r, req_tr_w) = if has_body || has_trailers {
        let trailers_ty = trailers_future_val_type(fields_ty);
        let mut ag = async_state
            .lock()
            .map_err(|_| component_err(ComponentError::resource("async state lock poisoned")))?;
        let (br, bw) = if has_body {
            let (r, w) = ag.stream_new(Some(ValType::U8)).map_err(component_err)?;
            (Some(r), Some(w))
        } else {
            (None, None)
        };
        let (tr, tw) = match alloc_completion_future_arc(&mut ag, trailers_ty) {
            Ok(pair) => pair,
            Err(e) => {
                if let Some(w) = bw {
                    let _ = ag.stream_drop_writable(w);
                }
                if let Some(r) = br {
                    let _ = ag.stream_drop_readable(r);
                }
                return Err(e);
            }
        };
        (br, bw, Some(tr), Some(tw))
    } else {
        (None, None, None, None)
    };

    let p3_req = P3HttpRequest {
        method,
        scheme: Some(scheme),
        authority: Some(authority),
        path_with_query: Some(path_with_query),
        headers: valid_headers,
        contents: req_body_r,
        trailers: req_tr_r,
        done_w: None,
        options: None,
        async_state: Some(Arc::downgrade(&async_state)),
    };

    let req_h = {
        let mut table = instance
            .resources()
            .lock()
            .map_err(|_| component_err(ComponentError::resource("resource table poisoned")))?;
        match table.new_host_own(req_ty, p3_req) {
            Ok(h) => h,
            Err(e) => {
                if (req_body_w.is_some() || req_tr_w.is_some())
                    && let Ok(mut ag) = async_state.lock()
                {
                    if let Some(w) = req_body_w {
                        let _ = ag.stream_drop_writable(w);
                    }
                    if let Some(tw) = req_tr_w {
                        let _ = ag.future_drop_writable(tw);
                    }
                }
                return Err(component_err(e));
            }
        }
    };

    Ok((req_h, req_body_w, req_tr_w))
}

struct RunSingleP3HandlerFuture<'a> {
    guest_fut: Option<P3GuestCallFuture<'a>>,
    guest_result: Option<Result<Option<ComponentVal>>>,
    resources: Arc<Mutex<ResourceTable>>,
    async_state: Arc<Mutex<AsyncStateTable>>,
    resp_ty: ResourceTypeId,
    handler_async_instance_id: Option<u64>,
    incoming_feeder: P3IncomingBodyFeeder,
    outgoing: Option<(u16, P3HeaderList, P3OutgoingReader, Vec<u8>)>,
    outgoing_done: Option<(HttpResponse, Option<P3HeaderList>)>,
    max_body_bytes: usize,
    max_headers: usize,
    max_header_bytes: usize,
}

impl Future for RunSingleP3HandlerFuture<'_> {
    type Output = Result<(HttpResponse, Option<P3HeaderList>)>;

    fn poll(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
        let this = self.get_mut();
        loop {
            let mut progressed = false;

            if !this.incoming_feeder.is_done() {
                match this.incoming_feeder.step(None, cx) {
                    P3IncomingFeedStep::Progress | P3IncomingFeedStep::Done => progressed = true,
                    P3IncomingFeedStep::Backpressured | P3IncomingFeedStep::Idle => {}
                }
            }

            if let Some(mut gf) = this.guest_fut.take() {
                match gf.as_mut().poll(cx) {
                    Poll::Ready(res) => {
                        this.guest_result = Some(res);
                        progressed = true;
                    }
                    Poll::Pending => {
                        this.guest_fut = Some(gf);
                    }
                }
            }

            let guest_done = this.guest_fut.is_none();

            if this.outgoing.is_none() && this.outgoing_done.is_none() {
                let extracted = if !guest_done {
                    try_take_early_task_return_response(
                        &this.async_state,
                        &this.resources,
                        this.handler_async_instance_id,
                        this.resp_ty,
                    )
                } else {
                    match this.guest_result.take() {
                        Some(Ok(val)) => {
                            match extract_p3_response_from_result(
                                &this.resources,
                                this.resp_ty,
                                val,
                            ) {
                                Ok(Some(resp)) => Some(resp),
                                Ok(None) => {
                                    return Poll::Ready(Err(component_err(ComponentError::canon(
                                        "wasi:http/handler@0.3.0::handle response already consumed",
                                    ))));
                                }
                                Err(msg) => {
                                    return Poll::Ready(Err(component_err(ComponentError::canon(
                                        msg,
                                    ))));
                                }
                            }
                        }
                        Some(Err(err)) => return Poll::Ready(Err(err)),
                        None => None,
                    }
                };

                if let Some(mut resp) = extracted {
                    let status = resp.status;
                    let raw_headers = std::mem::take(&mut resp.headers);
                    let mut reader = P3OutgoingReader::from_extracted(
                        Arc::clone(&this.async_state),
                        Arc::clone(&this.resources),
                        resp,
                        this.max_body_bytes,
                        this.max_headers,
                        this.max_header_bytes,
                    );
                    let valid_headers = match validate_p3_headers(
                        raw_headers,
                        this.max_headers,
                        this.max_header_bytes,
                    ) {
                        Ok(h) => h,
                        Err(msg) => {
                            reader.resolve_done_err(&HttpErrorCode::HttpProtocolError);
                            return Poll::Ready(Err(component_err(ComponentError::canon(msg))));
                        }
                    };
                    this.outgoing = Some((status, valid_headers, reader, Vec::new()));
                    progressed = true;
                }
            } else if guest_done && let Some(res) = this.guest_result.take() {
                match res {
                    Ok(val) => {
                        // Drop the transferred response handle now that `guest_fut` returned it.
                        let _ = extract_p3_response_from_result(&this.resources, this.resp_ty, val);
                    }
                    Err(err) => return Poll::Ready(Err(err)),
                }
            }

            if let Some((status, headers, reader, body)) = this.outgoing.as_mut() {
                if !reader.body_eof {
                    match reader.poll_body_chunk(STREAM_CHUNK_ITEMS, guest_done, cx) {
                        P3OutgoingReadChunk::Bytes(chunk) => {
                            body.extend_from_slice(&chunk);
                            progressed = true;
                        }
                        P3OutgoingReadChunk::Eof => progressed = true,
                        P3OutgoingReadChunk::Pending => {}
                        P3OutgoingReadChunk::Aborted(msg) => {
                            reader.resolve_done_err(&HttpErrorCode::HttpResponseIncomplete);
                            return Poll::Ready(Err(component_err(ComponentError::canon(msg))));
                        }
                    }
                }
                if reader.body_eof {
                    match reader.poll_trailers(guest_done, cx) {
                        P3TrailersPoll::Ready(trailers) => {
                            reader.resolve_done_ok();
                            let resp = HttpResponse {
                                status: *status,
                                headers: std::mem::take(headers),
                                body: std::mem::take(body),
                            };
                            this.outgoing = None;
                            this.outgoing_done = Some((resp, trailers));
                            progressed = true;
                        }
                        P3TrailersPoll::Pending => {}
                        P3TrailersPoll::Aborted(msg) => {
                            reader.resolve_done_err(&HttpErrorCode::HttpResponseIncomplete);
                            return Poll::Ready(Err(component_err(ComponentError::canon(msg))));
                        }
                    }
                }
            }

            if guest_done && this.outgoing_done.is_some() {
                if let Some(Err(err)) = this.guest_result.take() {
                    return Poll::Ready(Err(err));
                }
                return Poll::Ready(Ok(this.outgoing_done.take().expect("outgoing done")));
            }

            if !progressed {
                return Poll::Pending;
            }
        }
    }
}

/// Invokes a component's exported `wasi:http/handler@0.3.0::handle` (or SemVer-compatible `0.3.*`)
/// async function with `request` on a managed guest fiber and returns its [`HttpResponse`].
///
/// Streams the incoming request body over native WASI `0.3.0` `stream<u8>` + trailers
/// `future<result<option<fields>, error-code>>` and drains the guest's response stream and
/// trailers concurrently while enforcing default [`WasiP2Config`] header and body size limits.
pub async fn run_wasi_p3_http_handler_async<T: Send + 'static>(
    store: &mut Store<T>,
    instance: &NativeComponentInstance<T>,
    request: HttpRequest,
) -> Result<HttpResponse> {
    let default_cfg = WasiP2Config::default();
    let (resp, _) = run_wasi_p3_http_handler_with_config_async(
        store,
        instance,
        request,
        None,
        None,
        &default_cfg,
    )
    .await?;
    Ok(resp)
}

/// Configurable variant of [`run_wasi_p3_http_handler_async`] supporting optional incoming
/// trailers, explicit [`WasiP3Types`], and custom [`WasiP2Config`] HTTP size limits, returning
/// both the [`HttpResponse`] and any response trailers.
pub async fn run_wasi_p3_http_handler_with_config_async<T: Send + 'static>(
    store: &mut Store<T>,
    instance: &NativeComponentInstance<T>,
    request: HttpRequest,
    trailers: Option<Vec<(String, Vec<u8>)>>,
    types: Option<WasiP3Types>,
    config: &WasiP2Config,
) -> Result<(HttpResponse, Option<Vec<(String, Vec<u8>)>>)> {
    attach_wasi_p3_instance(instance);
    if request.body.len() > config.max_http_body_bytes {
        return Err(component_err(ComponentError::canon(format!(
            "HTTP request body exceeded max_http_body_bytes ({})",
            config.max_http_body_bytes
        ))));
    }
    let valid_trailers = match trailers {
        Some(tr) => Some(
            validate_p3_headers(tr, config.max_http_headers, config.max_http_header_bytes)
                .map_err(|msg| component_err(ComponentError::canon(msg)))?,
        ),
        None => None,
    };

    let (handle_fn, req_ty, resp_ty, fields_ty) = resolve_p3_http_handler_func(instance, types)?;
    let handler_async_instance_id = handle_fn.async_instance_id();
    let has_body = !request.body.is_empty();
    let has_trailers = valid_trailers.is_some();
    let (req_h, req_body_w, req_tr_w) = prepare_p3_incoming_request(
        instance,
        req_ty,
        fields_ty,
        request.method,
        request.scheme,
        request.authority,
        request.path_with_query,
        request.headers,
        has_body,
        has_trailers,
        config.max_http_headers,
        config.max_http_header_bytes,
    )?;

    let resources = Arc::clone(instance.resources());
    let async_state = Arc::clone(instance.async_state());
    let incoming_feeder = P3IncomingBodyFeeder::new(
        Arc::clone(&async_state),
        Arc::clone(&resources),
        fields_ty,
        config.max_http_headers,
        config.max_http_header_bytes,
        req_body_w,
        req_tr_w,
        request.body,
        true,
        valid_trailers,
    );

    let native_res = instance.native_resources().clone();
    let guest_fut = Box::pin(async move {
        handle_fn
            .call_async(store, &native_res, &[ComponentVal::Own(req_h)])
            .await
    });

    RunSingleP3HandlerFuture {
        guest_fut: Some(guest_fut),
        guest_result: None,
        resources,
        async_state,
        resp_ty,
        handler_async_instance_id,
        incoming_feeder,
        outgoing: None,
        outgoing_done: None,
        max_body_bytes: config.max_http_body_bytes,
        max_headers: config.max_http_headers,
        max_header_bytes: config.max_http_header_bytes,
    }
    .await
}

// -----------------------------------------------------------------------------
// Native Streaming WASI Preview 3 (`0.3.0`) HTTP/1.1 & HTTPS Server
// -----------------------------------------------------------------------------

enum P3OutgoingPumpState {
    WaitingForResponse,
    CountingHead {
        status: u16,
        headers: P3HeaderList,
        reader: P3OutgoingReader,
        counted_bytes: usize,
    },
    Streaming {
        mode: StreamingResponseMode,
        reader: P3OutgoingReader,
        wire_buf: VecDeque<u8>,
        body_bytes_queued: usize,
        final_frame_queued: bool,
        write_deadline: Instant,
    },
    BufferedWrite {
        wire: Vec<u8>,
        written: usize,
        write_deadline: Instant,
        done_w: Option<u32>,
    },
    Finished {
        write_failed: bool,
    },
}

enum P3OutgoingPumpStep {
    Progress,
    WaitingForGuest,
    WouldBlock { deadline: Instant },
    Done,
}

struct P3ExchangeOutcome {
    keep_alive: bool,
    write_failed: bool,
    status: u16,
    error: Option<String>,
    remaining_decoder: IncomingBodyDecoder,
}

struct DriveP3ExchangeFuture<'a> {
    conn: &'a mut AsyncServerConn,
    guest_fut: Option<P3GuestCallFuture<'a>>,
    guest_result: Option<Result<Option<ComponentVal>>>,
    resources: Arc<Mutex<ResourceTable>>,
    async_state: Arc<Mutex<AsyncStateTable>>,
    resp_ty: ResourceTypeId,
    handler_async_instance_id: Option<u64>,
    incoming_decoder: IncomingBodyDecoder,
    incoming_state: Option<Arc<StreamingIncomingBodyState>>,
    incoming_feeder: P3IncomingBodyFeeder,
    incoming_read_deadline: Instant,
    incoming_backpressured_since: Option<Instant>,
    incoming_error: Option<HttpErrorCode>,
    out_state: P3OutgoingPumpState,
    keep_alive: bool,
    req_method: String,
    is_http_1_0: bool,
    write_timeout: Duration,
    max_body_bytes: usize,
    max_headers: usize,
    max_header_bytes: usize,
    response_status: u16,
    response_error: Option<String>,
    io_guard: Option<ReactorIoGuard>,
    timer: TimerRegistration,
}

impl Drop for DriveP3ExchangeFuture<'_> {
    fn drop(&mut self) {
        if let P3OutgoingPumpState::BufferedWrite { done_w, .. } = &mut self.out_state
            && let Some(dw) = done_w.take()
        {
            write_future_reliably_sync(
                &self.async_state,
                dw,
                ComponentVal::err(Some(HttpErrorCode::ConnectionTerminated.to_val())),
            );
        }
    }
}

impl DriveP3ExchangeFuture<'_> {
    fn has_explicit_valid_content_length(headers: &[(String, Vec<u8>)]) -> bool {
        headers.iter().any(|(k, v)| {
            k.eq_ignore_ascii_case("content-length")
                && !v.is_empty()
                && v.iter().all(u8::is_ascii_digit)
        })
    }

    fn incoming_error_response(&self) -> Option<(u16, &'static str)> {
        match self.incoming_error.as_ref()? {
            HttpErrorCode::HttpRequestBodySize(_) => Some((413, "Payload Too Large")),
            HttpErrorCode::HttpProtocolError
            | HttpErrorCode::HttpResponseIncomplete
            | HttpErrorCode::HttpResponseTrailerSectionSize(_) => Some((400, "Bad Request")),
            _ => None,
        }
    }

    fn set_buffered_error(&mut self, status: u16, msg: String, done_w: Option<u32>) {
        if let Some(dw) = done_w {
            write_future_reliably_sync(
                &self.async_state,
                dw,
                ComponentVal::err(Some(HttpErrorCode::HttpProtocolError.to_val())),
            );
        }
        self.keep_alive = false;
        self.response_status = status;
        self.response_error = Some(msg.clone());
        self.out_state = P3OutgoingPumpState::BufferedWrite {
            wire: serialize_error_response(&self.req_method, status, &msg),
            written: 0,
            write_deadline: Instant::now() + self.write_timeout,
            done_w: None,
        };
    }

    fn try_begin_outgoing_response(&mut self, guest_done: bool) -> bool {
        let early = if !guest_done {
            try_take_early_task_return_response(
                &self.async_state,
                &self.resources,
                self.handler_async_instance_id,
                self.resp_ty,
            )
        } else {
            None
        };

        if early.is_none() && !guest_done {
            return false;
        }

        // If the incoming request body decoder already recorded a 400/413 error before response
        // headers were committed, give that error precedence and close the connection.
        if let Some((status, msg)) = self.incoming_error_response() {
            if let Some(resp) = early {
                drop(P3OutgoingReader::from_extracted(
                    Arc::clone(&self.async_state),
                    Arc::clone(&self.resources),
                    resp,
                    self.max_body_bytes,
                    self.max_headers,
                    self.max_header_bytes,
                ));
            }
            if guest_done
                && let Some(Ok(val)) = self.guest_result.take()
                && let Ok(Some(resp)) =
                    extract_p3_response_from_result(&self.resources, self.resp_ty, val)
            {
                drop(P3OutgoingReader::from_extracted(
                    Arc::clone(&self.async_state),
                    Arc::clone(&self.resources),
                    resp,
                    self.max_body_bytes,
                    self.max_headers,
                    self.max_header_bytes,
                ));
            }
            self.set_buffered_error(status, msg.to_owned(), None);
            return true;
        }

        let mut resp = if let Some(r) = early {
            r
        } else {
            match self.guest_result.take() {
                Some(Ok(val)) => {
                    match extract_p3_response_from_result(&self.resources, self.resp_ty, val) {
                        Ok(Some(r)) => r,
                        Ok(None) => {
                            self.set_buffered_error(
                                500,
                                "component error: response handle already consumed".to_owned(),
                                None,
                            );
                            return true;
                        }
                        Err(msg) => {
                            self.set_buffered_error(500, format!("component error: {msg}"), None);
                            return true;
                        }
                    }
                }
                Some(Err(e)) => {
                    self.set_buffered_error(500, format!("component error: {e}"), None);
                    return true;
                }
                None => {
                    self.set_buffered_error(
                        500,
                        "component error: wasi:http/handler@0.3.0::handle exited without result"
                            .to_owned(),
                        None,
                    );
                    return true;
                }
            }
        };

        if !(200..=599).contains(&resp.status) {
            let status_code = resp.status;
            let done_w = resp.done_w;
            drop(P3OutgoingReader::from_extracted(
                Arc::clone(&self.async_state),
                Arc::clone(&self.resources),
                resp,
                self.max_body_bytes,
                self.max_headers,
                self.max_header_bytes,
            ));
            self.set_buffered_error(
                500,
                format!("invalid informational/final HTTP response status: {status_code}"),
                done_w,
            );
            return true;
        }

        let valid_headers = match validate_p3_headers(
            std::mem::take(&mut resp.headers),
            self.max_headers,
            self.max_header_bytes,
        ) {
            Ok(h) => h,
            Err(msg) => {
                drop(P3OutgoingReader::from_extracted(
                    Arc::clone(&self.async_state),
                    Arc::clone(&self.resources),
                    resp,
                    self.max_body_bytes,
                    self.max_headers,
                    self.max_header_bytes,
                ));
                self.set_buffered_error(500, msg.to_owned(), None);
                return true;
            }
        };

        let (resp_has_close, _) = connection_header_tokens(&valid_headers);
        if resp_has_close {
            self.keep_alive = false;
        }

        let status = resp.status;
        let mut reader = P3OutgoingReader::from_extracted(
            Arc::clone(&self.async_state),
            Arc::clone(&self.resources),
            resp,
            self.max_body_bytes,
            self.max_headers,
            self.max_header_bytes,
        );

        // Fast buffered path: guest has already finished and the entire body + trailers are ready.
        if guest_done && let Some(drained) = reader.try_drain_all_immediate() {
            let done_w = reader.done_w.take();
            match drained {
                Ok((body, trailers)) => {
                    if !self.incoming_decoder.is_done() {
                        self.incoming_state = None;
                        if !self
                            .incoming_decoder
                            .drain_available_nonblocking(self.conn, MAX_UNCONSUMED_DRAIN_BYTES)
                        {
                            self.keep_alive = false;
                        }
                    }
                    let http_resp = HttpResponse {
                        status,
                        headers: valid_headers,
                        body,
                    };
                    match serialize_http1_response_with_options(
                        &self.req_method,
                        &http_resp,
                        trailers.as_deref(),
                        self.keep_alive,
                        self.is_http_1_0,
                    ) {
                        Ok(wire) => {
                            self.response_status = http_resp.status;
                            self.out_state = P3OutgoingPumpState::BufferedWrite {
                                wire,
                                written: 0,
                                write_deadline: Instant::now() + self.write_timeout,
                                done_w,
                            };
                        }
                        Err(_) => {
                            self.set_buffered_error(
                                500,
                                "invalid HTTP response headers".to_owned(),
                                done_w,
                            );
                        }
                    }
                }
                Err(msg) => {
                    self.set_buffered_error(500, msg, done_w);
                }
            }
            return true;
        }

        // Streaming HEAD without explicit Content-Length: count guest bytes until EOF, then emit
        // exact `content-length: N` with zero body bytes.
        if self.req_method == "HEAD"
            && status != 204
            && status != 304
            && !Self::has_explicit_valid_content_length(&valid_headers)
        {
            self.response_status = status;
            self.out_state = P3OutgoingPumpState::CountingHead {
                status,
                headers: valid_headers,
                reader,
                counted_bytes: 0,
            };
            return true;
        }

        // True incremental streaming path: flush HTTP status + headers immediately!
        match serialize_streaming_response_head(
            &self.req_method,
            status,
            &valid_headers,
            self.keep_alive,
            self.is_http_1_0,
        ) {
            Ok((head_wire, mode, effective_keep_alive)) => {
                self.keep_alive = effective_keep_alive;
                self.response_status = status;
                let wire_buf: VecDeque<u8> = head_wire.into();
                self.out_state = P3OutgoingPumpState::Streaming {
                    mode,
                    reader,
                    wire_buf,
                    body_bytes_queued: 0,
                    final_frame_queued: false,
                    write_deadline: Instant::now() + self.write_timeout,
                };
            }
            Err(_) => {
                let done_w = reader.done_w.take();
                drop(reader);
                self.set_buffered_error(500, "invalid HTTP response headers".to_owned(), done_w);
            }
        }
        true
    }

    fn step_outgoing_response(&mut self, guest_done: bool, cx: &Context<'_>) -> P3OutgoingPumpStep {
        let incoming_err = self.incoming_error_response();
        match &mut self.out_state {
            P3OutgoingPumpState::WaitingForResponse => P3OutgoingPumpStep::WaitingForGuest,
            P3OutgoingPumpState::CountingHead {
                status,
                headers,
                reader,
                counted_bytes,
            } => {
                if let Some((err_status, err_msg)) = incoming_err {
                    let done_w = reader.done_w.take();
                    self.set_buffered_error(err_status, err_msg.to_owned(), done_w);
                    return P3OutgoingPumpStep::Progress;
                }
                let mut progressed = false;
                if !reader.body_eof {
                    match reader.poll_body_chunk(STREAM_CHUNK_ITEMS, guest_done, cx) {
                        P3OutgoingReadChunk::Bytes(chunk) => {
                            *counted_bytes = counted_bytes.saturating_add(chunk.len());
                            progressed = true;
                        }
                        P3OutgoingReadChunk::Eof => progressed = true,
                        P3OutgoingReadChunk::Pending => {}
                        P3OutgoingReadChunk::Aborted(msg) => {
                            let done_w = reader.done_w.take();
                            self.set_buffered_error(500, msg, done_w);
                            return P3OutgoingPumpStep::Progress;
                        }
                    }
                }
                if reader.body_eof {
                    match reader.poll_trailers(guest_done, cx) {
                        P3TrailersPoll::Ready(_) => {
                            let resp_status = *status;
                            let done_w = reader.done_w.take();
                            let mut final_headers = std::mem::take(headers);
                            final_headers.push((
                                "content-length".into(),
                                counted_bytes.to_string().into_bytes(),
                            ));
                            let http_resp = HttpResponse {
                                status: resp_status,
                                headers: final_headers,
                                body: Vec::new(),
                            };
                            match serialize_http1_response_with_options(
                                &self.req_method,
                                &http_resp,
                                None,
                                self.keep_alive,
                                self.is_http_1_0,
                            ) {
                                Ok(wire) => {
                                    self.response_status = resp_status;
                                    self.out_state = P3OutgoingPumpState::BufferedWrite {
                                        wire,
                                        written: 0,
                                        write_deadline: Instant::now() + self.write_timeout,
                                        done_w,
                                    };
                                }
                                Err(_) => {
                                    self.set_buffered_error(
                                        500,
                                        "invalid HTTP response headers".to_owned(),
                                        done_w,
                                    );
                                }
                            }
                            return P3OutgoingPumpStep::Progress;
                        }
                        P3TrailersPoll::Pending => {}
                        P3TrailersPoll::Aborted(msg) => {
                            let done_w = reader.done_w.take();
                            self.set_buffered_error(500, msg, done_w);
                            return P3OutgoingPumpStep::Progress;
                        }
                    }
                }
                if progressed {
                    P3OutgoingPumpStep::Progress
                } else {
                    P3OutgoingPumpStep::WaitingForGuest
                }
            }
            P3OutgoingPumpState::BufferedWrite {
                wire,
                written,
                write_deadline,
                done_w,
            } => {
                let mut progressed = false;
                while *written < wire.len() {
                    match self.conn.try_write_nonblocking(&wire[*written..]) {
                        Ok(0) => {
                            return if progressed {
                                P3OutgoingPumpStep::Progress
                            } else {
                                P3OutgoingPumpStep::WouldBlock {
                                    deadline: *write_deadline,
                                }
                            };
                        }
                        Ok(n) => {
                            *written += n;
                            *write_deadline = Instant::now() + self.write_timeout;
                            progressed = true;
                        }
                        Err(_) => {
                            if let Some(dw) = done_w.take() {
                                write_future_reliably_sync(
                                    &self.async_state,
                                    dw,
                                    ComponentVal::err(Some(
                                        HttpErrorCode::ConnectionTerminated.to_val(),
                                    )),
                                );
                            }
                            self.keep_alive = false;
                            self.out_state = P3OutgoingPumpState::Finished { write_failed: true };
                            return P3OutgoingPumpStep::Progress;
                        }
                    }
                }
                match self.conn.try_flush_nonblocking() {
                    Ok(true) => {
                        if let Some(dw) = done_w.take() {
                            write_future_reliably_sync(
                                &self.async_state,
                                dw,
                                ComponentVal::ok(None),
                            );
                        }
                        self.out_state = P3OutgoingPumpState::Finished {
                            write_failed: false,
                        };
                        P3OutgoingPumpStep::Progress
                    }
                    Ok(false) => {
                        if progressed {
                            P3OutgoingPumpStep::Progress
                        } else {
                            P3OutgoingPumpStep::WouldBlock {
                                deadline: *write_deadline,
                            }
                        }
                    }
                    Err(_) => {
                        if let Some(dw) = done_w.take() {
                            write_future_reliably_sync(
                                &self.async_state,
                                dw,
                                ComponentVal::err(Some(
                                    HttpErrorCode::ConnectionTerminated.to_val(),
                                )),
                            );
                        }
                        self.keep_alive = false;
                        self.out_state = P3OutgoingPumpState::Finished { write_failed: true };
                        P3OutgoingPumpStep::Progress
                    }
                }
            }
            P3OutgoingPumpState::Streaming {
                mode,
                reader,
                wire_buf,
                body_bytes_queued,
                final_frame_queued,
                write_deadline,
            } => {
                let mut progressed = false;

                // 1. Pull pending body bytes from guest `stream<u8>` into `wire_buf`.
                if !*final_frame_queued
                    && !reader.body_eof
                    && wire_buf.len() < STREAM_BODY_HIGH_WATER
                {
                    let max_pull = STREAM_BODY_HIGH_WATER.saturating_sub(wire_buf.len());
                    match reader.poll_body_chunk(max_pull, guest_done, cx) {
                        P3OutgoingReadChunk::Bytes(chunk) => {
                            progressed = true;
                            match mode {
                                StreamingResponseMode::Chunked => {
                                    let header = format!("{:x}\r\n", chunk.len());
                                    wire_buf.extend(header.as_bytes());
                                    wire_buf.extend(&chunk);
                                    wire_buf.extend(b"\r\n");
                                    *body_bytes_queued =
                                        body_bytes_queued.saturating_add(chunk.len());
                                }
                                StreamingResponseMode::FixedLength { expected_len } => {
                                    let rem = expected_len.saturating_sub(*body_bytes_queued);
                                    if chunk.len() > rem {
                                        wire_buf.extend(&chunk[..rem]);
                                        *body_bytes_queued = *expected_len;
                                        self.keep_alive = false;
                                        reader.resolve_done_err(&HttpErrorCode::HttpProtocolError);
                                        self.response_error.get_or_insert_with(|| {
                                            "HTTP response body exceeded declared Content-Length"
                                                .to_owned()
                                        });
                                        *final_frame_queued = true;
                                    } else {
                                        wire_buf.extend(&chunk);
                                        *body_bytes_queued =
                                            body_bytes_queued.saturating_add(chunk.len());
                                    }
                                }
                                StreamingResponseMode::RawCloseDelimited => {
                                    wire_buf.extend(&chunk);
                                    *body_bytes_queued =
                                        body_bytes_queued.saturating_add(chunk.len());
                                }
                                StreamingResponseMode::NoBody => {
                                    *body_bytes_queued =
                                        body_bytes_queued.saturating_add(chunk.len());
                                }
                            }
                        }
                        P3OutgoingReadChunk::Eof => {
                            progressed = true;
                        }
                        P3OutgoingReadChunk::Pending => {}
                        P3OutgoingReadChunk::Aborted(msg) => {
                            reader.resolve_done_err(&HttpErrorCode::HttpResponseIncomplete);
                            self.keep_alive = false;
                            self.response_error.get_or_insert(msg);
                            self.out_state = P3OutgoingPumpState::Finished { write_failed: true };
                            return P3OutgoingPumpStep::Progress;
                        }
                    }
                }

                // 2. Once body reaches EOF, await trailers future and enqueue final frame.
                if !*final_frame_queued && reader.body_eof {
                    match reader.poll_trailers(guest_done, cx) {
                        P3TrailersPoll::Ready(trailers) => {
                            progressed = true;
                            match mode {
                                StreamingResponseMode::Chunked => {
                                    let mut term = b"0\r\n".to_vec();
                                    if let Some(tr_list) = trailers {
                                        if validate_trailer_fields(&tr_list).is_err() {
                                            reader.resolve_done_err(
                                                &HttpErrorCode::HttpProtocolError,
                                            );
                                            self.keep_alive = false;
                                            self.response_error.get_or_insert_with(|| {
                                                "prohibited or invalid HTTP response trailers"
                                                    .to_owned()
                                            });
                                            self.out_state = P3OutgoingPumpState::Finished {
                                                write_failed: true,
                                            };
                                            return P3OutgoingPumpStep::Progress;
                                        }
                                        for (k, v) in &tr_list {
                                            term.extend_from_slice(k.as_bytes());
                                            term.extend_from_slice(b": ");
                                            term.extend_from_slice(v);
                                            term.extend_from_slice(b"\r\n");
                                        }
                                    }
                                    term.extend_from_slice(b"\r\n");
                                    wire_buf.extend(&term);
                                    *final_frame_queued = true;
                                }
                                StreamingResponseMode::FixedLength { expected_len } => {
                                    if *body_bytes_queued != *expected_len || trailers.is_some() {
                                        reader.resolve_done_err(&HttpErrorCode::HttpProtocolError);
                                        self.keep_alive = false;
                                        self.response_error.get_or_insert_with(|| {
                                            "HTTP response body length mismatched Content-Length"
                                                .to_owned()
                                        });
                                        self.out_state =
                                            P3OutgoingPumpState::Finished { write_failed: true };
                                        return P3OutgoingPumpStep::Progress;
                                    }
                                    *final_frame_queued = true;
                                }
                                StreamingResponseMode::RawCloseDelimited
                                | StreamingResponseMode::NoBody => {
                                    *final_frame_queued = true;
                                }
                            }
                        }
                        P3TrailersPoll::Pending => {}
                        P3TrailersPoll::Aborted(msg) => {
                            reader.resolve_done_err(&HttpErrorCode::HttpResponseIncomplete);
                            self.keep_alive = false;
                            self.response_error.get_or_insert(msg);
                            self.out_state = P3OutgoingPumpState::Finished { write_failed: true };
                            return P3OutgoingPumpStep::Progress;
                        }
                    }
                }

                // 3. Flush serialized wire bytes onto TCP / TLS socket non-blockingly.
                while !wire_buf.is_empty() {
                    let (front, _) = wire_buf.as_slices();
                    match self.conn.try_write_nonblocking(front) {
                        Ok(0) => {
                            return if progressed {
                                P3OutgoingPumpStep::Progress
                            } else {
                                P3OutgoingPumpStep::WouldBlock {
                                    deadline: *write_deadline,
                                }
                            };
                        }
                        Ok(n) => {
                            wire_buf.drain(..n);
                            *write_deadline = Instant::now() + self.write_timeout;
                            progressed = true;
                        }
                        Err(e) => {
                            reader.resolve_done_err(&HttpErrorCode::ConnectionTerminated);
                            self.keep_alive = false;
                            self.response_error
                                .get_or_insert_with(|| format!("HTTP socket write failed: {e}"));
                            self.out_state = P3OutgoingPumpState::Finished { write_failed: true };
                            return P3OutgoingPumpStep::Progress;
                        }
                    }
                }

                // 4. Flush TLS records and complete transmission once final frame has flushed.
                match self.conn.try_flush_nonblocking() {
                    Ok(true) => {
                        if *final_frame_queued {
                            reader.resolve_done_ok();
                            self.out_state = P3OutgoingPumpState::Finished {
                                write_failed: false,
                            };
                            return P3OutgoingPumpStep::Progress;
                        }
                        if progressed {
                            P3OutgoingPumpStep::Progress
                        } else {
                            P3OutgoingPumpStep::WaitingForGuest
                        }
                    }
                    Ok(false) => {
                        if progressed {
                            P3OutgoingPumpStep::Progress
                        } else {
                            P3OutgoingPumpStep::WouldBlock {
                                deadline: *write_deadline,
                            }
                        }
                    }
                    Err(e) => {
                        reader.resolve_done_err(&HttpErrorCode::ConnectionTerminated);
                        self.keep_alive = false;
                        self.response_error
                            .get_or_insert_with(|| format!("HTTP socket flush failed: {e}"));
                        self.out_state = P3OutgoingPumpState::Finished { write_failed: true };
                        P3OutgoingPumpStep::Progress
                    }
                }
            }
            P3OutgoingPumpState::Finished { .. } => P3OutgoingPumpStep::Done,
        }
    }

    fn fail_outgoing_if_timed_out(&mut self, now: Instant) -> bool {
        match &mut self.out_state {
            P3OutgoingPumpState::Streaming {
                reader,
                write_deadline,
                ..
            } if now >= *write_deadline => {
                reader.resolve_done_err(&HttpErrorCode::ConnectionWriteTimeout);
                self.keep_alive = false;
                self.response_error
                    .get_or_insert_with(|| "http connection write timed out".to_owned());
                self.out_state = P3OutgoingPumpState::Finished { write_failed: true };
                true
            }
            P3OutgoingPumpState::BufferedWrite {
                write_deadline,
                done_w,
                ..
            } if now >= *write_deadline => {
                if let Some(dw) = done_w.take() {
                    write_future_reliably_sync(
                        &self.async_state,
                        dw,
                        ComponentVal::err(Some(HttpErrorCode::ConnectionWriteTimeout.to_val())),
                    );
                }
                self.keep_alive = false;
                self.response_error
                    .get_or_insert_with(|| "http connection write timed out".to_owned());
                self.out_state = P3OutgoingPumpState::Finished { write_failed: true };
                true
            }
            _ => false,
        }
    }
}

impl Future for DriveP3ExchangeFuture<'_> {
    type Output = P3ExchangeOutcome;

    fn poll(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
        let this = self.get_mut();
        this.io_guard = None;

        if let Some(inc) = &this.incoming_state {
            inc.set_pump_waker(cx.waker());
        }

        loop {
            let mut made_progress = false;
            let mut need_socket_read = false;
            let mut need_socket_write = false;
            let mut earliest_deadline: Option<Instant> = None;

            // 1. Pump incoming request body from TCP/TLS socket into bounded channel and guest stream.
            if !this.incoming_decoder.is_done() && this.incoming_feeder.needs_source_pump() {
                let sink = this.incoming_state.as_deref();
                match this.incoming_decoder.step(this.conn, sink, None) {
                    IncomingPumpStep::Progress => {
                        if let Some(paused_at) = this.incoming_backpressured_since.take() {
                            this.incoming_read_deadline +=
                                Instant::now().saturating_duration_since(paused_at);
                        }
                        made_progress = true;
                    }
                    IncomingPumpStep::Backpressured => {
                        this.incoming_backpressured_since
                            .get_or_insert_with(Instant::now);
                    }
                    IncomingPumpStep::WouldBlock {
                        want_read,
                        want_write,
                    } => {
                        if let Some(paused_at) = this.incoming_backpressured_since.take() {
                            this.incoming_read_deadline +=
                                Instant::now().saturating_duration_since(paused_at);
                        }
                        need_socket_read |= want_read;
                        need_socket_write |= want_write;
                        earliest_deadline =
                            min_instant(earliest_deadline, Some(this.incoming_read_deadline));
                    }
                    IncomingPumpStep::Failed(err) => {
                        this.incoming_backpressured_since = None;
                        this.incoming_error = Some(err.clone());
                        this.keep_alive = false;
                        if let Some(inc) = &this.incoming_state {
                            inc.fail(err);
                        }
                        this.incoming_decoder = IncomingBodyDecoder::Done;
                        made_progress = true;
                    }
                }
            }

            if !this.incoming_feeder.is_done() {
                let inc_ref = this.incoming_state.as_deref();
                match this.incoming_feeder.step(inc_ref, cx) {
                    P3IncomingFeedStep::Progress | P3IncomingFeedStep::Done => {
                        made_progress = true;
                    }
                    P3IncomingFeedStep::Backpressured => {
                        this.incoming_backpressured_since
                            .get_or_insert_with(Instant::now);
                    }
                    P3IncomingFeedStep::Idle => {}
                }
            }

            // 2. Poll the managed guest fiber future.
            if let Some(mut gf) = this.guest_fut.take() {
                match gf.as_mut().poll(cx) {
                    Poll::Ready(res) => {
                        this.guest_result = Some(res);
                        made_progress = true;
                    }
                    Poll::Pending => {
                        this.guest_fut = Some(gf);
                    }
                }
            }

            // 3. Begin sending response as soon as `task.return(Ok(resp))` fires or guest exits.
            let guest_done = this.guest_fut.is_none();
            if matches!(this.out_state, P3OutgoingPumpState::WaitingForResponse) {
                if this.try_begin_outgoing_response(guest_done) {
                    made_progress = true;
                }
            } else if guest_done && let Some(res) = this.guest_result.take() {
                match res {
                    Ok(val) => {
                        let _ = extract_p3_response_from_result(&this.resources, this.resp_ty, val);
                    }
                    Err(e) => {
                        this.response_error.get_or_insert_with(|| e.to_string());
                    }
                }
            }

            // 4. Pump outgoing response bytes (headers + live streaming chunks + trailers) to socket.
            match this.step_outgoing_response(guest_done, cx) {
                P3OutgoingPumpStep::Progress => made_progress = true,
                P3OutgoingPumpStep::WaitingForGuest | P3OutgoingPumpStep::Done => {}
                P3OutgoingPumpStep::WouldBlock { deadline } => {
                    need_socket_write = true;
                    earliest_deadline = min_instant(earliest_deadline, Some(deadline));
                }
            }

            // 5. Complete exchange once both guest fiber and response flushing finish.
            let out_done = matches!(this.out_state, P3OutgoingPumpState::Finished { .. });
            if guest_done && out_done {
                this.timer.cancel();
                this.io_guard = None;
                let write_failed = matches!(
                    this.out_state,
                    P3OutgoingPumpState::Finished { write_failed: true }
                );
                let mut error = this.response_error.take();
                if error.is_none()
                    && let Some(Err(ref e)) = this.guest_result
                {
                    error = Some(e.to_string());
                }
                if error.is_none() && write_failed {
                    error = Some("HTTP response transmission failed".to_owned());
                }
                return Poll::Ready(P3ExchangeOutcome {
                    keep_alive: this.keep_alive && !write_failed,
                    write_failed,
                    status: this.response_status,
                    error,
                    remaining_decoder: std::mem::replace(
                        &mut this.incoming_decoder,
                        IncomingBodyDecoder::Done,
                    ),
                });
            }

            if made_progress {
                continue;
            }

            // 6. Enforce deadlines and register combined OS reactor interest.
            let now = Instant::now();
            if let Some(dl) = earliest_deadline
                && now >= dl
            {
                if !this.incoming_decoder.is_done() && now >= this.incoming_read_deadline {
                    this.incoming_error = Some(HttpErrorCode::ConnectionReadTimeout);
                    this.keep_alive = false;
                    if let Some(inc) = &this.incoming_state {
                        inc.fail(HttpErrorCode::ConnectionReadTimeout);
                    }
                    this.incoming_decoder = IncomingBodyDecoder::Done;
                    continue;
                }
                if this.fail_outgoing_if_timed_out(now) {
                    continue;
                }
            }

            let interest = match (need_socket_read, need_socket_write) {
                (true, true) => Some(ReactorInterest::READABLE | ReactorInterest::WRITABLE),
                (true, false) => Some(ReactorInterest::READABLE),
                (false, true) => Some(ReactorInterest::WRITABLE),
                (false, false) => None,
            };

            let mut wake_at = earliest_deadline;
            if let Some(int) = interest {
                if let Some(Ok(guard)) = this.conn.register_reactor(int, cx) {
                    this.io_guard = Some(guard);
                } else {
                    wake_at = min_instant(wake_at, Some(now + Duration::from_millis(5)));
                }
            }
            if let Some(dl) = wake_at {
                this.timer.arm(cx, dl);
            } else {
                this.timer.cancel();
            }
            return Poll::Pending;
        }
    }
}

fn prelink_p3_http_component(
    engine: &AotEngine,
    component: &NativeComponent,
    config: &HttpServerConfig,
) -> Result<(NativeComponentInstancePre<WasiHostCtx>, WasiP3Types)> {
    let mut linker: NativeComponentLinker<WasiHostCtx> = NativeComponentLinker::new(engine);
    let wasi_cfg = config.wasi_config.clone().with_async_io(true);
    let types = add_wasi_p3_with_config_to_linker(&mut linker, wasi_cfg, |ctx| ctx)?;
    let instance_pre = linker.instantiate_pre(component)?;
    Ok((instance_pre, types))
}

/// Runs a non-blocking, OS-reactor-driven streaming HTTP/1.1 & HTTPS server for WASI Preview 3
/// (`wasi:http/handler@0.3.0` / `0.3.*`) components on `listener`.
///
/// Scales across [`HttpServerConfig::workers`] independent [`AsyncComponentRuntime`] threads
/// (using a dedicated single-listener `OsReactor` acceptor on Windows), pre-links the component
/// once per worker via [`NativeComponentInstancePre`], streams incoming request bodies and
/// outgoing response chunks + trailers bidirectionally over native WASI `0.3.0` `stream<u8>` and
/// `future<result<option<fields>, error-code>>`, and supports TLS 1.3 (`--features tls`),
/// Keep-Alive, `HEAD` body suppression, `max_fuel`, `epoch_timeout`, `shutdown_timeout` draining,
/// and [`crate::HttpRequestMetrics`] telemetry.
pub fn serve_wasi_p3_http<F>(
    engine: &AotEngine,
    component: &NativeComponent,
    listener: TcpListener,
    config: HttpServerConfig,
    make_ctx: F,
) -> Result<()>
where
    F: Fn() -> WasiHostCtx + Sync,
{
    serve_wasi_p3_http_fallible(engine, component, listener, config, || Ok(make_ctx()))
}

/// Fallible variant of [`serve_wasi_p3_http`] whose `make_ctx` closure may return `Err` (for
/// example, when reopening configured `--dir`/`--ro-dir` preopens fails); failed context creation
/// responds with HTTP `500` instead of invoking the component with missing capabilities.
pub fn serve_wasi_p3_http_fallible<F>(
    engine: &AotEngine,
    component: &NativeComponent,
    listener: TcpListener,
    config: HttpServerConfig,
    make_ctx: F,
) -> Result<()>
where
    F: Fn() -> Result<WasiHostCtx> + Sync,
{
    validate_server_config_on_engine(engine, &config)?;
    // Pre-link worker 0 upfront so mismatched imports fail fast before spawning workers or
    // accepting connections.
    let worker0_pre = Mutex::new(Some(prelink_p3_http_component(engine, component, &config)?));

    run_http_server_workers(
        engine,
        listener,
        &config,
        |worker_idx, accept_source, tls_cfg, coordinator, worker_max_conns, epoch_ticker| {
            let (instance_pre, types) = if worker_idx == 0 {
                match worker0_pre.lock().unwrap_or_else(|e| e.into_inner()).take() {
                    Some(pre) => pre,
                    None => prelink_p3_http_component(engine, component, &config)?,
                }
            } else {
                prelink_p3_http_component(engine, component, &config)?
            };
            run_p3_http_worker(
                worker_idx,
                engine,
                &instance_pre,
                types,
                accept_source,
                &config,
                tls_cfg,
                &make_ctx,
                coordinator,
                worker_max_conns,
                epoch_ticker,
            )
        },
    )
}

#[derive(Clone, Copy)]
struct CachedP3Handler {
    req_ty: ResourceTypeId,
    resp_ty: ResourceTypeId,
    fields_ty: Option<ResourceTypeId>,
}

#[allow(clippy::type_complexity)]
fn resolve_p3_http_handler_cached<T>(
    instance: &NativeComponentInstance<T>,
    types: WasiP3Types,
    cache: &Cell<Option<CachedP3Handler>>,
) -> Result<(
    NativeComponentFunc<T>,
    ResourceTypeId,
    ResourceTypeId,
    Option<ResourceTypeId>,
)> {
    if let Some(c) = cache.get() {
        let iface = instance.get_instance(WASI_P3_HTTP_HANDLER)?;
        let handle_fn = iface.get_func("handle").ok_or_else(|| {
            component_err(ComponentError::link(format!(
                "missing 'handle' function on exported interface '{WASI_P3_HTTP_HANDLER}'"
            )))
        })?;
        return Ok((handle_fn.clone(), c.req_ty, c.resp_ty, c.fields_ty));
    }
    let quad = resolve_p3_http_handler_func(instance, Some(types))?;
    cache.set(Some(CachedP3Handler {
        req_ty: quad.1,
        resp_ty: quad.2,
        fields_ty: quad.3,
    }));
    Ok(quad)
}

#[allow(clippy::too_many_arguments)]
fn run_p3_http_worker<F>(
    worker_idx: usize,
    engine: &AotEngine,
    instance_pre: &NativeComponentInstancePre<WasiHostCtx>,
    types: WasiP3Types,
    accept_source: WorkerAcceptSource,
    config: &HttpServerConfig,
    tls_cfg: Option<&SharedTlsServerConfig>,
    make_ctx: &F,
    coordinator: Arc<SharedServerCoordinator>,
    worker_max_conns: usize,
    epoch_ticker: Option<&ServerEpochTicker>,
) -> Result<()>
where
    F: Fn() -> Result<WasiHostCtx>,
{
    let ctrl = ServerControl::for_worker(coordinator, worker_idx, worker_max_conns);
    let handler_cache: Rc<Cell<Option<CachedP3Handler>>> = Rc::new(Cell::new(None));
    let rt = AsyncComponentRuntime::new();

    rt.run_local_set(|spawner| {
        let ctrl_root = Rc::clone(&ctrl);
        let worker_handler_cache = Rc::clone(&handler_cache);
        Box::pin(async move {
            let mut accept_source = Some(accept_source);
            let mut accept_err: Option<io::Error> = None;
            loop {
                let source_ref = accept_source.as_ref().expect("accept source present");
                match (AsyncAcceptFuture {
                    source: source_ref,
                    ctrl: &ctrl_root,
                    io_guard: None,
                    timer: TimerRegistration::new(),
                })
                .await
                {
                    Ok(Some(stream)) => {
                        let _ = stream.set_nonblocking(true);
                        let _ = stream.set_nodelay(true);
                        let conn_ctrl = Rc::clone(&ctrl_root);
                        let conn_cache = Rc::clone(&worker_handler_cache);
                        let conn_guard = ActiveConnGuard::new(Rc::clone(&conn_ctrl), source_ref);
                        let conn_tls = tls_cfg.cloned();
                        spawner.spawn(async move {
                            let _guard = conn_guard;
                            drive_p3_http_connection_async(
                                engine,
                                instance_pre,
                                types,
                                stream,
                                config,
                                conn_tls.as_ref(),
                                make_ctx,
                                conn_ctrl,
                                epoch_ticker,
                                conn_cache,
                            )
                            .await;
                        });
                    }
                    Ok(None) => break,
                    Err(e) => {
                        accept_err = Some(e);
                        ctrl_root.notify_stop();
                        break;
                    }
                }
            }

            drop(accept_source.take());

            AsyncDrainConnectionsFuture {
                ctrl: &ctrl_root,
                deadline: Instant::now() + config.shutdown_timeout,
                timer: TimerRegistration::new(),
            }
            .await;

            if let Some(e) = accept_err {
                return Err(component_err(ComponentError::canon(format!(
                    "HTTP listener accept failed: {e}"
                ))));
            }
            Ok(())
        })
    })
}

enum P3H2OutgoingPumpState {
    WaitingForResponse {
        resp_sender: Option<H2ResponseSender>,
    },
    BufferedBody {
        body_sender: Option<H2BodySender>,
        remaining: Vec<u8>,
        offset: usize,
        trailers: Option<Vec<H2Header>>,
        done_w: Option<u32>,
    },
    Streaming {
        body_sender: Option<H2BodySender>,
        reader: Box<P3OutgoingReader>,
        no_body: bool,
        expected_content_length: Option<u64>,
        bytes_sent: u64,
        pending_chunk: Option<Vec<u8>>,
    },
    WaitingFlush {
        completion: H2SendCompletion,
        done_w: Option<u32>,
    },
    Finished {
        write_failed: bool,
    },
}

struct P3H2ExchangeOutcome {
    status: u16,
    bytes_in: u64,
    bytes_out: u64,
    error: Option<String>,
}

struct DriveP3H2ExchangeFuture<'a> {
    guest_fut: Option<P3GuestCallFuture<'a>>,
    guest_result: Option<Result<Option<ComponentVal>>>,
    resources: Arc<Mutex<ResourceTable>>,
    async_state: Arc<Mutex<AsyncStateTable>>,
    resp_ty: ResourceTypeId,
    handler_async_instance_id: Option<u64>,
    incoming_pump: H2IncomingPump,
    incoming_state: Option<Arc<StreamingIncomingBodyState>>,
    incoming_feeder: P3IncomingBodyFeeder,
    incoming_error: Option<HttpErrorCode>,
    out_state: P3H2OutgoingPumpState,
    req_method: String,
    max_body_bytes: usize,
    max_headers: usize,
    max_header_bytes: usize,
    response_status: u16,
    response_error: Option<String>,
    header_bytes_in: u64,
    bytes_out: u64,
}

impl Drop for DriveP3H2ExchangeFuture<'_> {
    fn drop(&mut self) {
        let done_w = match &mut self.out_state {
            P3H2OutgoingPumpState::BufferedBody { done_w, .. }
            | P3H2OutgoingPumpState::WaitingFlush { done_w, .. } => done_w.take(),
            _ => None,
        };
        if let Some(dw) = done_w {
            write_future_reliably_sync(
                &self.async_state,
                dw,
                ComponentVal::err(Some(HttpErrorCode::ConnectionTerminated.to_val())),
            );
        }
    }
}

impl DriveP3H2ExchangeFuture<'_> {
    fn incoming_error_response(&self) -> Option<(u16, &'static str)> {
        match self.incoming_error.as_ref()? {
            HttpErrorCode::HttpRequestBodySize(_) => Some((413, "Payload Too Large")),
            HttpErrorCode::HttpProtocolError
            | HttpErrorCode::HttpResponseIncomplete
            | HttpErrorCode::HttpResponseTrailerSectionSize(_) => Some((400, "Bad Request")),
            _ => None,
        }
    }

    fn start_error_response(
        &mut self,
        resp_sender: H2ResponseSender,
        status: u16,
        msg: String,
        done_w: Option<u32>,
    ) {
        if let Some(dw) = done_w {
            write_future_reliably_sync(
                &self.async_state,
                dw,
                ComponentVal::err(Some(HttpErrorCode::HttpProtocolError.to_val())),
            );
        }
        self.response_status = status;
        self.response_error = Some(msg.clone());
        let (pending, est_bytes) =
            send_h2_error_response_sync(resp_sender, &self.req_method, status, &msg);
        self.bytes_out = self.bytes_out.saturating_add(est_bytes);
        if let Some((sender, body)) = pending {
            self.out_state = P3H2OutgoingPumpState::BufferedBody {
                body_sender: Some(sender),
                remaining: body,
                offset: 0,
                trailers: None,
                done_w: None,
            };
        } else {
            self.out_state = P3H2OutgoingPumpState::Finished {
                write_failed: false,
            };
        }
    }

    fn try_begin_outgoing_response(&mut self, guest_done: bool) -> bool {
        let early = if !guest_done {
            try_take_early_task_return_response(
                &self.async_state,
                &self.resources,
                self.handler_async_instance_id,
                self.resp_ty,
            )
        } else {
            None
        };
        if early.is_none() && !guest_done {
            return false;
        }
        let P3H2OutgoingPumpState::WaitingForResponse { resp_sender } = &mut self.out_state else {
            return false;
        };
        let Some(resp_sender) = resp_sender.take() else {
            return false;
        };

        if let Some((status, msg)) = self.incoming_error_response() {
            if let Some(resp) = early {
                drop(P3OutgoingReader::from_extracted(
                    Arc::clone(&self.async_state),
                    Arc::clone(&self.resources),
                    resp,
                    self.max_body_bytes,
                    self.max_headers,
                    self.max_header_bytes,
                ));
            }
            if guest_done
                && let Some(Ok(val)) = self.guest_result.take()
                && let Ok(Some(resp)) =
                    extract_p3_response_from_result(&self.resources, self.resp_ty, val)
            {
                drop(P3OutgoingReader::from_extracted(
                    Arc::clone(&self.async_state),
                    Arc::clone(&self.resources),
                    resp,
                    self.max_body_bytes,
                    self.max_headers,
                    self.max_header_bytes,
                ));
            }
            self.start_error_response(resp_sender, status, msg.to_owned(), None);
            return true;
        }

        let mut resp = if let Some(r) = early {
            r
        } else {
            match self.guest_result.take() {
                Some(Ok(val)) => {
                    match extract_p3_response_from_result(&self.resources, self.resp_ty, val) {
                        Ok(Some(r)) => r,
                        Ok(None) => {
                            self.start_error_response(
                                resp_sender,
                                500,
                                "component error: response handle already consumed".to_owned(),
                                None,
                            );
                            return true;
                        }
                        Err(msg) => {
                            self.start_error_response(
                                resp_sender,
                                500,
                                format!("component error: {msg}"),
                                None,
                            );
                            return true;
                        }
                    }
                }
                Some(Err(e)) => {
                    self.start_error_response(
                        resp_sender,
                        500,
                        format!("component error: {e}"),
                        None,
                    );
                    return true;
                }
                None => {
                    self.start_error_response(
                        resp_sender,
                        500,
                        "component error: wasi:http/handler@0.3.0::handle exited without result"
                            .to_owned(),
                        None,
                    );
                    return true;
                }
            }
        };

        let status = resp.status;
        let raw_headers = std::mem::take(&mut resp.headers);
        let mut reader = P3OutgoingReader::from_extracted(
            Arc::clone(&self.async_state),
            Arc::clone(&self.resources),
            resp,
            self.max_body_bytes,
            self.max_headers,
            self.max_header_bytes,
        );

        if !(200..=599).contains(&status) {
            let done_w = reader.done_w.take();
            drop(reader);
            self.start_error_response(
                resp_sender,
                500,
                format!("invalid informational/final HTTP response status: {status}"),
                done_w,
            );
            return true;
        }

        let valid_headers =
            match validate_p3_headers(raw_headers, self.max_headers, self.max_header_bytes) {
                Ok(h) => h,
                Err(msg) => {
                    let done_w = reader.done_w.take();
                    drop(reader);
                    self.start_error_response(resp_sender, 500, msg.to_owned(), done_w);
                    return true;
                }
            };

        let is_204 = status == 204;
        let is_304 = status == 304;
        let is_head = self.req_method == "HEAD";
        let no_body = is_head || is_204 || is_304;

        let mut h2_headers = match sanitize_wasi_headers_for_h2(&valid_headers, false, is_204) {
            Ok(h) => h,
            Err(msg) => {
                let done_w = reader.done_w.take();
                drop(reader);
                self.start_error_response(resp_sender, 500, msg.to_owned(), done_w);
                return true;
            }
        };
        let declared_cl = match parse_explicit_content_length_from_h2(&h2_headers) {
            Ok(cl) => cl,
            Err(msg) => {
                let done_w = reader.done_w.take();
                drop(reader);
                self.start_error_response(resp_sender, 500, msg.to_owned(), done_w);
                return true;
            }
        };

        // Fast buffered path: guest already returned and all body bytes + trailers are ready.
        if guest_done && let Some(drained) = reader.try_drain_all_immediate() {
            let done_w = reader.done_w.take();
            match drained {
                Ok((body, trailers)) => {
                    if !no_body
                        && let Some(expected) = declared_cl
                        && body.len() as u64 != expected
                    {
                        self.start_error_response(
                            resp_sender,
                            500,
                            format!(
                                "response body length ({}) mismatched declared content-length ({expected})",
                                body.len()
                            ),
                            done_w,
                        );
                        return true;
                    }
                    if is_head
                        && !is_204
                        && !is_304
                        && !DriveP3ExchangeFuture::has_explicit_valid_content_length(&valid_headers)
                    {
                        h2_headers.push(H2Header::new(
                            "content-length",
                            body.len().to_string().into_bytes(),
                        ));
                    }
                    let h2_trailers = if no_body {
                        None
                    } else if let Some(tr) = trailers.filter(|t| !t.is_empty()) {
                        match sanitize_wasi_trailers_for_h2(&tr) {
                            Ok(valid) => Some(valid),
                            Err(msg) => {
                                self.start_error_response(resp_sender, 500, msg.to_owned(), done_w);
                                return true;
                            }
                        }
                    } else {
                        None
                    };
                    let body_to_send = if no_body { Vec::new() } else { body };
                    let end_stream = no_body || (body_to_send.is_empty() && h2_trailers.is_none());
                    let head_bytes = h2_headers_byte_size(&h2_headers).saturating_add(16);
                    match resp_sender.send_response(H2ResponseHead {
                        status,
                        headers: h2_headers,
                        end_stream,
                    }) {
                        Ok(sender) => {
                            self.response_status = status;
                            self.bytes_out = self.bytes_out.saturating_add(head_bytes);
                            if end_stream {
                                let completion = sender.completion_handle();
                                if let Err(e) = sender.finish_sync(None) {
                                    if let Some(dw) = done_w {
                                        write_future_reliably_sync(
                                            &self.async_state,
                                            dw,
                                            ComponentVal::err(Some(
                                                HttpErrorCode::ConnectionTerminated.to_val(),
                                            )),
                                        );
                                    }
                                    self.response_error.get_or_insert_with(|| e.to_string());
                                    self.out_state =
                                        P3H2OutgoingPumpState::Finished { write_failed: true };
                                } else {
                                    self.out_state =
                                        P3H2OutgoingPumpState::WaitingFlush { completion, done_w };
                                }
                            } else {
                                self.out_state = P3H2OutgoingPumpState::BufferedBody {
                                    body_sender: Some(sender),
                                    remaining: body_to_send,
                                    offset: 0,
                                    trailers: h2_trailers,
                                    done_w,
                                };
                            }
                        }
                        Err(e) => {
                            if let Some(dw) = done_w {
                                write_future_reliably_sync(
                                    &self.async_state,
                                    dw,
                                    ComponentVal::err(Some(
                                        HttpErrorCode::ConnectionTerminated.to_val(),
                                    )),
                                );
                            }
                            self.response_status = status;
                            self.response_error = Some(e.to_string());
                            self.out_state = P3H2OutgoingPumpState::Finished { write_failed: true };
                        }
                    }
                }
                Err(msg) => {
                    self.start_error_response(resp_sender, 500, msg, done_w);
                }
            }
            return true;
        }

        // Live streaming path: commit HTTP/2 HEADERS immediately and stream guest `stream<u8>` +
        // trailers live into HTTP/2 DATA + trailing HEADERS!
        let head_bytes = h2_headers_byte_size(&h2_headers).saturating_add(16);
        match resp_sender.send_response(H2ResponseHead {
            status,
            headers: h2_headers,
            end_stream: no_body,
        }) {
            Ok(sender) => {
                self.response_status = status;
                self.bytes_out = self.bytes_out.saturating_add(head_bytes);
                self.out_state = P3H2OutgoingPumpState::Streaming {
                    body_sender: Some(sender),
                    reader: Box::new(reader),
                    no_body,
                    expected_content_length: if no_body { None } else { declared_cl },
                    bytes_sent: 0,
                    pending_chunk: None,
                };
            }
            Err(e) => {
                reader.resolve_done_err(&HttpErrorCode::ConnectionTerminated);
                self.response_status = status;
                self.response_error = Some(e.to_string());
                self.out_state = P3H2OutgoingPumpState::Finished { write_failed: true };
            }
        }
        true
    }

    fn step_outgoing_response(&mut self, guest_done: bool, cx: &Context<'_>) -> bool {
        let mut progressed = false;
        match &mut self.out_state {
            P3H2OutgoingPumpState::WaitingForResponse { .. }
            | P3H2OutgoingPumpState::Finished { .. } => {}
            P3H2OutgoingPumpState::BufferedBody {
                body_sender,
                remaining,
                offset,
                trailers,
                done_w,
            } => {
                while *offset < remaining.len() {
                    let Some(sender) = body_sender.as_mut() else {
                        break;
                    };
                    let end = (*offset + 16_384).min(remaining.len());
                    let slice = remaining[*offset..end].to_vec();
                    match sender.try_push_data_or_register(cx, slice) {
                        Ok(None) => {
                            let sent = end - *offset;
                            *offset = end;
                            self.bytes_out = self.bytes_out.saturating_add(sent as u64);
                            progressed = true;
                        }
                        Ok(Some(_)) => break,
                        Err(e) => {
                            if let Some(dw) = done_w.take() {
                                write_future_reliably_sync(
                                    &self.async_state,
                                    dw,
                                    ComponentVal::err(Some(
                                        HttpErrorCode::ConnectionTerminated.to_val(),
                                    )),
                                );
                            }
                            self.response_error.get_or_insert_with(|| e.to_string());
                            self.out_state = P3H2OutgoingPumpState::Finished { write_failed: true };
                            return true;
                        }
                    }
                }
                if *offset >= remaining.len() {
                    let tr = trailers.take();
                    if let Some(ref tr_list) = tr {
                        self.bytes_out =
                            self.bytes_out.saturating_add(h2_headers_byte_size(tr_list));
                    }
                    let dw = done_w.take();
                    if let Some(sender) = body_sender.take() {
                        let completion = sender.completion_handle();
                        if let Err(e) = sender.finish_sync(tr) {
                            if let Some(dw) = dw {
                                write_future_reliably_sync(
                                    &self.async_state,
                                    dw,
                                    ComponentVal::err(Some(
                                        HttpErrorCode::ConnectionTerminated.to_val(),
                                    )),
                                );
                            }
                            self.response_error.get_or_insert_with(|| e.to_string());
                            self.out_state = P3H2OutgoingPumpState::Finished { write_failed: true };
                        } else {
                            self.out_state = P3H2OutgoingPumpState::WaitingFlush {
                                completion,
                                done_w: dw,
                            };
                        }
                    } else {
                        if let Some(dw) = dw {
                            write_future_reliably_sync(
                                &self.async_state,
                                dw,
                                ComponentVal::ok(None),
                            );
                        }
                        self.out_state = P3H2OutgoingPumpState::Finished {
                            write_failed: false,
                        };
                    }
                    return true;
                }
            }
            P3H2OutgoingPumpState::Streaming {
                body_sender,
                reader,
                no_body,
                expected_content_length,
                bytes_sent,
                pending_chunk,
            } => {
                if let Some(chunk) = pending_chunk.take()
                    && let Some(sender) = body_sender.as_mut()
                {
                    let len = chunk.len();
                    if let Some(expected) = *expected_content_length
                        && bytes_sent.saturating_add(len as u64) > expected
                    {
                        let msg = format!(
                            "streaming response body exceeded declared content-length ({expected})"
                        );
                        reader.resolve_done_err(&HttpErrorCode::HttpProtocolError);
                        if let Some(s) = body_sender.take() {
                            s.abort(H2ErrorCode::InternalError);
                        }
                        self.response_error.get_or_insert(msg);
                        self.out_state = P3H2OutgoingPumpState::Finished { write_failed: true };
                        return true;
                    }
                    match sender.try_push_data_or_register(cx, chunk) {
                        Ok(None) => {
                            *bytes_sent = bytes_sent.saturating_add(len as u64);
                            self.bytes_out = self.bytes_out.saturating_add(len as u64);
                            progressed = true;
                        }
                        Ok(Some(ch)) => {
                            *pending_chunk = Some(ch);
                        }
                        Err(e) => {
                            reader.resolve_done_err(&HttpErrorCode::ConnectionTerminated);
                            self.response_error.get_or_insert_with(|| e.to_string());
                            self.out_state = P3H2OutgoingPumpState::Finished { write_failed: true };
                            return true;
                        }
                    }
                }

                while pending_chunk.is_none() && !reader.body_eof {
                    match reader.poll_body_chunk(16_384, guest_done, cx) {
                        P3OutgoingReadChunk::Bytes(chunk) => {
                            if *no_body {
                                progressed = true;
                                continue;
                            }
                            let len = chunk.len();
                            if let Some(expected) = *expected_content_length
                                && bytes_sent.saturating_add(len as u64) > expected
                            {
                                let msg = format!(
                                    "streaming response body exceeded declared content-length ({expected})"
                                );
                                reader.resolve_done_err(&HttpErrorCode::HttpProtocolError);
                                if let Some(s) = body_sender.take() {
                                    s.abort(H2ErrorCode::InternalError);
                                }
                                self.response_error.get_or_insert(msg);
                                self.out_state =
                                    P3H2OutgoingPumpState::Finished { write_failed: true };
                                return true;
                            }
                            if let Some(sender) = body_sender.as_mut() {
                                match sender.try_push_data_or_register(cx, chunk) {
                                    Ok(None) => {
                                        *bytes_sent = bytes_sent.saturating_add(len as u64);
                                        self.bytes_out = self.bytes_out.saturating_add(len as u64);
                                        progressed = true;
                                    }
                                    Ok(Some(ch)) => {
                                        *pending_chunk = Some(ch);
                                        break;
                                    }
                                    Err(e) => {
                                        reader
                                            .resolve_done_err(&HttpErrorCode::ConnectionTerminated);
                                        self.response_error.get_or_insert_with(|| e.to_string());
                                        self.out_state =
                                            P3H2OutgoingPumpState::Finished { write_failed: true };
                                        return true;
                                    }
                                }
                            }
                        }
                        P3OutgoingReadChunk::Eof => {
                            progressed = true;
                            break;
                        }
                        P3OutgoingReadChunk::Pending => break,
                        P3OutgoingReadChunk::Aborted(msg) => {
                            reader.resolve_done_err(&HttpErrorCode::HttpResponseIncomplete);
                            if let Some(sender) = body_sender.take() {
                                sender.abort(H2ErrorCode::InternalError);
                            }
                            self.response_error.get_or_insert(msg);
                            self.out_state = P3H2OutgoingPumpState::Finished { write_failed: true };
                            return true;
                        }
                    }
                }

                if pending_chunk.is_none() && reader.body_eof {
                    match reader.poll_trailers(guest_done, cx) {
                        P3TrailersPoll::Ready(tr_opt) => {
                            if let Some(expected) = *expected_content_length
                                && *bytes_sent != expected
                            {
                                let msg = format!(
                                    "streaming response body length ({}) mismatched declared content-length ({expected})",
                                    *bytes_sent
                                );
                                reader.resolve_done_err(&HttpErrorCode::HttpProtocolError);
                                if let Some(sender) = body_sender.take() {
                                    sender.abort(H2ErrorCode::InternalError);
                                }
                                self.response_error.get_or_insert(msg);
                                self.out_state =
                                    P3H2OutgoingPumpState::Finished { write_failed: true };
                                return true;
                            }
                            let h2_trailers = if *no_body {
                                None
                            } else if let Some(tr) = tr_opt.filter(|t| !t.is_empty()) {
                                match sanitize_wasi_trailers_for_h2(&tr) {
                                    Ok(valid) => {
                                        self.bytes_out = self
                                            .bytes_out
                                            .saturating_add(h2_headers_byte_size(&valid));
                                        Some(valid)
                                    }
                                    Err(msg) => {
                                        reader.resolve_done_err(&HttpErrorCode::HttpProtocolError);
                                        if let Some(sender) = body_sender.take() {
                                            sender.abort(H2ErrorCode::InternalError);
                                        }
                                        self.response_error.get_or_insert_with(|| msg.to_owned());
                                        self.out_state =
                                            P3H2OutgoingPumpState::Finished { write_failed: true };
                                        return true;
                                    }
                                }
                            } else {
                                None
                            };
                            let dw = reader.done_w.take();
                            if let Some(sender) = body_sender.take() {
                                let completion = sender.completion_handle();
                                if let Err(e) = sender.finish_sync(h2_trailers) {
                                    if let Some(dw) = dw {
                                        write_future_reliably_sync(
                                            &self.async_state,
                                            dw,
                                            ComponentVal::err(Some(
                                                HttpErrorCode::ConnectionTerminated.to_val(),
                                            )),
                                        );
                                    }
                                    self.response_error.get_or_insert_with(|| e.to_string());
                                    self.out_state =
                                        P3H2OutgoingPumpState::Finished { write_failed: true };
                                } else {
                                    self.out_state = P3H2OutgoingPumpState::WaitingFlush {
                                        completion,
                                        done_w: dw,
                                    };
                                }
                            } else {
                                if let Some(dw) = dw {
                                    write_future_reliably_sync(
                                        &self.async_state,
                                        dw,
                                        ComponentVal::ok(None),
                                    );
                                }
                                self.out_state = P3H2OutgoingPumpState::Finished {
                                    write_failed: false,
                                };
                            }
                            return true;
                        }
                        P3TrailersPoll::Pending => {}
                        P3TrailersPoll::Aborted(msg) => {
                            reader.resolve_done_err(&HttpErrorCode::HttpResponseIncomplete);
                            if let Some(sender) = body_sender.take() {
                                sender.abort(H2ErrorCode::InternalError);
                            }
                            self.response_error.get_or_insert(msg);
                            self.out_state = P3H2OutgoingPumpState::Finished { write_failed: true };
                            return true;
                        }
                    }
                }
            }
            P3H2OutgoingPumpState::WaitingFlush { completion, done_w } => {
                match completion.poll_complete(cx) {
                    Poll::Ready(Ok(())) => {
                        if let Some(dw) = done_w.take() {
                            write_future_reliably_sync(
                                &self.async_state,
                                dw,
                                ComponentVal::ok(None),
                            );
                        }
                        self.out_state = P3H2OutgoingPumpState::Finished {
                            write_failed: false,
                        };
                        return true;
                    }
                    Poll::Ready(Err(e)) => {
                        if let Some(dw) = done_w.take() {
                            write_future_reliably_sync(
                                &self.async_state,
                                dw,
                                ComponentVal::err(Some(
                                    HttpErrorCode::ConnectionTerminated.to_val(),
                                )),
                            );
                        }
                        self.response_error.get_or_insert_with(|| e.to_string());
                        self.out_state = P3H2OutgoingPumpState::Finished { write_failed: true };
                        return true;
                    }
                    Poll::Pending => {}
                }
            }
        }
        progressed
    }
}

impl Future for DriveP3H2ExchangeFuture<'_> {
    type Output = P3H2ExchangeOutcome;

    fn poll(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
        let this = self.get_mut();

        if let Some(inc) = &this.incoming_state {
            inc.set_pump_waker(cx.waker());
        }

        loop {
            let mut made_progress = false;

            if !this.incoming_pump.is_done()
                && let Some(inc) = &this.incoming_state
            {
                match this.incoming_pump.poll_into_state(inc, cx) {
                    H2IncomingPumpStep::Progress | H2IncomingPumpStep::Done => {
                        made_progress = true;
                    }
                    H2IncomingPumpStep::Failed(err) => {
                        this.incoming_error = Some(err);
                        made_progress = true;
                    }
                    H2IncomingPumpStep::Backpressured | H2IncomingPumpStep::Pending => {}
                }
            }

            if !this.incoming_feeder.is_done() {
                match this
                    .incoming_feeder
                    .step(this.incoming_state.as_deref(), cx)
                {
                    P3IncomingFeedStep::Progress | P3IncomingFeedStep::Done => {
                        made_progress = true;
                    }
                    P3IncomingFeedStep::Backpressured | P3IncomingFeedStep::Idle => {}
                }
            }

            if let Some(mut gf) = this.guest_fut.take() {
                match gf.as_mut().poll(cx) {
                    Poll::Ready(res) => {
                        this.guest_result = Some(res);
                        made_progress = true;
                    }
                    Poll::Pending => {
                        this.guest_fut = Some(gf);
                    }
                }
            }

            let guest_done = this.guest_fut.is_none();
            if matches!(
                this.out_state,
                P3H2OutgoingPumpState::WaitingForResponse { .. }
            ) {
                if this.try_begin_outgoing_response(guest_done) {
                    made_progress = true;
                }
            } else if guest_done && let Some(res) = this.guest_result.take() {
                match res {
                    Ok(val) => {
                        let _ = extract_p3_response_from_result(&this.resources, this.resp_ty, val);
                    }
                    Err(e) => {
                        this.response_error.get_or_insert_with(|| e.to_string());
                    }
                }
                made_progress = true;
            }

            if this.step_outgoing_response(guest_done, cx) {
                made_progress = true;
            }

            let out_done = matches!(this.out_state, P3H2OutgoingPumpState::Finished { .. });
            if guest_done && out_done {
                let write_failed = matches!(
                    this.out_state,
                    P3H2OutgoingPumpState::Finished { write_failed: true }
                );
                let mut error = this.response_error.take();
                if error.is_none()
                    && let Some(Err(ref e)) = this.guest_result
                {
                    error = Some(e.to_string());
                }
                if error.is_none() && write_failed {
                    error = Some("HTTP/2 response transmission failed".to_owned());
                }
                return Poll::Ready(P3H2ExchangeOutcome {
                    status: this.response_status,
                    bytes_in: this
                        .header_bytes_in
                        .saturating_add(this.incoming_pump.bytes_in),
                    bytes_out: this.bytes_out,
                    error,
                });
            }

            if !made_progress {
                return Poll::Pending;
            }
        }
    }
}

#[allow(clippy::too_many_arguments)]
async fn drive_p3_h2_connection_async<F>(
    engine: &AotEngine,
    instance_pre: &NativeComponentInstancePre<WasiHostCtx>,
    types: WasiP3Types,
    transport: H2Transport,
    initial_bytes: Vec<u8>,
    config: &HttpServerConfig,
    make_ctx: &F,
    ctrl: Rc<ServerControl>,
    epoch_ticker: Option<&ServerEpochTicker>,
    handler_cache: Rc<Cell<Option<CachedP3Handler>>>,
) where
    F: Fn() -> Result<WasiHostCtx>,
{
    let is_tls = transport.is_tls();
    let h2_cfg = h2_server_config_from(config);
    let h2_conn = H2ServerConn::with_initial_bytes(transport, h2_cfg, initial_bytes);
    let h2_shutdown = h2_conn.shutdown_handle();
    let worker_id = ctrl.worker_idx;

    let ctrl_ref = &ctrl;
    let cache_ref = &handler_cache;
    let serve_fut = h2_conn.serve(|req_head, req_body, mut resp_sender| {
        let started_at = Instant::now();
        let (claimed, reached_cap) = ctrl_ref.try_claim_request();
        if reached_cap {
            h2_shutdown.initiate_graceful_shutdown();
        }
        let metrics_guard = claimed.then(|| {
            RequestMetricsGuard::new(
                config,
                req_head.method.clone(),
                req_head.path.clone(),
                started_at,
                "HTTP/2",
                worker_id,
                0,
            )
        });
        async move {
            let Some(mut metrics_guard) = metrics_guard else {
                resp_sender.reset(H2ErrorCode::RefusedStream);
                return;
            };

            let raw_method = req_head.method.clone();
            let parsed = match h2_request_head_to_wasi(
                req_head,
                is_tls,
                config.wasi_config.max_http_headers,
                config.wasi_config.max_http_header_bytes,
                config.wasi_config.max_http_body_bytes,
            ) {
                Ok(p) => p,
                Err(rej) => {
                    let bytes_out =
                        send_h2_error_response(resp_sender, &raw_method, rej.status, rej.message)
                            .await;
                    metrics_guard.finish(rej.status, 0, bytes_out, Some(rej.message.to_owned()));
                    return;
                }
            };

            let req_method = parsed.method.clone();
            let req_path = parsed.path_with_query.clone();
            let header_bytes_in = parsed.header_bytes_in;
            metrics_guard.set_request_info(req_method.clone(), req_path, header_bytes_in);

            // RFC 9110 §10.1.1: after validating request head and size limits, emit `100 Continue`
            // so clients awaiting the interim response proceed with sending request DATA.
            if parsed.expect_100_continue {
                let _ = resp_sender.send_informational(100, Vec::new());
            }

            let has_body = !parsed.end_stream;
            let (incoming_state, incoming_pump) = if has_body {
                (
                    Some(StreamingIncomingBodyState::new()),
                    H2IncomingPump::new(
                        Some(req_body),
                        config.wasi_config.max_http_body_bytes,
                        config.wasi_config.max_http_headers,
                        config.wasi_config.max_http_header_bytes,
                    ),
                )
            } else {
                drop(req_body);
                (
                    None,
                    H2IncomingPump::new(
                        None,
                        config.wasi_config.max_http_body_bytes,
                        config.wasi_config.max_http_headers,
                        config.wasi_config.max_http_header_bytes,
                    ),
                )
            };

            let ctx = match make_ctx() {
                Ok(c) => c,
                Err(e) => {
                    let msg = format!("component error: {e}");
                    let bytes_out =
                        send_h2_error_response(resp_sender, &req_method, 500, &msg).await;
                    metrics_guard.finish(500, header_bytes_in, bytes_out, Some(msg));
                    return;
                }
            };
            let mut store = match Store::try_new(engine, ctx) {
                Ok(s) => s,
                Err(e) => {
                    let msg = format!("store allocation error: {e}");
                    let bytes_out =
                        send_h2_error_response(resp_sender, &req_method, 500, &msg).await;
                    metrics_guard.finish(500, header_bytes_in, bytes_out, Some(msg));
                    return;
                }
            };
            if let Some(fuel) = config.max_fuel
                && let Err(e) = store.set_fuel(fuel)
            {
                let msg = format!("fuel configuration error: {e}");
                let bytes_out = send_h2_error_response(resp_sender, &req_method, 500, &msg).await;
                metrics_guard.finish(500, header_bytes_in, bytes_out, Some(msg));
                return;
            }
            let _shutdown_store_guard = ctrl_ref.register_active_store(store.interrupt_handle());
            let epoch_guard = epoch_ticker.map(|ticker| ticker.arm_store(&mut store));
            let epoch_deadline = epoch_guard.as_ref().map(EpochRequestGuard::deadline);

            let inst = match instance_pre.instantiate(&mut store) {
                Ok(i) => i,
                Err(e) => {
                    let msg = format!("component error: {e}");
                    let bytes_out =
                        send_h2_error_response(resp_sender, &req_method, 500, &msg).await;
                    metrics_guard.finish(500, header_bytes_in, bytes_out, Some(msg));
                    return;
                }
            };

            let (handle_fn, req_ty, resp_ty, fields_ty) =
                match resolve_p3_http_handler_cached(&inst, types, cache_ref) {
                    Ok(quad) => quad,
                    Err(e) => {
                        let msg = format!("component error: {e}");
                        let bytes_out =
                            send_h2_error_response(resp_sender, &req_method, 500, &msg).await;
                        metrics_guard.finish(500, header_bytes_in, bytes_out, Some(msg));
                        return;
                    }
                };
            let handler_async_instance_id = handle_fn.async_instance_id();

            let (req_h, req_body_w, req_tr_w) = match prepare_p3_incoming_request(
                &inst,
                req_ty,
                fields_ty,
                parsed.method,
                parsed.scheme,
                parsed.authority,
                parsed.path_with_query,
                parsed.headers,
                has_body,
                false,
                config.wasi_config.max_http_headers,
                config.wasi_config.max_http_header_bytes,
            ) {
                Ok(triple) => triple,
                Err(e) => {
                    let msg = format!("component error: {e}");
                    let bytes_out =
                        send_h2_error_response(resp_sender, &req_method, 500, &msg).await;
                    metrics_guard.finish(500, header_bytes_in, bytes_out, Some(msg));
                    return;
                }
            };

            let resources = Arc::clone(inst.resources());
            let async_state = Arc::clone(inst.async_state());
            let incoming_feeder = P3IncomingBodyFeeder::new(
                Arc::clone(&async_state),
                Arc::clone(&resources),
                fields_ty,
                config.wasi_config.max_http_headers,
                config.wasi_config.max_http_header_bytes,
                req_body_w,
                req_tr_w,
                Vec::new(),
                !has_body,
                None,
            );

            let outcome = {
                let native_res = inst.native_resources().clone();
                let guest_fut = Box::pin(EpochTimeoutFuture::new(
                    async move {
                        handle_fn
                            .call_async(&mut store, &native_res, &[ComponentVal::Own(req_h)])
                            .await
                    },
                    epoch_deadline,
                ));
                DriveP3H2ExchangeFuture {
                    guest_fut: Some(guest_fut),
                    guest_result: None,
                    resources,
                    async_state,
                    resp_ty,
                    handler_async_instance_id,
                    incoming_pump,
                    incoming_state,
                    incoming_feeder,
                    incoming_error: None,
                    out_state: P3H2OutgoingPumpState::WaitingForResponse {
                        resp_sender: Some(resp_sender),
                    },
                    req_method: req_method.clone(),
                    max_body_bytes: config.wasi_config.max_http_body_bytes,
                    max_headers: config.wasi_config.max_http_headers,
                    max_header_bytes: config.wasi_config.max_http_header_bytes,
                    response_status: 500,
                    response_error: None,
                    header_bytes_in,
                    bytes_out: 0,
                }
                .await
            };

            drop(epoch_guard);
            drop(_shutdown_store_guard);

            metrics_guard.finish(
                outcome.status,
                outcome.bytes_in,
                outcome.bytes_out,
                outcome.error,
            );
        }
    });

    let _ = DriveH2WithShutdownFuture::new(serve_fut, h2_shutdown.clone(), &ctrl).await;
}

#[allow(clippy::too_many_arguments)]
async fn drive_p3_http_connection_async<F>(
    engine: &AotEngine,
    instance_pre: &NativeComponentInstancePre<WasiHostCtx>,
    types: WasiP3Types,
    stream: TcpStream,
    config: &HttpServerConfig,
    tls_cfg: Option<&SharedTlsServerConfig>,
    make_ctx: &F,
    ctrl: Rc<ServerControl>,
    epoch_ticker: Option<&ServerEpochTicker>,
    handler_cache: Rc<Cell<Option<CachedP3Handler>>>,
) where
    F: Fn() -> Result<WasiHostCtx>,
{
    #[cfg(feature = "tls")]
    let mut conn = if let Some(tls) = tls_cfg {
        let Ok(mut tls_conn) = AsyncServerConn::new_tls(stream, tls) else {
            return;
        };
        if tls_conn
            .handshake_tls(config.read_timeout, &ctrl)
            .await
            .is_err()
        {
            return;
        }
        if config.enable_http2 && tls_conn.negotiated_alpn() == Some(b"h2".as_slice()) {
            let Ok((h2_transport, initial_bytes)) = tls_conn.into_h2_tls_transport() else {
                return;
            };
            drive_p3_h2_connection_async(
                engine,
                instance_pre,
                types,
                h2_transport,
                initial_bytes,
                config,
                make_ctx,
                ctrl,
                epoch_ticker,
                handler_cache,
            )
            .await;
            return;
        }
        tls_conn
    } else {
        let mut plain = AsyncServerConn::new_plain(stream);
        if config.enable_http2 {
            match plain.sniff_h2c_preface(config.read_timeout, &ctrl).await {
                PlaintextSniffResult::H2c => {
                    let Ok((h2_transport, initial_bytes)) = plain.into_h2_plain_transport() else {
                        return;
                    };
                    drive_p3_h2_connection_async(
                        engine,
                        instance_pre,
                        types,
                        h2_transport,
                        initial_bytes,
                        config,
                        make_ctx,
                        ctrl,
                        epoch_ticker,
                        handler_cache,
                    )
                    .await;
                    return;
                }
                PlaintextSniffResult::ClosedCleanly => return,
                PlaintextSniffResult::Http1 => {}
            }
        }
        plain
    };
    #[cfg(not(feature = "tls"))]
    let mut conn = {
        let _ = tls_cfg;
        let mut plain = AsyncServerConn::new_plain(stream);
        if config.enable_http2 {
            match plain.sniff_h2c_preface(config.read_timeout, &ctrl).await {
                PlaintextSniffResult::H2c => {
                    let Ok((h2_transport, initial_bytes)) = plain.into_h2_plain_transport() else {
                        return;
                    };
                    drive_p3_h2_connection_async(
                        engine,
                        instance_pre,
                        types,
                        h2_transport,
                        initial_bytes,
                        config,
                        make_ctx,
                        ctrl,
                        epoch_ticker,
                        handler_cache,
                    )
                    .await;
                    return;
                }
                PlaintextSniffResult::ClosedCleanly => return,
                PlaintextSniffResult::Http1 => {}
            }
        }
        plain
    };

    let max_per_conn = config.max_requests_per_connection.max(1);
    let mut reqs_on_conn = 0usize;
    let mut abort_close = false;
    let worker_id = ctrl.worker_idx;

    loop {
        if ctrl.is_shutdown() || (ctrl.should_stop_accepting() && conn.available().is_empty()) {
            break;
        }
        let conn_in_before = conn.bytes_consumed();
        let conn_out_before = conn.bytes_written();
        let outcome = conn
            .read_next_request_head(
                reqs_on_conn > 0,
                config.keep_alive_timeout,
                config.read_timeout,
                config.write_timeout,
                config.wasi_config.max_http_headers,
                config.wasi_config.max_http_header_bytes,
                config.wasi_config.max_http_body_bytes,
                &ctrl,
            )
            .await;

        let head = match outcome {
            ReadRequestHeadOutcome::ClosedCleanly => break,
            ReadRequestHeadOutcome::Malformed(method, started_at) => {
                let (claimed, _) = ctrl.try_claim_request();
                if claimed {
                    let wire: &[u8] = if method.as_deref() == Some("HEAD") {
                        b"HTTP/1.1 400 Bad Request\r\ncontent-length: 11\r\nconnection: close\r\n\r\n"
                    } else {
                        b"HTTP/1.1 400 Bad Request\r\ncontent-length: 11\r\nconnection: close\r\n\r\nBad Request"
                    };
                    if conn.write_all(wire, config.write_timeout).await.is_err() {
                        abort_close = true;
                    }
                    emit_request_metrics(
                        config,
                        method.unwrap_or_else(|| "UNKNOWN".to_owned()),
                        String::new(),
                        400,
                        started_at,
                        conn.bytes_consumed().saturating_sub(conn_in_before),
                        conn.bytes_written().saturating_sub(conn_out_before),
                        false,
                        worker_id,
                        Some("malformed HTTP request".to_owned()),
                    );
                }
                break;
            }
            ReadRequestHeadOutcome::ExpectationFailed(method, started_at) => {
                let (claimed, _) = ctrl.try_claim_request();
                if claimed {
                    let wire: &[u8] = if method == "HEAD" {
                        b"HTTP/1.1 417 Expectation Failed\r\ncontent-length: 18\r\nconnection: close\r\n\r\n"
                    } else {
                        b"HTTP/1.1 417 Expectation Failed\r\ncontent-length: 18\r\nconnection: close\r\n\r\nExpectation Failed"
                    };
                    if conn.write_all(wire, config.write_timeout).await.is_err() {
                        abort_close = true;
                    }
                    emit_request_metrics(
                        config,
                        method,
                        String::new(),
                        417,
                        started_at,
                        conn.bytes_consumed().saturating_sub(conn_in_before),
                        conn.bytes_written().saturating_sub(conn_out_before),
                        false,
                        worker_id,
                        Some("expectation failed".to_owned()),
                    );
                }
                break;
            }
            ReadRequestHeadOutcome::Head(h) => h,
        };

        let (claimed, reached_cap) = ctrl.try_claim_request();
        if !claimed {
            break;
        }

        reqs_on_conn += 1;
        let initial_keep_alive = head.client_keep_alive
            && !head.is_http_1_0
            && !reached_cap
            && !ctrl.is_shutdown()
            && reqs_on_conn < max_per_conn;

        let incoming_decoder = IncomingBodyDecoder::from_framing(
            head.framing,
            config.wasi_config.max_http_body_bytes,
            config.wasi_config.max_http_headers,
            config.wasi_config.max_http_header_bytes,
        );
        let has_body = !incoming_decoder.is_done();
        let incoming_state = if has_body {
            Some(StreamingIncomingBodyState::new())
        } else {
            None
        };

        let req_method = head.method.clone();
        let req_path = head.path_with_query.clone();
        let req_started_at = head.started_at;
        let req_is_http_1_0 = head.is_http_1_0;

        let metrics_guard = RequestMetricsGuard::new(
            config,
            req_method.clone(),
            req_path,
            req_started_at,
            if req_is_http_1_0 {
                "HTTP/1.0"
            } else {
                "HTTP/1.1"
            },
            worker_id,
            conn.bytes_consumed().saturating_sub(conn_in_before),
        );

        let ctx = match make_ctx() {
            Ok(c) => c,
            Err(e) => {
                let msg = format!("component error: {e}");
                let wire = serialize_error_response(&req_method, 500, &msg);
                if conn.write_all(&wire, config.write_timeout).await.is_err() {
                    abort_close = true;
                }
                metrics_guard.finish(
                    500,
                    conn.bytes_consumed().saturating_sub(conn_in_before),
                    conn.bytes_written().saturating_sub(conn_out_before),
                    Some(msg),
                );
                break;
            }
        };
        let mut store = match Store::try_new(engine, ctx) {
            Ok(s) => s,
            Err(e) => {
                let msg = format!("store allocation error: {e}");
                let wire = serialize_error_response(&req_method, 500, &msg);
                if conn.write_all(&wire, config.write_timeout).await.is_err() {
                    abort_close = true;
                }
                metrics_guard.finish(
                    500,
                    conn.bytes_consumed().saturating_sub(conn_in_before),
                    conn.bytes_written().saturating_sub(conn_out_before),
                    Some(msg),
                );
                break;
            }
        };
        if let Some(fuel) = config.max_fuel
            && let Err(e) = store.set_fuel(fuel)
        {
            let msg = format!("fuel configuration error: {e}");
            let wire = serialize_error_response(&req_method, 500, &msg);
            if conn.write_all(&wire, config.write_timeout).await.is_err() {
                abort_close = true;
            }
            metrics_guard.finish(
                500,
                conn.bytes_consumed().saturating_sub(conn_in_before),
                conn.bytes_written().saturating_sub(conn_out_before),
                Some(msg),
            );
            break;
        }
        let _shutdown_store_guard = ctrl.register_active_store(store.interrupt_handle());
        let epoch_guard = epoch_ticker.map(|ticker| ticker.arm_store(&mut store));
        let epoch_deadline = epoch_guard.as_ref().map(EpochRequestGuard::deadline);

        let inst = match instance_pre.instantiate(&mut store) {
            Ok(i) => i,
            Err(e) => {
                let msg = format!("component error: {e}");
                let wire = serialize_error_response(&req_method, 500, &msg);
                if conn.write_all(&wire, config.write_timeout).await.is_err() {
                    abort_close = true;
                }
                metrics_guard.finish(
                    500,
                    conn.bytes_consumed().saturating_sub(conn_in_before),
                    conn.bytes_written().saturating_sub(conn_out_before),
                    Some(msg),
                );
                break;
            }
        };

        let (handle_fn, req_ty, resp_ty, fields_ty) =
            match resolve_p3_http_handler_cached(&inst, types, &handler_cache) {
                Ok(quad) => quad,
                Err(e) => {
                    let msg = format!("component error: {e}");
                    let wire = serialize_error_response(&req_method, 500, &msg);
                    if conn.write_all(&wire, config.write_timeout).await.is_err() {
                        abort_close = true;
                    }
                    metrics_guard.finish(
                        500,
                        conn.bytes_consumed().saturating_sub(conn_in_before),
                        conn.bytes_written().saturating_sub(conn_out_before),
                        Some(msg),
                    );
                    break;
                }
            };
        let handler_async_instance_id = handle_fn.async_instance_id();

        let (req_h, req_body_w, req_tr_w) = match prepare_p3_incoming_request(
            &inst,
            req_ty,
            fields_ty,
            head.method,
            head.scheme,
            head.authority,
            head.path_with_query,
            head.headers,
            has_body,
            false,
            config.wasi_config.max_http_headers,
            config.wasi_config.max_http_header_bytes,
        ) {
            Ok(triple) => triple,
            Err(e) => {
                let msg = format!("component error: {e}");
                let wire = serialize_error_response(&req_method, 500, &msg);
                if conn.write_all(&wire, config.write_timeout).await.is_err() {
                    abort_close = true;
                }
                metrics_guard.finish(
                    500,
                    conn.bytes_consumed().saturating_sub(conn_in_before),
                    conn.bytes_written().saturating_sub(conn_out_before),
                    Some(msg),
                );
                break;
            }
        };

        let resources = Arc::clone(inst.resources());
        let async_state = Arc::clone(inst.async_state());
        let incoming_feeder = P3IncomingBodyFeeder::new(
            Arc::clone(&async_state),
            Arc::clone(&resources),
            fields_ty,
            config.wasi_config.max_http_headers,
            config.wasi_config.max_http_header_bytes,
            req_body_w,
            req_tr_w,
            Vec::new(),
            !has_body,
            None,
        );

        let mut exchange = {
            let native_res = inst.native_resources().clone();
            let guest_fut = Box::pin(EpochTimeoutFuture::new(
                async move {
                    handle_fn
                        .call_async(&mut store, &native_res, &[ComponentVal::Own(req_h)])
                        .await
                },
                epoch_deadline,
            ));
            DriveP3ExchangeFuture {
                conn: &mut conn,
                guest_fut: Some(guest_fut),
                guest_result: None,
                resources,
                async_state,
                resp_ty,
                handler_async_instance_id,
                incoming_decoder,
                incoming_state,
                incoming_feeder,
                incoming_read_deadline: head.read_deadline,
                incoming_backpressured_since: None,
                incoming_error: None,
                out_state: P3OutgoingPumpState::WaitingForResponse,
                keep_alive: initial_keep_alive,
                req_method: req_method.clone(),
                is_http_1_0: req_is_http_1_0,
                write_timeout: config.write_timeout,
                max_body_bytes: config.wasi_config.max_http_body_bytes,
                max_headers: config.wasi_config.max_http_headers,
                max_header_bytes: config.wasi_config.max_http_header_bytes,
                response_status: 500,
                response_error: None,
                io_guard: None,
                timer: TimerRegistration::new(),
            }
            .await
        };

        drop(epoch_guard);
        drop(_shutdown_store_guard);

        let mut drain_failed = false;
        if !exchange.write_failed && exchange.keep_alive && !exchange.remaining_decoder.is_done() {
            let drained = AsyncDrainIncomingBodyFuture {
                conn: &mut conn,
                decoder: &mut exchange.remaining_decoder,
                remaining_budget: MAX_UNCONSUMED_DRAIN_BYTES,
                deadline: Instant::now() + config.read_timeout.min(Duration::from_millis(250)),
                io_guard: None,
                timer: TimerRegistration::new(),
            }
            .await;
            if !drained {
                drain_failed = true;
            }
        }

        metrics_guard.finish(
            exchange.status,
            conn.bytes_consumed().saturating_sub(conn_in_before),
            conn.bytes_written().saturating_sub(conn_out_before),
            exchange.error,
        );

        if exchange.write_failed {
            abort_close = true;
            break;
        }
        if !exchange.keep_alive || drain_failed {
            break;
        }
    }

    if !abort_close {
        conn.graceful_close(config.write_timeout).await;
    }
}
