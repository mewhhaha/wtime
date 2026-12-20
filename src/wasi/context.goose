namespace wwasi;

import std;
import wasi.tls_types;
import http2.client;
import wasi.pool;
import wasi.directory;
import dictionary;
import component.linker;
import component.resource;
import component.error;

let P2_RUN = "wasi:cli/run@0.2.0";
let P2_STDOUT: u32 = 1;
let P2_STDERR: u32 = 2;
let P2_WRITE_FLUSH: u32 = 3;
let P2_EXIT: u32 = 4;
let P2_EXIT_CODE: u32 = 5;

let P2_STDIN: u32 = 6;
let P2_CHECK_WRITE: u32 = 7;
let P2_WRITE: u32 = 8;
let P2_FLUSH: u32 = 9;
let P2_OUT_SUBSCRIBE: u32 = 10;
let P2_ENV: u32 = 11;
let P2_TERM_IN: u32 = 12;
let P2_TERM_OUT: u32 = 13;
let P2_TIMER: u32 = 14;
let P2_BLOCK: u32 = 15;
let P2_POLL: u32 = 16;
let P2_READY: u32 = 17;
let P2_NOW: u32 = 18;
let P2_INSTANT: u32 = 19;
let P2_ARGS: u32 = 20;
let P2_WALL: u32 = 21;
let P2_WALL_RES: u32 = 22;
let P2_MONO_RES: u32 = 23;
let P2_ZEROES: u32 = 24;
let P2_ZEROES_FLUSH: u32 = 25;
let P2_READ: u32 = 26;
let P2_BLOCK_READ: u32 = 27;
let P2_SKIP: u32 = 28;
let P2_BLOCK_SKIP: u32 = 29;
let P2_IN_SUBSCRIBE: u32 = 30;
let P2_TERM_ERR: u32 = 31;
let P2_ASYNC_FLUSH: u32 = 37;
let P2_SPLICE: u32 = 38;
let P2_BLOCK_SPLICE: u32 = 39;
let P2_ERROR_DEBUG: u32 = 40;
let ZEROES_LIMIT: u64 = 16777216;

struct FileAccess {
    flags: u64,
    directory: bool,
    writable_mount: bool,
}

struct FileStream {
    fd: i64 = -1,
    offset: u64 = 0,
    append: bool = false,
    denied: i64 = 0,
}

struct Mount {
    fd: i64,
    flags: u64,
    start: i64,
    end: i64,
}

struct Output {
    http: u64 = 0,
    file: FileStream = FileStream {},
    stream: u32,
    permit: u64 = 0,
}

struct NetworkTypes {
    network: u32 = 0,
    tcp: u32 = 0,
    udp: u32 = 0,
    receive: u32 = 0,
    send: u32 = 0,
    resolver: u32 = 0,
    wait: u32 = 0,
    err: i64 = 0,
    addr: i64 = 0,
    ip: i64 = 0,
    results: i64[56] = [0; 56],
}

struct ResolvedAddress {
    addr: u8[28] = [0; 28],
}

struct Resolver {
    // One Preview 2 stream can have several live pollables.
    refs: i64 = 1,
    token: u64 = 0,
    answers: ResolvedAddress[..32] = [],
    cursor: i64 = 0,
    error: u64 = 0,
}

fn add_address(r: Resolver&, ip: ResolvedAddress) {
    if r.answers.len >= 32 { return; }
    for old in r.answers { if old.addr[..24] == ip.addr[..24] { return; } }
    r.answers.push(ip);
}

struct DnsCandidate {
    name: u8[..253] = "",
}

enum DnsPhase { System, Service, ResolveWrite, ResolveRead, Begin, Send, Datagram, Connect, Write, Length, Read, Done }

enum NameSource { Missing, Files, Resolve, Dns }

struct NameService {
    source: NameSource = NameSource.Missing,
    // By default, stop on SUCCESS and continue on other outcomes.
    stop: u8 = 1,
}

