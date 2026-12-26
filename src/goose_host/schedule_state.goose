namespace wdebug;

import std;
import types.error;
import goose_host.replay;

// Main and four Goose thread_fn invocations with private interpreter Stores.
const ACTORS:      i64 = 5;
const SLOTS:       i64 = 16;
const MAX_TURNS:   i64 = 1024;
const MAX_PACKETS: i64 = 65536;
const MAX_QUEUE:   i64 = 128;

// Exact consumes every contested choice. Scan produces a search result
// without terminal hashing. Neither Scan nor Normal yields a recording.
enum Execution { Normal, Record, Exact, Replay, Scan }
struct Epoch { stamps: i64[5] = [0; 5] }
struct Turn { tid: i64, ready: i64, stop: i64, event: i64 }
struct Action { tid: i64, stop: i64, op: Op, key: i64, value: i64, extra: i64, expected: i64, requested: i64, epoch: Epoch }
struct Conflict { earlier: i64, later: i64 }
struct Sample { tid: i64, op: Op, value: i64 }
struct Wait { op: Op = Op.Disabled, key: i64 = -1, owner: i64 = -1, stop: i64 = -1 }

// All decisions and observations belong to the runtime. CLI commands
// never have access to a resumable Store or to mutable guest memory.
root struct Schedule {
    active:         bool          = false,
    engine_id:      u64           = 0,
    input:          i64           = 0,
    synthetic:      bool          = false,
    frozen:         bool          = false,
    reads:          Sample[>..]   = [],
    choices:        u8[>..]       = [],
    masks:          u8[>..]       = [],
    turns:          Turn[>..]     = [],
    actions:        Action[>..]   = [],
    conflicts:      Conflict[>..] = [],
    conflict_count: i64           = 0,
    duplicate:      i64           = -1,
    original:       i64           = -1,
    dispatches:     i64           = 0,
    deadlocked:     bool          = false,
    blocked:        Wait[5]       = [Wait {}; 5],
    count:          i64           = 0,
    failed:         i64           = -1,
    terminal:       u8[>..]       = [],
    remaining:      u64           = 0,
    verified:       bool          = false,
}
struct Actor {
    started:  bool  = false,
    function: u32   = 0,
    packet:   i64   = 0,
    size:     i64   = 0,
    state:    Op    = Op.Disabled,
    key:      i64   = -1,
    meta:     u64   = 0,
    last:     i64   = -1,
    epoch:    Epoch = Epoch {},
}
struct Cell {
    value:         i64    = 0,
    released:      Epoch  = Epoch {},
    reads:         i64[5] = [-1; 5],
    writes:        i64[5] = [-1; 5],
    atomic_reads:  i64[5] = [-1; 5],
    atomic_writes: i64[5] = [-1; 5],
}
struct Mutex { owner: i64 = -1, released: Epoch = Epoch {} }
struct Message {
    key:   i64, data: u8[8], length: i64, sender: i64, epoch: Epoch,
    taken: bool = false,
}

root struct Machine {
    run:        Run,
    tid:        i64          = 0,
    count:      i64          = 1,
    turn:       i64          = 0,
    choice:     i64          = 0,
    actors:     Actor[5]     = [Actor {}; 5],
    cells:      Cell[16]     = [Cell {}; 16],
    locks:      Mutex[16]    = [Mutex {}; 16],
    packets:    u8[>..]      = [],
    queue:      Message[>..] = [],
    pending:    i64          = 0,
    clock:      i64          = 0,
    random:     i64          = 1,
    trapped:    i64          = -1,
    deadlocked: bool         = false,
    conflicts:  i64          = 0,
    duplicate:  i64          = -1,
    original:   i64          = -1,
    failed:     bool         = false,
    dense:      i64          = 0,
    bytes:      u64          = 0,
    fuel:       u64          = 10000000,
}

fn inherit_time(dest: Epoch&, from: Epoch) {
    for i in ACTORS { dest.stamps[i] = max(dest.stamps[i], from.stamps[i]); }
}

