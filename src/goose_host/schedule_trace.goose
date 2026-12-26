namespace wdebug;

import std;
import binary;
import types.error;
import runtime.store;
import runtime.digest;
import goose_host.schedule;
import goose_host.trace;

// Only guest bytes, contested choices and captured observations are inputs.
// Re-execute and verify all other state, including forced turns and waits.
const SCHEDULE_MAGIC: const u8[:] = "GSPW0001";
const SCHEDULE_LIMIT: i64         = 1048576 + 10 * MAX_EVENTS + MAX_TURNS + 89;

fn action_name(op: Op) -> const u8[:] {
    return match op {
        Disabled => "ready", Point => "probe", Input => "input", Clock => "clock", Random => "random",
        Dispatch => "dispatch", Abort => "abort", Spawn => "spawn", Join => "join",
        Hardware => "hardware_threads", Send => "send", Receive => "receive", Poll => "poll",
        Load => "load", Store => "store", AtomicLoad => "atomic_load", Cas => "cas",
        Lock => "lock", Unlock => "unlock", Yield => "yield", WaitJoin => "wait_join",
        WaitReceive => "wait_receive", WaitLock => "wait_lock", Done => "done", Failed => "trap",
    };
}

fn schedule_digest(d: const Session&, p: const Schedule&, out: u8[>..]&) {
    var data: u8[>..] = [];
    state_digest(d, data);
    binary::write_i64le(data, p.input);
    data.push(if p.synthetic { 1 } else { 0 });
    for s in d.stops { data.push(s.tid as u8); }
    binary::write_u32le(data, p.turns.len as u32);
    for t in p.turns {
        data.push(t.tid as u8);
        data.push(t.ready as u8);
        binary::write_i64le(data, t.stop);
        binary::write_i64le(data, t.event);
    }
    binary::write_u32le(data, p.actions.len as u32);
    for a in p.actions {
        data.push(a.tid as u8);
        data.append(action_name(a.op));
        data.push(0);
        binary::write_i64le(data, a.stop);
        binary::write_i64le(data, a.key);
        binary::write_i64le(data, a.value);
        binary::write_i64le(data, a.extra);
        binary::write_i64le(data, a.expected);
        binary::write_i64le(data, a.requested);
        for n in a.epoch.stamps { binary::write_i64le(data, n); }
    }
    binary::write_i64le(data, p.conflict_count);
    for pair in p.conflicts {
        binary::write_i64le(data, pair.earlier);
        binary::write_i64le(data, pair.later);
    }
    binary::write_i64le(data, p.duplicate);
    binary::write_i64le(data, p.original);
    binary::write_i64le(data, p.failed);
    data.push(if p.deadlocked { 1 } else { 0 });
    wrt::sha256_pair(data, p.terminal, out);
}

fn save_schedule(raw: const u8[:], d: const Session&, p: const Schedule&, out: u8[>..]&) -> wtype::Error {
    if !d.complete || !d.scheduled || !p.verified || p.engine_id != d.engine_id || raw.len > 1048576 ||
        p.choices.len > MAX_TURNS || p.reads.len > MAX_EVENTS { return failure("cannot save unverified schedule"); }
    out.clear();
    out.append(SCHEDULE_MAGIC);
    binary::write_u32le(out, raw.len as u32);
    binary::write_u32le(out, p.input as u32);
    binary::write_u32le(out, p.choices.len as u32);
    binary::write_u32le(out, p.reads.len as u32);
    out.push(if p.synthetic { 1 } else { 0 });
    out.append(raw);
    out.append(p.choices);
    for r in p.reads {
        out.push(r.tid as u8);
        out.push(event_tag(r.op));
        binary::write_i64le(out, r.value);
    }
    schedule_digest(d, p, out);
    var digest: u8[>..] = [];
    wrt::sha256(out, digest);
    out.append(digest);
    return wtype::err_ok();
}

fn open_schedule(eng: wrt::Engine&, d: Session&, p: Schedule&, trace: const u8[:]) -> wtype::Error {
    if trace.len < 89 || trace.len > SCHEDULE_LIMIT || trace[..8] != SCHEDULE_MAGIC {
        return failure("invalid schedule format or size");
    }
    var digest: u8[>..] = [];
    wrt::sha256(trace[..trace.len - 32], digest);
    if digest[..] != trace[trace.len - 32..] { return failure("recording checksum mismatch"); }
    var r = binary::reader(trace[8..trace.len - 64]);
    let size, ok = binary::read_u32le(r);
    let input, read_input = binary::read_u32le(r);
    let choices, valid = binary::read_u32le(r);
    let count, read_count = binary::read_u32le(r);
    let flags, flagged = binary::read_u8(r);
    if !ok || !read_input || !valid || !read_count || !flagged || flags > 1 || input > 1000000 ||
        size > 1048576 || count > MAX_EVENTS || choices > MAX_TURNS ||
        trace.len != 89 + size + choices + 10 * count { return failure("invalid schedule header"); }
    let raw, present = binary::read_bytes(r, size);
    let path, has_path = binary::read_bytes(r, choices);
    if !present || !has_path { return failure("truncated scheduled module or choices"); }
    p.input = input;
    p.synthetic = flags == 1;
    p.frozen = true;
    p.reads.clear();
    for i in count {
        let id, have_id = binary::read_u8(r);
        let tag, tagged = binary::read_u8(r);
        let value, read = binary::read_i64le(r);
        if !have_id || !tagged || !read || id >= ACTORS || tag < 1 || tag > 3 ||
            (tag == 1 && value != input) { return failure("invalid scheduled input"); }
        let op = if tag == 1 { Op.Input } else if tag == 2 { Op.Clock } else { Op.Random };
        p.reads.push(Sample { id, op, value });
    }
    let e = prepare(eng, d, raw, true);
    if !wtype::err_is_ok(e) { return e; }
    let err = run_workers(eng, d, p, path, Execution.Exact);
    if !wtype::err_is_ok(err) { return err; }
    digest.clear();
    schedule_digest(d, p, digest);
    if digest[..] != trace[trace.len - 64..trace.len - 32] {
        d.complete = false;
        return failure("recorded schedule diverged");
    }
    return run_workers(eng, d, p, "", Execution.Replay);
}

// Compare a different build only when all turns (including forced turns)
// match. Source locations, shared accesses and results may differ.
fn compare_schedule(eng: wrt::Engine&, d: Session&, p: Schedule&, source: const Schedule&) -> wtype::Error {
    if !source.verified { return failure("unverified reference schedule"); }
    p.frozen = true;
    p.input = source.input;
    p.synthetic = source.synthetic;
    p.reads.clear();
    p.reads.append(source.reads);
    let err = run_workers(eng, d, p, source.choices, Execution.Exact);
    if !wtype::err_is_ok(err) { return err; }
    if p.turns.len != source.turns.len { return failure("comparison changed schedule length"); }
    for t, i in p.turns {
        if t.tid != source.turns[i].tid || t.ready != source.turns[i].ready {
            return failure("comparison changed runnable workers");
        }
    }
    return run_workers(eng, d, p, "", Execution.Replay);
}
