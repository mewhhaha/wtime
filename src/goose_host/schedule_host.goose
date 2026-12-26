namespace wdebug;

import std;
import os;
import types.error;
import types.types;
import runtime.store;
import goose_host.schedule_state;

fn sample_read(s: wrt::Store&, p: Schedule&, x: Machine&, op: Op) -> wtype::Error {
    var value = p.input;
    let index = x.run.observation;
    let frozen = p.frozen || x.run.mode == Mode.Replay;
    if frozen && (index >= p.reads.len || p.reads[index].tid != x.tid || p.reads[index].op != op) {
        return failure("scheduled input order diverged");
    }
    // Exploration uses reproducible virtual observations on every process.
    // Recompute them on reopen too. Live reads only occur on a fresh run.
    if p.synthetic {
        if op == Op.Clock { x.clock++; value = x.clock; }
        if op == Op.Random { x.random = (x.random * 48271) % 2147483647; value = x.random; }
    } else if frozen && op != Op.Input {
        value = p.reads[index].value;
    } else {
        if op == Op.Clock { value = clock_ns(); }
        if op == Op.Random { value = random_seed() as! i64; }
    }
    if frozen {
        if value != p.reads[index].value { return failure("scheduled input value diverged"); }
    } else if x.run.mode != Mode.Normal { p.reads.push(Sample { x.tid, op, value }); }
    x.run.observation++;
    action(p, x, op, 0, value);
    s.stack.push(wtype::val_i64(value));
    return check_actions(x);
}

fn spawn_worker(s: wrt::Store&, p: Schedule&, x: Machine&) -> wtype::Error {
    let contained = wtype::val_as_u32(s.stack.pop());
    let length: i64 = wtype::val_as_u32(s.stack.pop());
    let addr:   u64 = wtype::val_as_u32(s.stack.pop());
    let function = wtype::val_as_u32(s.stack.pop());
    if contained != 0 { return failure("contained worker failures are unsupported"); }
    if x.count >= ACTORS { return failure("scheduled worker limit exceeded"); }
    if length > MAX_PACKETS - x.packets.len || !wrt::mem_check_range(s, 0, addr, length as u64) {
        return failure("invalid worker packet or packet budget exceeded");
    }
    let id = x.count;
    let base = x.packets.len;
    let err = wrt::mem_read_slice(s, 0, addr, length as u64, x.packets);
    if !wtype::err_is_ok(err) { return err; }
    action(p, x, Op.Spawn, id, function, length);
    x.actors[id] = Actor { function: function, packet: base, size: length, epoch: x.actors[x.tid].epoch, .. };
    x.count++;
    s.stack.push(wtype::val_i64(id));
    return check_actions(x);
}

fn emit_job(s: wrt::Store&, p: Schedule&, x: Machine&) -> wtype::Error {
    let job = wtype::val_as_i64(s.stack.pop());
    if x.run.mode != Mode.Normal && x.duplicate < 0 {
        for i in x.run.event {
            let other = p.actions[i];
            if other.op == Op.Dispatch && other.tid != x.tid && other.value == job {
                x.original = i;
                x.duplicate = x.run.event;
                break;
            }
        }
    }
    x.run.dispatches++;
    action(p, x, Op.Dispatch, 0, job);
    return check_actions(x);
}

fn queue_send(s: wrt::Store&, p: Schedule&, x: Machine&) -> wtype::Error {
    let n:   i64 = wtype::val_as_u32(s.stack.pop());
    let ptr: u64 = wtype::val_as_u32(s.stack.pop());
    let key: i64 = wtype::val_as_u32(s.stack.pop());
    if n > 8 || !wrt::mem_check_range(s, 0, ptr, n as u64) { return failure("expected queue packet of at most 8 bytes"); }
    if x.pending >= MAX_QUEUE { return failure("scheduled queue limit exceeded"); }
    var data: u8[8] = [0; 8];
    var bits: u64   = 0;
    for i in n {
        data[i] = wrt::mem_read_u8(s, 0, ptr + (i as u64));
        bits |= (data[i] as u64) << ((i * 8) as u32);
    }
    action(p, x, Op.Send, key, bits as! i64, n);
    x.queue.push(Message { key, data, n, x.tid, x.actors[x.tid].epoch, false });
    x.pending++;
    s.stack.push(wtype::val_u32(1));
    return check_actions(x);
}

// The wasm32 queue ABI reserves a zeroed 16-byte result descriptor.
// The pointer and length occupy eight bytes. Copy a bounded value into
// the unused tail, in this worker's own memory, before it resumes.
fn receive(s: wrt::Store&, p: Schedule&, x: Machine&, key: i64, meta: u64, poll: bool) -> wtype::Error {
    if !wrt::mem_check_range(s, 0, meta, 16) { return failure("invalid queue result address"); }
    let index = first_message(x, key);
    if index < 0 {
        if poll { action(p, x, Op.Poll, key, -1); }
        else {
            x.actors[x.tid].state = Op.WaitReceive;
            x.actors[x.tid].key = key;
            x.actors[x.tid].meta = meta;
            action(p, x, Op.WaitReceive, key);
        }
        return check_actions(x);
    }
    let msg = x.queue[index];
    let write = wrt::mem_write_slice(s, 0, meta + 8, msg.data[..msg.length]);
    if !wtype::err_is_ok(write) { return write; }
    let ptr = wrt::mem_store_u32(s, 0, meta, (meta + 8) as u32);
    if !wtype::err_is_ok(ptr) { return ptr; }
    let size = wrt::mem_store_u32(s, 0, meta + 4, msg.length as u32);
    if !wtype::err_is_ok(size) { return size; }
    x.queue[index].taken = true;
    x.pending--;
    inherit_time(x.actors[x.tid].epoch, msg.epoch);
    action(p, x, if poll { Op.Poll } else { Op.Receive }, key, msg.sender, index);
    return check_actions(x);
}