struct DnsLookup {
    // Desktop system resolvers keep an OS-owned operation until completion
    // or cancellation. The record itself can move while a lookup is live.
    system_state: i64 = 0,
    system_ref: i64 = 0,
    token: u64 = 0,
    host: u8[..254] = "",
    services: NameService[..32] = [],
    service: i64 = 0,
    servers: ResolvedAddress[..3] = [],
    names: DnsCandidate[..33] = [],
    name: i64 = 0,
    server: i64 = 0,
    deadline: i64 = 0,
    until: i64 = 0,
    udp: i64 = -1,
    tcp: i64 = -1,
    phase: DnsPhase = DnsPhase.Begin,
    question: u8[..640] = "",
    ipv6: bool = false,
    answered: bool = false,
    pos: i64 = 0,
    size: i64 = 0,
    result: Resolver = Resolver {},
}

let S_BINDING: u32 = 1;
let S_BOUND: u32 = 2;
let S_CONNECTING: u32 = 3;
let S_CONNECTED: u32 = 4;
let S_START_LISTEN: u32 = 5;
let S_LISTENER: u32 = 6;
let S_CLOSED: u32 = 7;

struct Socket {
    fd: i64 = -1,
    family: u64 = 0,
    udp: bool = false,
    phase: u32 = 0,
    error: i64 = 0,
    refs: i64 = 1,
    sending: bool = false,
    receiving: bool = false,
    generation: u64 = 0,
    bound: u8[28] = [0; 28],
    peer: u8[28] = [0; 28],
    backlog: u64 = 128,
    buffer: i64 = -1,
    pending: i64 = 0,
    flushing: bool = false,
    write_error: i64 = 0,
    // Preview 3 snapshots the options for newly accepted streams at listen().
    accept_settings: u64[7] = [0; 7],
    settings: u64[7] = [0,7200000000000,75000000000,9,64,65536,65536],
}

struct QueuedSocket {
    listener: u64,
    fd: i64,
}

struct SocketRef {
    resolver: bool = false,
    key: u64 = 0,
    generation: u64 = 0,
    events: u32 = 0,
    permit: u64 = 0,
}

struct HttpGrant {
    host: u8[..512] = "",
    port: i64 = 0,
}

struct HttpTypes {
    wait: u32 = 0,
    ids: u32[11] = [0; 11],
    own: i64[11] = [0; 11],
    borrow: i64[11] = [0; 11],
    results: i64[54] = [0; 54],
    error: i64 = 0,
    header_error: i64 = 0,
    pair: i64 = 0,
}

// Free blocks contain no live data. Keep their descriptors distinct
// from active message buffers when shrinking the free list.
struct FreeHttpBlock {
    start: i64 = 0,
    cap: i64 = 0,
}

struct HttpBuf {
    start: i64 = 0,
    len: i64 = 0,
    cap: i64 = 0,
}

// The context owns all transport state. A poll borrows one origin at a
// time and uses the ordinary HTTP byte arena for incomplete frames.
struct HttpsTable {
    entries: HttpBuf = HttpBuf {},
    capacity: i64 = 4096,
    maximum: i64 = 4096,
    required: i64 = -1,
    pending_min: i64 = -1,
}

struct HttpsStream {
    slot: i64,
    key: u64,
    id: u32,
    active: bool = false,
    state: wh2::ClientStream = wh2::ClientStream { id: 0, send_window: 0, .. },
}

