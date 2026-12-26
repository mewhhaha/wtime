namespace wdebug;

import std;
import binary;
import types.error;
import runtime.store;
import runtime.digest;
import goose_host.replay;

// Portable recordings contain data only. Rebuild all stops, stack links and
// checkpoints through the ordinary restricted interpreter when reopening.
const TRACE_MAGIC: const u8[:] = "GSRW0001";
const TRACE_LIMIT: i64 = 1048576 + 9 * MAX_EVENTS + 80;

fn reuse_inputs(source: const Session&, target: Session&) -> wtype::Error {
    if !source.complete { return failure("no complete recording"); }
    target.reads.clear();
    target.frozen = true;
    for event in source.events {
        if event.op != Op.Dispatch { target.reads.push(event); }
    }
    return wtype::err_ok();
}

fn event_tag(op: Op) -> u8 {
    if op == Op.Input { return 1; }
    if op == Op.Clock { return 2; }
    if op == Op.Random { return 3; }
    return 4;
}

// Canonical little-endian transcript and terminal state. Sparse addresses and
// allocated bytes are both included. These digests detect accidental damage,
// not authorship. Never trust a file just because the checksums agree.
fn state_digest(d: const Session&, out: u8[>..]&) {
    var state: u8[>..] = [];
    let trap: u32 = match d.trap {
        None => 0, Unreachable => 1, MemoryOutOfBounds => 2, TableOutOfBounds => 3,
        IntegerDivisionByZero => 4, IntegerOverflow => 5, InvalidConversionToInteger => 6,
        IndirectCallTypeMismatch => 7, NullReference => 8, UnalignedAtomic => 9,
        Other => 10, Interrupt => 11,
    };
    binary::write_u32le(state, trap);
    binary::write_u32le(state, d.reason.len as u32);
    state.append(d.reason);
    binary::write_u32le(state, d.events.len as u32);
    for e in d.events {
        state.push(event_tag(e.op));
        binary::write_i64le(state, e.value);
    }
    binary::write_u32le(state, d.stops.len as u32);
    for stop in d.stops {
        binary::write_u32le(state, stop.point);
        binary::write_u32le(state, stop.depth as u32);
        binary::write_u32le(state, stop.event_count as u32);
    }
    binary::write_u32le(state, d.values.len as u32);
    for v in d.values { binary::write_i64le(state, v); }
    binary::write_u32le(state, d.globals.len as u32);
    for g in d.globals { binary::write_u64le(state, g); }
    binary::write_u64le(state, d.memory_bytes);
    binary::write_u32le(state, d.pages.len as u32);
    for p in d.pages {
        binary::write_u32le(state, p.addr);
        binary::write_u64le(state, p.index);
        binary::write_i64le(state, p.start);
    }
    binary::write_u32le(state, d.dense.len as u32);
    for word in d.dense { binary::write_u32le(state, word); }
    wrt::sha256_pair(state, d.memory, out);
}

fn save_trace(raw: const u8[:], d: const Session&, out: u8[>..]&) -> wtype::Error {
    if !d.complete || d.scheduled || raw.len > 1048576 || d.events.len > MAX_EVENTS { return failure("cannot save recording"); }
    var n: u32 = 0;
    for e in d.events { if e.op != Op.Dispatch { n++; } }
    out.clear();
    out.append(TRACE_MAGIC);
    binary::write_u32le(out, raw.len as u32);
    binary::write_u32le(out, n);
    out.append(raw);
    for e in d.events {
        if e.op != Op.Dispatch {
            out.push(event_tag(e.op));
            binary::write_i64le(out, e.value);
        }
    }
    state_digest(d, out);
    var digest: u8[>..] = [];
    wrt::sha256(out, digest);
    out.append(digest);
    return wtype::err_ok();
}

fn open_trace(eng: wrt::Engine&, d: Session&, trace: const u8[:], run: Run&) -> wtype::Error {
    if trace.len < 80 || trace.len > TRACE_LIMIT || trace[..8] != TRACE_MAGIC {
        return failure("invalid recording format or size");
    }
    var digest: u8[>..] = [];
    wrt::sha256(trace[..trace.len - 32], digest);
    if digest[..] != trace[trace.len - 32..] { return failure("recording checksum mismatch"); }
    var r = binary::reader(trace[8..trace.len - 64]);
    let size, ok = binary::read_u32le(r);
    let count, valid = binary::read_u32le(r);
    if !ok || !valid || size > 1048576 || count > MAX_EVENTS ||
        trace.len != 80 + size + 9 * count { return failure("invalid recording lengths"); }
    let raw, present = binary::read_bytes(r, size);
    if !present { return failure("truncated recorded module"); }
    d.frozen = true;
    for i in count {
        let tag, tagged = binary::read_u8(r);
        let value, read = binary::read_i64le(r);
        if !tagged || !read || tag < 1 || tag > 3 || (tag == 1 && (value < 0 || value > 1000000)) {
            return failure("invalid recorded input");
        }
        let op = if tag == 1 { Op.Input } else if tag == 2 { Op.Clock } else { Op.Random };
        d.reads.push(Event { op, value });
    }
    let e = prepare(eng, d, raw);
    if !wtype::err_is_ok(e) { return e; }
    if run.mode != Mode.Record { return failure("expected fresh recording run"); }
    let err = execute(eng, d, run);
    if !wtype::err_is_ok(err) { return err; }
    digest.clear();
    state_digest(d, digest);
    if digest[..] != trace[trace.len - 64..trace.len - 32] {
        d.complete = false;
        return failure("recorded state diverged");
    }
    return wtype::err_ok();
}