fn take_mutex(p: Schedule&, x: Machine&, key: i64) {
    if x.locks[key].owner < 0 {
        x.locks[key].owner = x.tid;
        inherit_time(x.actors[x.tid].epoch, x.locks[key].released);
        action(p, x, Op.Lock, key);
    } else {
        x.actors[x.tid].state = Op.WaitLock;
        x.actors[x.tid].key = key;
        action(p, x, Op.WaitLock, key, x.locks[key].owner);
    }
}

fn join_worker(p: Schedule&, x: Machine&, id: i64) {
    if x.actors[id].state == Op.Done {
        let clock = x.actors[id].epoch;
        inherit_time(x.actors[x.tid].epoch, clock);
        action(p, x, Op.Join, id);
    } else {
        x.actors[x.tid].state = Op.WaitJoin;
        x.actors[x.tid].key = id;
        action(p, x, Op.WaitJoin, id);
    }
}

// A paused call has already supplied the typed return value. The worker
// cannot observe it until the corresponding wait actually succeeds.
fn complete_wait(s: wrt::Store&, p: Schedule&, x: Machine&) -> wtype::Error {
    let a = x.actors[x.tid];
    x.actors[x.tid].state = Op.Disabled;
    if a.state == Op.WaitJoin { join_worker(p, x, a.key); }
    if a.state == Op.WaitLock { take_mutex(p, x, a.key); }
    if a.state == Op.WaitReceive { return receive(s, p, x, a.key, a.meta, false); }
    return check_actions(x);
}

fn scheduled_callback(s: wrt::Store&, d: Session&, p: Schedule&, x: Machine&, index: u32) -> wtype::Error {
    if index >= d.bindings.len { return failure("invalid scheduled host binding"); }
    let op = d.bindings[index];
    if op == Op.Disabled { return failure("unsupported scheduled host call"); }
    if op == Op.Point {
        let last = x.actors[x.tid].last;
        x.actors[x.tid].last = x.run.stop;
        return observe(s, d, x.run, x.tid, last);
    }
    if op == Op.Abort { return guest_abort(s); }
    if x.run.event >= MAX_EVENTS { return failure("scheduled host event limit exceeded"); }
    if op == Op.Input || op == Op.Random || op == Op.Clock { return sample_read(s, p, x, op); }
    if op == Op.Hardware {
        s.stack.push(wtype::val_i64(ACTORS - 1));
        action(p, x, op, 0, ACTORS - 1);
        return check_actions(x);
    }
    if op == Op.Dispatch { return emit_job(s, p, x); }

    // Only communication, shared operations and explicit yields preempt.
    s.pause_after_host = true;
    if op == Op.Spawn { return spawn_worker(s, p, x); }
    if op == Op.Join {
        let _ = s.stack.pop();
        let errbuf = wtype::val_as_u32(s.stack.pop());
        let target = wtype::val_as_i64(s.stack.pop());
        if errbuf != 0 { return failure("thread_wait error buffers are unsupported"); }
        if target <= 0 || target >= x.count { return failure("invalid scheduled worker handle"); }
        join_worker(p, x, target);
        s.stack.push(wtype::val_u32(1));
    } else if op == Op.Send { return queue_send(s, p, x); }
    else if op == Op.Receive || op == Op.Poll {
        let meta: u64 = wtype::val_as_u32(s.stack.pop());
        if op == Op.Receive {
            let timeout = wtype::val_as_i64(s.stack.pop());
            let timed = wtype::val_as_u32(s.stack.pop());
            if timed != 0 || timeout != 0 { return failure("timed queue receives are unsupported"); }
        }
        let key: i64 = wtype::val_as_u32(s.stack.pop());
        let empty = op == Op.Poll && first_message(x, key) < 0;
        s.stack.push(wtype::val_u32(if empty { 0 } else { 1 }));
        return receive(s, p, x, key, meta, op == Op.Poll);
    } else if op == Op.Yield { action(p, x, op); }
    else {
        var value:    i64 = 0;
        var expected: i64 = 0;
        if op == Op.Store || op == Op.Cas { value = wtype::val_as_i64(s.stack.pop()); }
        if op == Op.Cas { expected = wtype::val_as_i64(s.stack.pop()); }
        let key = wtype::val_as_i64(s.stack.pop());
        if key < 0 || key >= SLOTS { return failure("invalid shared slot or mutex"); }
        if op == Op.Lock { take_mutex(p, x, key); }
        else if op == Op.Unlock {
            if x.locks[key].owner != x.tid { return failure("mutex unlock by non-owner"); }
            action(p, x, op, key);
            x.locks[key].owner = -1;
            x.locks[key].released = x.actors[x.tid].epoch;
        } else if op == Op.Load || op == Op.Store || is_atomic(op) {
            let old = access_cell(p, x, op, key, expected, value);
            if op != Op.Store { s.stack.push(wtype::val_i64(old)); }
        } else { return failure("unknown scheduled worker operation"); }
    }
    return check_actions(x);
}