struct HttpsOrigin {
    users: i64 = 0,
    fd: i64 = -1,
    tls: TlsStream = TlsStream {},
    authority: u8[..512] = "",
    last_use: i64 = 0,
    opened: bool = false,
    settings: bool = false,
    draining: bool = false,
    failure: i64 = 0,
    last: u32 = 0,
    peer_last: u32 = 0x7fffffff,
    peer_streams: i64 = 0x7fffffff,
    initial: i64 = 65535,
    send_window: i64 = 65535,
    max_frame: i64 = 16384,
    max_headers: i64 = 65536,
    continuations: i64 = 0,
    pending: bool = false,
    stream: u32 = 0,
    finish: bool = false,
    rejected: bool = false,
    empty_data: i64 = 0,
    control: i64 = 0,
    retry: i64 = 0,
    input: HttpBuf = HttpBuf {},
    wire: HttpBuf = HttpBuf {},
    partial_headers: HttpBuf = HttpBuf {},
    resets: HttpBuf = HttpBuf {},
    encoder: HttpsTable = HttpsTable {},
    decoder: HttpsTable = HttpsTable {},
}

struct IdleHttp {
    tls: TlsStream = TlsStream {},
    host: u8[..512] = "",
    port: i64,
    fd: i64,
    since: i64,
}

struct HttpExchange {
    h2_slot: i64 = -1,
    h2_id: u32 = 0,
    h2_done: bool = false,
    secure: bool = false,
    tls: TlsStream = TlsStream {},
    dns_token: u64 = 0,
    dns_deadline: i64 = 0,
    streaming: bool = false,
    discard: bool = false,
    consumed: i64 = 0,
    reused: bool = false,
    retryable: bool = false,
    received: bool = false,
    persistent: bool = false,
    incoming: bool = false,
    http10: bool = false,
    active: bool = false,
    fd: i64 = -1,
    addr: u8[28] = [0; 28],
    alternatives: HttpBuf = HttpBuf {},
    phase: i64 = 0,
    request: u64 = 0,
    wire: HttpBuf = HttpBuf {},
    sent: i64 = 0,
    deadline: i64 = 0,
    head: bool = false,
    connect: bool = false,
    line: HttpBuf = HttpBuf {},
    framing: i64 = 0,
    remaining: i64 = -1,
    interim: i64 = 0,
    count: i64 = 0,
    total: i64 = 0,
    chunked: bool = false,
}

// The request/response, body and stream each keep the same message alive.
// Header snapshots and cloned fields have independent storage.
struct HttpMessage {
    exchange: HttpExchange = HttpExchange {},
    refs: i64 = 1,
    headers: HttpBuf = HttpBuf {},
    trailers: HttpBuf = HttpBuf {},
    body: HttpBuf = HttpBuf {},
    method: HttpBuf = HttpBuf {},
    path: HttpBuf = HttpBuf {},
    scheme: HttpBuf = HttpBuf {},
    authority: HttpBuf = HttpBuf {},
    timeouts: u64[3] = [0; 3],
    configured: bool[3] = [false; 3],
    immutable: bool = false,
    has_options: bool = false,
    // Preview 3 messages retain the producer's endpoints until consumed.
    contents: i64 = -1,
    trailer_future: i64 = -1,
    producer: i64 = -1,
    body_taken: bool = false,
    stream_taken: bool = false,
    finished: bool = false,
    delivered: bool = false,
    trailers_taken: bool = false,
    pos: i64 = 0,
    status: u64 = 200,
    error: i64 = -1,
    error_limit: i64 = -1,
    error_text: HttpBuf = HttpBuf {},
    response: u64 = 0,
}

// Set only while handling a live HTTP request. Once the first
// blocking flush commits the response, its framing cannot be changed.
struct HttpTransport {
    h2: bool = false,
    pull_pending: bool = false,
    queued_upload: HttpBuf = HttpBuf {},
    wire_in: i64 = 0,
    wire_out: i64 = 0,
    status: u64 = 0,
    reading: bool = false,
    read_deadline: i64 = 0,
    read_error: i64 = -1,
    pending: HttpBuf = HttpBuf {},
    complete: bool = false,
    fd: i64 = -1,
    key: u64 = 0,
    timeout_ns: i64 = 0,
    head: bool = false,
    old: bool = false,
    keep: bool = false,
    committed: bool = false,
    failed: bool = false,
    fixed: i64 = -1,
    // Body bytes already framed count toward the quota even while a
    // partial send is waiting for the response socket to become writable.
    written: i64 = 0,
    flush_requested: bool = false,
    outgoing: HttpBuf = HttpBuf {},
    sent: i64 = 0,
    write_deadline: i64 = 0,
}

