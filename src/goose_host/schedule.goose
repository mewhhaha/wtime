namespace wdebug;

import std;
import binary;
import types.error;
import types.types;
import runtime.store;
import runtime.exec;
import runtime.digest;
import goose_host.schedule_host;

// A turn ends at a communication boundary, completion or a trap. Only
// contested choices consume a digit. Forced turns are still checked.
fn choose_turn(p: Schedule&, x: Machine&, prefix: const u8[:], strict: bool) -> wtype::Error {
    var ready: i64 = 0;
    var id = -1;
    var remaining = 0;
    for i in x.count {
        if x.actors[i].state != Op.Done { remaining++; }
        if !runnable(x, i) { continue; }
        if id < 0 { id = i; }
        ready |= 1 << (i as u32);
    }
    if id < 0 {
        x.deadlocked = remaining != 0;
        x.tid = -1;
        return wtype::err_ok();
    }
    if x.turn >= MAX_TURNS { return failure("schedule turn limit exceeded"); }
    let replay = x.run.mode == Mode.Replay;
    if (ready & (ready - 1)) != 0 {
        let n = x.choice;
        if replay {
            if n >= p.choices.len || n >= p.masks.len || ready != p.masks[n] {
                return failure("runnable set diverged");
            }
            id = (p.choices[n] as i64) - 48;
        } else {
            if n < prefix.len { id = (prefix[n] as i64) - 48; }
            else if strict { return failure("schedule ended before the last choice"); }
        }
        if id < 0 || id >= x.count || (ready & (1 << (id as u32))) == 0 {
            return failure("schedule selected a worker that is not runnable");
        }
        if x.run.mode == Mode.Record {
            p.choices.push((48 + id) as u8);
            p.masks.push(ready as u8);
        }
        x.choice++;
    }
    if x.run.mode == Mode.Normal {
        x.tid = id;
        x.turn++;
        return wtype::err_ok();
    }
    let turn = Turn { id, ready, x.run.stop, x.run.event };
    if replay {
        if x.turn >= p.turns.len || p.turns[x.turn] != turn { return failure("scheduled turn diverged"); }
    } else { p.turns.push(turn); }
    x.tid = id;
    x.turn++;
    return wtype::err_ok();
}

fn entry(eng: const wrt::Engine&, s: const wrt::Store&, inst: i64, name: const u8[:],
         args: const u8[:], result: u8, address: u32&) -> bool {
    let v, found = wrt::store_instance_export(s, inst, name);
    if !found || v.kind != wtype::ExternalKind.Func { return false; }
    let f = s.funcs[v.addr];
    if f.is_host || !schedule_signature(eng, f.type_idx, args, result) { return false; }
    address = v.addr;
    return true;
}

fn start_actor(eng: wrt::Engine&, s: wrt::Store&, d: Session&, x: Machine&,
               args: wtype::Value[>..]&, address: u32&) -> wtype::Error {
    var inst: i64 = 0;
    let err = link_worker(eng, s, d, inst, eng.config.limits.max_store_memory_bytes - x.bytes);
    if !wtype::err_is_ok(err) { return err; }
    x.actors[x.tid].started = true;
    if x.tid == 0 {
        if !entry(eng, s, inst, "_start", "", 'v', address) { return failure("expected _start()"); }
        return wtype::err_ok();
    }
    let a = x.actors[x.tid];
    var alloc: u32 = 0;
    if !entry(eng, s, inst, "goose.worker", "iii", 'v', address) ||
        !entry(eng, s, inst, "goose.packet_alloc", "i", 'i', alloc) {
        return failure("invalid Goose worker exports");
    }
    let length = wtype::val_u32(a.size as u32);
    let params: wtype::Value[1] = [length];
    s.limits.fuel = x.fuel;
    let out = wrt::invoke_func(eng, s, alloc, params);
    x.fuel = s.fuel_remaining;
    if out.kind != wrt::OutcomeKind.Returned || out.results_len != 1 {
        return failure("failed to allocate worker packet");
    }
    let ptr = wtype::val_as_u32(s.last_results[out.results_start]);
    let write = wrt::mem_write_slice(s, 0, ptr, x.packets[a.packet..a.packet + a.size]);
    if !wtype::err_is_ok(write) { return write; }
    args.push(wtype::val_u32(a.function));
    args.push(wtype::val_u32(ptr));
    args.push(length);
    return wtype::err_ok();
}

