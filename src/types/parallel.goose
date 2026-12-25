namespace wtype;

import std;
import types.parallel_io;

// Goose callbacks can capture local scratch, but their references cannot
// cross Wasm instances. Each instance initializes its callback over the
// same immutable input and writes indexed results to disjoint ranges.
const MAP_JOB: i64 = 0x4d4150;
const BLOB_JOB: i64 = 0x424c4f42;

struct OrderedWork {
    queue: i64,
    count: i64,
    batch: i64,
}

fn map_lane<Map>(work: OrderedWork) -> bool {
    var values: u64[64] = [0;64];
    var start: i64 = -1;
    loop {
        start = map_next(values[..work.batch],work.queue,start);
        if start < 0 { return start == -1; }
        let end = if start+work.batch > work.count { work.count } else { start+work.batch };
        for i in start..end { values[i-start] = Map(i); }
    }
}

// Call from main before reading input or running the application. The
// handler reconstructs private state, then calls map_lane on its work.
fn dispatch_ordered_worker<Run>() -> bool {
    if map_control(13,0,1,0) != MAP_JOB { return false; }
    let queue = map_control(13,0,3,0);
    let tag = map_control(13,0,4,0);
    let layout = map_control(13,0,2,0);
    let work = OrderedWork { queue,layout >> 8,layout & 255 };
    var input: u8[>..] = [];
    let size = map_input(input,queue);
    var result: i64 = -1;
    if size >= 0 && Run(work,input,tag) { result = 0; }
    let _ = map_control(13,0,5,result);
    let _ = map_control(13,0,8,0); // nothing reads this memory any more
    return true;
}

// The caller always participates. Spawn failures reduce the worker
// count. A failed worker invalidates all results, including partial ones.
fn map_ordered<Map>(input: const u8[:], tag: i64, count: i64, threads: i64, out: u64[>..]&) -> bool {
    out.clear();
    if count < 0 { return false; }
    let lanes = if threads > count { count } else { threads };
    var batch: i64 = 1;
    var queue: i64 = -1;
    if lanes > 1 {
        // Keep batches small so largest-first scheduling balances giant bodies
        // across workers without a single lane hoarding multiple large items.
        batch = if count <= 2048 { 1 } else { count/lanes/64 };
        if batch < 1 { batch = 1; }
        if batch > 64 { batch = 64; }
        queue = map_open(input,count,batch);
    }
    if queue <= 0 {
        for i in count { out.push(Map(i)); }
        return true;
    }
    var workers: i64[>..] = [];
    for _ in 1..lanes {
        let control = map_spawn(MAP_JOB,(count << 8)|batch,queue,tag);
        if control <= 0 { break; }
        workers.push(control);
    }
    var ok = map_lane(OrderedWork { queue,count,batch },Map);
    for worker in workers {
        if map_join(worker) != 0 { ok = false; }
    }
    if ok { out.resize(count,0); }
    if map_close(out,queue) != 0 { out.clear(); return false; }
    return ok;
}

// Worker entrypoint for variable-length blob jobs (slot 1..total-1).
fn dispatch_blob_worker<Run>() -> bool {
    if map_control(13, 0, 1, 0) != BLOB_JOB { return false; }
    let layout = map_control(13, 0, 2, 0);
    let handle = map_control(13, 0, 3, 0);
    let tag = map_control(13, 0, 4, 0);
    let slot = layout >> 16;
    let total = layout & 0xffff;
    var input: u8[>..] = [];
    let size = blob_input(input, handle);
    var result: i64 = -1;
    if size >= 0 {
        var out: u8[>..] = [];
        if Run(slot, total, input, tag, out) && blob_put(out, handle, slot) == 0 {
            result = 0;
        }
    }
    let _ = map_control(13, 0, 5, result);
    let _ = map_control(13, 0, 8, 0); // nothing reads this memory any more
    return true;
}

// The slots that a worker of spawn_blob_workers can fill with blob_put.
fn blob_handle() -> i64 { return map_control(13, 0, 3, 0); }

// Spawn workers for slots 1..lanes-1 while the caller runs slot 0 directly.
// Returns (ok, handle) where caller takes slots 1..lanes-1 via blob_take and closes handle.
// The workers may fill `more` slots after those of the lanes, see blob_handle.
fn spawn_blob_workers(input: const u8[:], tag: i64, lanes: i64, workers: i64[>..]&, more: i64 = 0) -> i64 {
    workers.clear();
    if lanes < 2 { return -1; }
    let handle = blob_open(input, lanes + more);
    if handle <= 0 { return -1; }
    for slot in 1..lanes {
        let control = map_spawn(BLOB_JOB, (slot << 16) | lanes, handle, tag);
        if control <= 0 {
            for w in workers { let _ = map_join(w); }
            workers.clear();
            let _ = blob_close(handle);
            return -1;
        }
        workers.push(control);
    }
    return handle;
}

fn join_blob_workers(workers: const i64[:]) -> bool {
    var ok = true;
    for w in workers {
        if map_join(w) != 0 { ok = false; }
    }
    return ok;
}