// Stream errors are owned resources. Their details must survive a drop of
// the source stream, its message and any associated connection.
struct StreamFailure {
    errno: i64 = 0,
    http: i64 = -1,
    limit: i64 = -1,
    http_output: bool = false,
}

fn io_deadline(ctx: const Preview2&, deadline: i64) -> i64 {
    return if ctx.epoch_deadline >= 0 && ctx.epoch_deadline < deadline { ctx.epoch_deadline } else { deadline };
}

struct CliStreams {
    stream: i64 = 0,
    completion: i64 = 0,
    status: i64 = 0,
    stdin: i64 = 0,
    cwd: i64 = 0,
}

// Shared u64->slot index so Preview2 host maps share a single dictionary<u64, i64>
// instantiation instead of monomorphizing hash-table code per value type.
let SLOT_TAG_FAIL: i64 = 1;
let SLOT_TAG_WAIT: i64 = 2;
let SLOT_TAG_SOCK_IN: i64 = 3;
let SLOT_TAG_SOCK_OUT: i64 = 4;
let SLOT_TAG_DGRAM: i64 = 5;
let SLOT_TAG_RESOLVER: i64 = 6;
let SLOT_TAG_DESC: i64 = 7;
let SLOT_TAG_DIR: i64 = 8;
let SLOT_TAG_FILE_IN: i64 = 9;
let SLOT_TAG_FS_STREAM: i64 = 10;
let SLOT_TAG_OUTPUT: i64 = 11;
let SLOT_KEY_MASK: u64 = 0x03ffffffffffffff;
let SLOT_FREE_BIT: u64 = 0x0400000000000000;
let SLOT_TAG_MASK: u64 = 0xf800000000000000;

fn slot_tkey(tag: i64, key: u64) -> u64 {
    return ((tag as u64) << 59) | (key & SLOT_KEY_MASK);
}

fn slot_fkey(tag: i64, slot: i64) -> u64 {
    return ((tag as u64) << 59) | SLOT_FREE_BIT | ((slot as u64) & SLOT_KEY_MASK);
}

fn slot_get(map: const dictionary<u64, i64>&, tag: i64, key: u64) -> i64 {
    let found = map.get(slot_tkey(tag, key));
    if found { return found; }
    return -1;
}

fn slot_put(map: dictionary<u64, i64>&, heads: i64[12]&, tag: i64, key: u64, next_len: i64) -> i64, bool {
    let tk = slot_tkey(tag, key);
    let existing = map.get(tk);
    if existing { return existing, false; }
    let head = heads[tag];
    if head >= 0 {
        let fk = slot_fkey(tag, head);
        var prev: i64 = -1;
        {
            let link = map.get(fk);
            if link { prev = link; }
        }
        let _ = map.remove(fk);
        heads[tag] = prev;
        let _ = map.insert(tk, head);
        return head, false;
    }
    let _ = map.insert(tk, next_len);
    return next_len, true;
}

fn slot_remove(map: dictionary<u64, i64>&, heads: i64[12]&, tag: i64, key: u64) -> i64 {
    let tk = slot_tkey(tag, key);
    var slot: i64 = -1;
    {
        let found = map.get(tk);
        if !found { return -1; }
        slot = found;
    }
    let _ = map.remove(tk);
    let fk = slot_fkey(tag, slot);
    let _ = map.insert(fk, heads[tag]);
    heads[tag] = slot;
    return slot;
}

fn slot_clear_tag(map: dictionary<u64, i64>&, heads: i64[12]&, tag: i64) {
    let prefix = (tag as u64) << 59;
    var stale: u64[>..] = [];
    map.each() { k, v =>
        let _ = v;
        if (k & SLOT_TAG_MASK) == prefix { stale.push(k); }
    };
    for k in stale { let _ = map.remove(k); }
    heads[tag] = -1;
}