fn run_turn(eng: wrt::Engine&, s: wrt::Store&, d: Session&, p: Schedule&, x: Machine&) -> wtype::Error {
    var out = wrt::RunOutcome {};
    let before = s.total_mem_bytes;
    if !x.actors[x.tid].started {
        var address: u32               = 0;
        var args:    wtype::Value[>..] = [];
        let err = start_actor(eng, s, d, x, args, address);
        if !wtype::err_is_ok(err) { return err; }
        s.limits.fuel = x.fuel;
        out = wrt::invoke_func_with_host(eng, s, address, args) { k, id => scheduled_callback(s, d, p, x, id) };
    } else {
        let err = complete_wait(s, p, x);
        if !wtype::err_is_ok(err) { return err; }
        s.limits.max_store_memory_bytes = eng.config.limits.max_store_memory_bytes - x.bytes + before;
        s.fuel_remaining = x.fuel;
        out = wrt::run_active_frames(eng, s, 0, 0, 0, 0) { k, id =>
            wrt::stack_result(scheduled_callback(s, d, p, x, id))
        };
    }
    x.bytes = x.bytes - before + s.total_mem_bytes;
    x.fuel = s.fuel_remaining;
    if x.run.paused { return wtype::err_ok(); }
    if out.kind == wrt::OutcomeKind.Error {
        if out.err.kind != wtype::ErrorKind.Trap || x.actors[x.tid].last < 0 { return out.err; }
        x.trapped = x.tid;
        x.run.trap = out.err.trap_code;
        x.run.reason = out.err.msg;
        x.actors[x.tid].state = Op.Failed;
        action(p, x, Op.Failed);
    } else if out.kind == wrt::OutcomeKind.Returned {
        x.actors[x.tid].state = Op.Done;
        action(p, x, Op.Done);
    } else if out.kind != wrt::OutcomeKind.Paused { return failure("unsupported scheduled termination"); }
    return check_actions(x);
}

// Verify parked operands, frames, locals and private memories. Dense
// words are bounded to 1 MiB per Store. Compare them directly in memory
// and defer hashing until serialization via state_digest. Retain only the
// digest of the larger sparse layout, including chunk addresses.
fn store_digest(s: const wrt::Store&, d: Session&, x: Machine&, out: u8[>..]&) -> wtype::Error {
    var data: u8[>..] = [];
    binary::write_u64le(data, s.total_mem_bytes);
    binary::write_u32le(data, s.globals.len as u32);
    for g in s.globals {
        if g.val.kind == wtype::ValKind.Ref || g.val.kind == wtype::ValKind.V128 {
            return failure("unsupported scheduled global");
        }
        binary::write_u64le(data, g.val.lo);
    }
    binary::write_u32le(data, s.datas.len as u32);
    for seg in s.datas { data.push(if seg.dropped { 1 } else { 0 }); }
    binary::write_u32le(data, s.elems.len as u32);
    for seg in s.elems { data.push(if seg.dropped { 1 } else { 0 }); }
    binary::write_u32le(data, s.frames.len as u32);
    for f in s.frames {
        binary::write_u32le(data, f.func_addr);
        binary::write_i64le(data, f.ip);
        binary::write_i64le(data, f.locals_base);
        binary::write_i64le(data, f.stack_base);
        binary::write_i64le(data, f.labels_base);
    }
    binary::write_u32le(data, s.labels.len as u32);
    for label in s.labels {
        binary::write_u32le(data, label.opcode);
        binary::write_i64le(data, label.stack_height);
        binary::write_i64le(data, label.arity);
        binary::write_i64le(data, label.target_ip);
        binary::write_i64le(data, label.open_ip);
    }
    binary::write_u32le(data, s.locals.len as u32);
    for v in s.locals {
        if v.kind == wtype::ValKind.Ref { return failure("unsupported parked reference"); }
        binary::write_u64le(data, v.lo); binary::write_u64le(data, v.hi);
    }
    binary::write_u32le(data, s.stack.len as u32);
    for v in s.stack {
        if v.kind == wtype::ValKind.Ref { return failure("unsupported parked reference"); }
        binary::write_u64le(data, v.lo); binary::write_u64le(data, v.hi);
    }
    binary::write_u32le(data, s.mem_pages.len as u32);
    for page in s.mem_pages {
        binary::write_u64le(data, page.index);
        binary::write_i64le(data, page.start);
    }
    binary::write_u32le(data, s.fast_mem0.len as u32);
    let end = x.dense + s.fast_mem0.len;
    if x.run.mode == Mode.Record { d.dense.append(s.fast_mem0); }
    else if end > d.dense.len || d.dense[x.dense..end] != s.fast_mem0[..] {
        return failure("worker dense memory diverged");
    }
    x.dense = end;
    wrt::sha256_pair(data, s.mem_chunks, out);
    return wtype::err_ok();
}

