namespace wdebug;

import std;
import types.error;
import types.types;
import runtime.store;

// Only this single-threaded host may create checkpoints. No store addresses,
// native code, stacks or saved program counters are accepted from a trace.
const MAX_EVENTS: i64 = 4096;
const MAX_STOPS: i64 = 65536;
const MAX_VALUES: i64 = 1048576;
const CHECKPOINT_INTERVAL: i64 = 256;
const CHECKPOINT_BUDGET: i64 = 33554432;

enum Mode { Normal, Record, Replay }
enum Op {
    Disabled, Point, Input, Clock, Random, Dispatch, Abort,
    Spawn, Join, Hardware, Send, Receive, Poll, Load, Store, AtomicLoad,
    Cas, Lock, Unlock, Yield, WaitJoin, WaitReceive, WaitLock, Done, Failed
}

struct Local {
    name: wtype::Span,
    slot: u32,
    scalar: u32,
    symbol: u32,
}
struct Point {
    file: wtype::Span,
    line: u32,
    function: u32,
    first: i64,
    count: i64,
    name: wtype::Span,
    source: wtype::Span,
    entry: bool,
}
struct Event {
    op: Op,
    value: i64,
}
// caller links to the pre-call stop of the nearest mapped caller. previous
// links visits in this invocation, bypassing calls and separating recursion.
struct Stop {
    point: u32,
    first: i64,
    event_count: i64,
    depth: i64,
    caller: i64,
    previous: i64,
    tid: i64 = -1,
}
struct Run {
    mode: Mode,
    input: i64,
    until: i64 = -1,
    event: i64 = 0,
    observation: i64 = 0,
    stop: i64 = 0,
    restored: i64 = 0,
    paused: bool = false,
    dispatched: bool = false,
    dispatches: i64 = 0,
    worker: i64 = -1,
    trap: wtype::TrapCode = wtype::TrapCode.None,
    reason: u8[..256] = "",
}
struct Checkpoint {
    stop: i64, event: i64, worker: i64, dispatches: i64,
    fuel: u64, total_bytes: u64, buckets: i64,
    frames: wtype::Span, locals: wtype::Span, labels: wtype::Span,
    stack: wtype::Span, globals: wtype::Span,
    mems: wtype::Span, pages: wtype::Span, chunks: wtype::Span, dense: wtype::Span,
    dropped: wtype::Span,
}
root struct Session {
    scheduled: bool = false,
    engine_id: u64 = 0,
    bindings: Op[>..] = [],
    points: Point[>..] = [],
    locals: Local[>..] = [],
    // A frozen run consumes exactly this sequence of reads, even if empty.
    frozen: bool = false,
    reads: Event[>..] = [],
    events: Event[>..] = [],
    stops: Stop[>..] = [],
    values: i64[>..] = [],
    memory_bytes: u64 = 0,
    pages: wrt::SparsePage[>..] = [],
    memory: u8[>..] = [],
    dense: u32[>..] = [],
    globals: u64[>..] = [],
    trap: wtype::TrapCode = wtype::TrapCode.None,
    reason: u8[..256] = "",
    complete: bool = false,

    checkpoints: Checkpoint[>..] = [],
    checkpoint_bytes: i64 = 0,
    saved_frames: wrt::CallFrame[>..] = [],
    saved_locals: wtype::Value[>..] = [],
    saved_labels: wrt::LabelFrame[>..] = [],
    saved_stack: wtype::Value[>..] = [],
    saved_globals: wtype::Value[>..] = [],
    saved_mems: wrt::MemInst[>..] = [],
    saved_pages: wrt::SparsePage[>..] = [],
    saved_chunks: u8[>..] = [],
    saved_dense: u32[>..] = [],
    saved_dropped: bool[>..] = [],
}

fn reset_history(d: Session&) {
    d.complete = false;
    d.trap = wtype::TrapCode.None; d.reason.clear();
    d.events.clear(); d.stops.clear(); d.values.clear(); d.memory.clear();
    d.globals.clear(); d.pages.clear(); d.dense.clear();
    d.checkpoints.clear(); d.checkpoint_bytes = 0;
    d.saved_frames.clear(); d.saved_locals.clear(); d.saved_labels.clear();
    d.saved_stack.clear(); d.saved_globals.clear(); d.saved_mems.clear();
    d.saved_pages.clear(); d.saved_chunks.clear(); d.saved_dense.clear();
    d.saved_dropped.clear();
}

fn window(start: i64, len: i64) -> wtype::Span {
    wtype::Span { start, start + len }
}