fn slot_collect_keys(map: const dictionary<u64, i64>&, tag: i64, out: u64[>..]&) {
    let prefix = (tag as u64) << 59;
    map.each() { k, v =>
        let _ = v;
        if (k & SLOT_TAG_MASK) == prefix && (k & SLOT_FREE_BIT) == 0 { out.push(k & SLOT_KEY_MASK); }
    };
}

struct FailureMap {
    count: i64 = 0,
    items: StreamFailure[>..] = [],
}

struct SocketRefMap {
    count: i64 = 0,
    items: SocketRef[>..] = [],
}

struct ResolverMap {
    count: i64 = 0,
    items: Resolver[>..] = [],
}

struct DescriptorMap {
    count: i64 = 0,
    items: FileAccess[>..] = [],
}

struct DirectoryMap {
    count: i64 = 0,
    items: DirectoryCursor[>..] = [],
}

struct FileStreamMap {
    count: i64 = 0,
    items: FileStream[>..] = [],
}

struct OutputMap {
    count: i64 = 0,
    items: Output[>..] = [],
}

root struct Preview2 {
    pool: SlotPool = SlotPool {},
    held: SlotRequest = SlotRequest {},
    bridge_owned: bool = false,
    bridge_channel: i64 = -1,
    stdout_mode: u64 = 2,
    stderr_mode: u64 = 2,
    stdout: u8[>..] = [],
    stderr: u8[>..] = [],
    preview3: bool = false,
    cli: CliStreams = CliStreams {},
    epoch_deadline: i64 = -1,
    epoch_expired: bool = false,
    interrupt_fd: i64 = -1,
    slot_map: dictionary<u64, i64> = dictionary<u64, i64> {},
    slot_free: i64[12] = [-1; 12],
    next_error: u64 = 0,
    failures: FailureMap = FailureMap {},
    transport: HttpTransport = HttpTransport {},
    http: HttpTypes = HttpTypes {},
    max_http_headers: i64 = 256,
    max_http_header_bytes: i64 = 65536,
    max_http_body_bytes: i64 = 16777216,
    connect_timeout_ns: u64 = 10000000000,
    io_timeout_ns: u64 = 30000000000,
    max_inflight_http_requests: i64 = 64,
    inflight_http: i64 = 0,
    tls: TlsConfig = TlsConfig {},
    https: HttpsOrigin[>..] = [],
    https_live: HttpsStream[>..<] = [],
    http_idle: IdleHttp[>..] = [],
    http_grants: HttpGrant[>..] = [],
    next_http: u64 = 0,
    http_pool: u8[>..] = [],
    http_free: FreeHttpBlock[>..] = [],
    messages: dictionary<u64, HttpMessage> = dictionary<u64, HttpMessage> {},
    http_inputs: dictionary<u64, i64> = dictionary<u64, i64> {},
    // Network access is denied unless the embedder explicitly opts in.
    allow_loopback: bool = false,
    allow_net: bool = false,
    max_sockets: i64 = 64,
    accepted: QueuedSocket[>..] = [],
    next_net: u64 = 0,
    sockets: dictionary<u64, Socket> = dictionary<u64, Socket> {},
    send_buffers: u8[>..] = [],
    free_buffers: i64[>..] = [],
    socket_waits: SocketRefMap = SocketRefMap {},
    socket_inputs: SocketRefMap = SocketRefMap {},
    socket_outputs: SocketRefMap = SocketRefMap {},
    datagram_streams: SocketRefMap = SocketRefMap {},
    dns_jobs: DnsLookup[>..] = [],
    dns_tcp: u8[>..] = [],
    dns_next_token: u64 = 0,
    dns_config: u8[>..] = [],
    dns_port: i64 = 53,
    resolvers: ResolverMap = ResolverMap {},
    net: NetworkTypes = NetworkTypes {},
    mounts: Mount[>..] = [],
    mount_names: u8[>..] = [],
    descriptors: DescriptorMap = DescriptorMap {},
    directories: DirectoryMap = DirectoryMap {},
    file_inputs: FileStreamMap = FileStreamMap {},
    descriptor: u32 = 0,
    dir_stream: u32 = 0,
    fs_future: i64 = 0,
    fs_unit: i64 = 0,
    fs_entries: i64 = 0,
    fs_next: i64 = 0,
    fs_read: i64 = 0,
    fs_list: i64 = 0,
    fs_streams: FileStreamMap = FileStreamMap {},
    fs_results: i64[28] = [0; 28],
    fs_error_option: i64 = 0,
    input: u32 = 0,
    own_input: i64 = 0,
    next_input: u64 = 0,
    closed_inputs: dictionary<u64, i64> = dictionary<u64, i64> {},
    error_id: u32 = 0,
    own_error: i64 = 0,
    stream_error: i64 = 0,
    bytes_ty: i64 = 0,
    seed_ty: i64 = 0,
    detect_terminals: bool = false,
    terminal_overrides: i64[3] = [-1; 3],
    read_result: i64 = 0,
    output: u32 = 0,
    own_output: i64 = 0,
    next_output: u64 = 0,
    outputs: OutputMap = OutputMap {},
    stdio_wait: u32 = 0,
    pollable: u32 = 0,
    own_poll: i64 = 0,
    indices: i64 = 0,
    environment: i64 = 0,
    arguments: i64 = 0,
    datetime: i64 = 0,
    terminal_in_id: u32 = 0,
    terminal_out_id: u32 = 0,
    terminal_in: i64 = 0,
    terminal_out: i64 = 0,
    check_result: i64 = 0,
    write_result: i64 = 0,
    unit_result: i64 = 0,
    exited: bool = false,
    code: i32 = 0,
}