fn finish_workers(d: Session&, p: Schedule&, x: Machine&, terminal: u8[>..]&, prefix_len: i64, scan: bool) -> wtype::Error {
    if x.run.stop == 0 || x.count < 2 { return failure("expected a mapped thread_spawn program"); }
    if x.run.observation != p.reads.len { return failure("unused scheduled inputs"); }
    let replay = x.run.mode == Mode.Replay;
    if !replay && x.choice < prefix_len { return failure("unused schedule choices"); }
    if x.run.event != p.actions.len || x.run.stop != d.stops.len || x.choice != p.choices.len ||
        x.turn != p.turns.len || x.choice != p.masks.len || p.conflicts.len != min(256, x.conflicts) {
        return failure("incomplete scheduled replay");
    }
    binary::write_u64le(terminal, x.fuel);
    if !scan { wrt::sha256(x.packets, terminal); }
    for cell in x.cells { binary::write_i64le(terminal, cell.value); }
    for mutex in x.locks { binary::write_i64le(terminal, mutex.owner); }
    for msg in x.queue { terminal.push(if msg.taken { 1 } else { 0 }); }
    for i in x.count {
        let a = x.actors[i];
        binary::write_u64le(terminal, a.meta);
        var owner = -1;
        if a.state == Op.WaitLock { owner = x.locks[a.key].owner; }
        if a.state == Op.WaitJoin { owner = a.key; }
        let wait = Wait { a.state, a.key, owner, a.last };
        if !replay { p.blocked[i] = wait; }
        else if wait != p.blocked[i] { return failure("worker waits diverged"); }
    }
    if replay {
        if x.dense != d.dense.len || x.run.trap != d.trap || x.run.reason[..] != d.reason[..] || x.bytes != d.memory_bytes ||
            p.failed != x.trapped || x.deadlocked != p.deadlocked || p.count != x.count ||
            p.conflict_count != x.conflicts || p.duplicate != x.duplicate || p.original != x.original ||
            p.remaining != x.fuel || p.dispatches != x.run.dispatches || terminal[..] != p.terminal[..] {
            return failure("worker terminal state diverged");
        }
        p.verified = true;
    } else {
        d.trap = x.run.trap; d.reason = x.run.reason; d.memory_bytes = x.bytes;
        p.failed = x.trapped; p.deadlocked = x.deadlocked; p.count = x.count;
        p.conflict_count = x.conflicts; p.duplicate = x.duplicate; p.original = x.original;
        p.dispatches = x.run.dispatches;
        p.remaining = x.fuel;
        if !scan { p.terminal.append(terminal); d.complete = true; }
    }
    return wtype::err_ok();
}

// A seek re-executes the original interleaving from clean instances through
// the exact target probe. No worker-local checkpoint can resume a group.
fn run_workers(eng: wrt::Engine&, d: Session&, p: Schedule&, prefix: const u8[:],
               execution: Execution = Execution.Record, until: i64 = -1) -> wtype::Error {
    let replay = execution == Execution.Replay;
    let strict = execution == Execution.Exact;
    let scan = execution == Execution.Scan;
    let normal = execution == Execution.Normal;
    if normal && p.frozen { return failure("cannot benchmark frozen inputs"); }
    if !normal && d.points.len == 0 { return failure("missing debug map for scheduled workers"); }
    if !d.scheduled || eng.engine_id != d.engine_id { return failure("wrong scheduling engine"); }
    if p.input < 0 || p.input > 1000000 || prefix.len > MAX_TURNS { return failure("invalid input or schedule length"); }
    if replay {
        if !d.complete || !p.active || p.engine_id != d.engine_id || until < -1 || until >= d.stops.len || prefix.len != 0 {
            return failure("no scheduled recording at this stop");
        }
        if until < 0 { p.verified = false; }
    } else {
        if until != -1 { return failure("cannot seek during recording"); }
        reset_history(d);
        reset_schedule(p);
        p.engine_id = d.engine_id;
    }
    var x = Machine {
        run:    Run { mode: if replay { Mode.Replay } else if normal { Mode.Normal } else { Mode.Record }, input: p.input, until: until },
        random: p.input + 1, fuel: eng.config.limits.fuel, ..
    };
    var main_store = wrt::Store {};
    var a = wrt::Store {};
    var b = wrt::Store {};
    var c = wrt::Store {};
    var e = wrt::Store {};
    loop {
        let pick = choose_turn(p, x, prefix, strict);
        if !wtype::err_is_ok(pick) { return pick; }
        if x.tid < 0 { break; }
        var err = wtype::err_ok();
        if x.tid == 0 { err = run_turn(eng, main_store, d, p, x); }
        else if x.tid == 1 { err = run_turn(eng, a, d, p, x); }
        else if x.tid == 2 { err = run_turn(eng, b, d, p, x); }
        else if x.tid == 3 { err = run_turn(eng, c, d, p, x); }
        else { err = run_turn(eng, e, d, p, x); }
        if !wtype::err_is_ok(err) { return err; }
        if x.run.paused { return wtype::err_ok(); }
        if x.trapped >= 0 { break; }
    }
    if until >= 0 { return failure("scheduled execution ended before target"); }
    if normal {
        if x.count < 2 { return failure("expected a thread_spawn program"); }
        if x.choice < prefix.len { return failure("unused schedule choices"); }
        p.dispatches = x.run.dispatches;
        p.failed = x.trapped;
        p.deadlocked = x.deadlocked;
        return wtype::err_ok();
    }
    var terminal: u8[>..] = [];
    if !scan {
        for i in x.count {
            if !x.actors[i].started { continue; }
            var err = wtype::err_ok();
            if i == 0 { err = store_digest(main_store, d, x, terminal); }
            else if i == 1 { err = store_digest(a, d, x, terminal); }
            else if i == 2 { err = store_digest(b, d, x, terminal); }
            else if i == 3 { err = store_digest(c, d, x, terminal); }
            else { err = store_digest(e, d, x, terminal); }
            if !wtype::err_is_ok(err) { return err; }
        }
    }
    return finish_workers(d, p, x, terminal, prefix.len, scan);
}