// The caller pauses *after* call_host_end, with the probe argument popped.
// Immutable code, links and segment contents come from a fresh instance.
// A conservative storage estimate keeps large guests on prefix replay.
fn save_checkpoint(s: const wrt::Store&, d: Session&, run: const Run&) {
    let n = 512 + s.mem_chunks.len + 4 * s.fast_mem0.len + 32 * s.mem_pages.len +
        256 * (s.frames.len + s.mems.len) + 64 * s.labels.len +
        128 * (s.locals.len + s.stack.len + s.globals.len) + s.datas.len + s.elems.len;
    if n > CHECKPOINT_BUDGET - d.checkpoint_bytes { return; }
    // This format is for the decoded interpreter, without external references,
    // a register return continuation, exception objects or shared memory.
    for f in s.frames { if f.fast_return >= 0 { return; } }
    for v in s.locals { if v.kind == wtype::ValKind.Ref { return; } }
    for v in s.stack { if v.kind == wtype::ValKind.Ref { return; } }
    for g in s.globals { if g.val.kind == wtype::ValKind.Ref { return; } }
    d.checkpoints.push(Checkpoint {
        stop: run.stop, event: run.event, worker: run.worker, dispatches: run.dispatches,
        fuel: s.fuel_remaining, total_bytes: s.total_mem_bytes, buckets: s.mem_buckets.len,
        frames: window(d.saved_frames.len, s.frames.len),
        locals: window(d.saved_locals.len, s.locals.len),
        labels: window(d.saved_labels.len, s.labels.len),
        stack: window(d.saved_stack.len, s.stack.len),
        globals: window(d.saved_globals.len, s.globals.len),
        mems: window(d.saved_mems.len, s.mems.len),
        pages: window(d.saved_pages.len, s.mem_pages.len),
        chunks: window(d.saved_chunks.len, s.mem_chunks.len),
        dense: window(d.saved_dense.len, s.fast_mem0.len),
        dropped: window(d.saved_dropped.len, s.datas.len + s.elems.len),
    });
    d.checkpoint_bytes += n;
    d.saved_frames.append(s.frames); d.saved_locals.append(s.locals);
    d.saved_labels.append(s.labels); d.saved_stack.append(s.stack);
    for g in s.globals { d.saved_globals.push(g.val); }
    d.saved_mems.append(s.mems); d.saved_pages.append(s.mem_pages);
    d.saved_chunks.append(s.mem_chunks); d.saved_dense.append(s.fast_mem0);
    for item in s.datas { d.saved_dropped.push(item.dropped); }
    for item in s.elems { d.saved_dropped.push(item.dropped); }
}

// Seek to a pre-statement stop. Always execute the target probe and check it.
// A full verification (until == -1) never uses a checkpoint.
fn restore_checkpoint(s: wrt::Store&, d: const Session&, run: Run&) -> bool {
    if run.mode != Mode.Replay || run.until < CHECKPOINT_INTERVAL { return false; }
    var i = d.checkpoints.len;
    while i > 0 {
        i--;
        let c = d.checkpoints[i];
        if c.stop > run.until { continue; }
        s.frames.append(d.saved_frames[c.frames.start..c.frames.end]);
        s.locals.append(d.saved_locals[c.locals.start..c.locals.end]);
        s.labels.append(d.saved_labels[c.labels.start..c.labels.end]);
        s.stack.append(d.saved_stack[c.stack.start..c.stack.end]);
        for j in s.globals.len { s.globals[j].val = d.saved_globals[c.globals.start + j]; }
        s.mems.clear(); s.mems.append(d.saved_mems[c.mems.start..c.mems.end]);
        s.mem_pages.clear(); s.mem_pages.append(d.saved_pages[c.pages.start..c.pages.end]);
        s.mem_chunks.clear(); s.mem_chunks.append(d.saved_chunks[c.chunks.start..c.chunks.end]);
        s.fast_mem0.clear(); s.fast_mem0.append(d.saved_dense[c.dense.start..c.dense.end]);
        s.total_mem_bytes = c.total_bytes;
        wrt::rebuild_mem_map(s, c.buckets);
        s.mem0_pages.clear();
        for page in s.mem_pages { wrt::mem0_page_set(s, page.index, page.start); }
        for j in s.datas.len { s.datas[j].dropped = d.saved_dropped[c.dropped.start + j]; }
        for j in s.elems.len { s.elems[j].dropped = d.saved_dropped[c.dropped.start + s.datas.len + j]; }
        s.fuel_remaining = c.fuel;
        run.event = c.event; run.stop = c.stop; run.restored = c.stop;
        run.worker = c.worker; run.dispatches = c.dispatches; run.dispatched = c.dispatches > 0;
        return true;
    }
    return false;
}