fn action(p: Schedule&, x: Machine&, op: Op, key: i64 = 0, value: i64 = 0, extra: i64 = 0, expected: i64 = 0, requested: i64 = 0) {
    let n = x.run.event;
    if n >= MAX_EVENTS { x.failed = true; return; }
    if x.run.mode == Mode.Normal { x.run.event++; return; }
    let id = x.tid;
    x.actors[id].epoch.stamps[id]++;
    let a = Action { id, x.actors[id].last, op, key, value, extra, expected, requested, x.actors[id].epoch };
    if x.run.mode == Mode.Record { p.actions.push(a); }
    else if n >= p.actions.len || p.actions[n] != a { x.failed = true; return; }
    x.run.event++;
}

fn check_actions(x: const Machine&) -> wtype::Error {
    if !x.failed { return wtype::err_ok(); }
    if x.run.event >= MAX_EVENTS { return failure("scheduled host event limit exceeded"); }
    return failure("scheduled event replay diverged");
}

fn is_atomic(op: Op) -> bool { return op == Op.Cas || op == Op.AtomicLoad; }

// Scheduling order alone never creates a happens-before edge. Track one
// access of each kind per worker so an ordered reader cannot hide another.
fn check_pair(p: Schedule&, x: Machine&, old: i64, current: i64) {
    if old < 0 { return; }
    let a = p.actions[old];
    let b = p.actions[current];
    if a.tid == b.tid || (is_atomic(a.op) && is_atomic(b.op)) ||
        a.epoch.stamps[a.tid] <= b.epoch.stamps[a.tid] { return; }
    let pair = Conflict { old, current };
    if x.conflicts < 256 {
        if x.run.mode == Mode.Record { p.conflicts.push(pair); }
        else if x.conflicts >= p.conflicts.len || p.conflicts[x.conflicts] != pair { x.failed = true; }
    }
    x.conflicts++;
}

fn access_cell(p: Schedule&, x: Machine&, op: Op, key: i64, expected: i64, value: i64) -> i64 {
    let old = x.cells[key].value;
    let writing = op == Op.Store || (op == Op.Cas && old == expected);
    if is_atomic(op) { inherit_time(x.actors[x.tid].epoch, x.cells[key].released); }
    let now = x.run.event;
    let next = if writing { value } else { old };
    action(p, x, op, key, old, next, expected, value);
    if x.failed { return old; }
    if x.run.mode == Mode.Normal {
        x.cells[key].value = next;
        return old;
    }
    for i in ACTORS {
        check_pair(p, x, x.cells[key].writes[i], now);
        if writing { check_pair(p, x, x.cells[key].reads[i], now); }
        if !is_atomic(op) {
            check_pair(p, x, x.cells[key].atomic_writes[i], now);
            if writing { check_pair(p, x, x.cells[key].atomic_reads[i], now); }
        }
    }
    if writing {
        x.cells[key].value = value;
        if is_atomic(op) { x.cells[key].atomic_writes[x.tid] = now; }
        else { x.cells[key].writes[x.tid] = now; }
        x.cells[key].released = if op == Op.Cas { x.actors[x.tid].epoch } else { Epoch {} };
    } else if is_atomic(op) { x.cells[key].atomic_reads[x.tid] = now; }
    else { x.cells[key].reads[x.tid] = now; }
    return old;
}

fn first_message(x: const Machine&, key: i64) -> i64 {
    for msg, i in x.queue { if !msg.taken && msg.key == key { return i; } }
    return -1;
}

fn runnable(x: const Machine&, id: i64) -> bool {
    let w = x.actors[id];
    if w.state == Op.WaitLock { return x.locks[w.key].owner < 0; }
    if w.state == Op.WaitJoin { return x.actors[w.key].state == Op.Done; }
    if w.state == Op.WaitReceive { return first_message(x, w.key) >= 0; }
    return w.state == Op.Disabled;
}

fn reset_schedule(p: Schedule&) {
    p.active = true; p.verified = false;
    p.choices.clear(); p.masks.clear(); p.turns.clear(); p.actions.clear();
    p.conflicts.clear(); p.conflict_count = 0;
    p.duplicate = -1; p.original = -1; p.dispatches = 0;
    p.deadlocked = false; p.failed = -1; p.count = 0;
    p.terminal.clear(); p.remaining = 0;
    if !p.frozen { p.reads.clear(); }
    for i in ACTORS { p.blocked[i] = Wait {}; }
}