fn result_type(l: wcomp::ComponentLinker&, ok: i64, err: i64) -> i64 {
    let first = l.fields.len;
    l.fields.push(wcomp::TypeField { ty: ok, .. });
    l.fields.push(wcomp::TypeField { ty: err, .. });
    return wcomp::intern_type(l, wcomp::RuntimeType { tag: 0x6a, first: first, end: l.fields.len, .. });
}

fn unary_type(l: wcomp::ComponentLinker&, tag: u8, elem: i64) -> i64 {
    l.fields.push(wcomp::TypeField { ty: elem, .. });
    return wcomp::intern_type(l, wcomp::RuntimeType { tag: tag, first: l.fields.len-1, end: l.fields.len, .. });
}

fn p2_handle(inst: wcomp::ComponentInstance&, result: wcomp::ComponentVal&, id: u32, own: i64, data: u64) -> wcomp::ComponentError {
    let h, err = wcomp::new_host_own(inst.resources, id, id, data);
    if err.kind != wcomp::ComponentErrorKind.None { return err; }
    result.ty = own;
    result.bits = h.table_id as u64;
    return wcomp::ComponentError {};
}

fn p2_string(inst: wcomp::ComponentInstance&, value: const u8[:]) {
    let start = inst.bytes.len;
    inst.bytes.append(value);
    inst.children.push(wcomp::ComponentVal { ty: wcomp::STRING, bits: start as u64, length: value.len, .. });
}

// Modes match the core WASI host. A CLI inherits both streams. An
// embedding can capture or discard each stream independently.
fn command_output(ctx: Preview2&, stdout: bool, bytes: const u8[:]) {
    let mode = if stdout { ctx.stdout_mode } else { ctx.stderr_mode };
    if mode == 0 {
        if stdout { ctx.stdout.append(bytes); } else { ctx.stderr.append(bytes); }
    } else if mode == 2 {
        if stdout { write_stdout(bytes); } else { write_stderr(bytes); }
    }
}
