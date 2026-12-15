namespace wwasi;

import std;
import os;
import types.error;
import types.types;
import runtime.store;
import wasi.errors;
import wasi.native;
import binary;

fn wasi_deterministic_clock(s: wrt::Store&, realtime: u64, monotonic: u64, resolution: u64, step: u64) {
    s.wasi_virtual_clock = true;
    s.wasi_realtime = realtime;
    s.wasi_monotonic = monotonic;
    s.wasi_resolution = if resolution == 0 { 1 } else { resolution };
    s.wasi_auto_step = step;
}

fn advance_ns(base: u64, delta: u64) -> u64 {
    if delta > 0xffffffffffffffff - base { return 0xffffffffffffffff; }
    return base + delta;
}

fn wasi_advance(s: wrt::Store&, ns: u64) {
    s.wasi_monotonic = advance_ns(s.wasi_monotonic, ns);
    s.wasi_realtime = advance_ns(s.wasi_realtime, ns);
}

fn wasi_peek_time(s: const wrt::Store&, id: u32) -> u64 {
    if s.wasi_virtual_clock { return if id == 0 { s.wasi_realtime } else { s.wasi_monotonic }; }
    if id == 0 { return time_ns() as! u64; }
    return (clock_ns() as! u64) - s.wasi_clock_origin;
}

fn wasi_deterministic_random(s: wrt::Store&, seed: u64) {
    s.wasi_seeded = true;
    s.wasi_seed = seed;
    s.wasi_insecure_state = 0;
    s.wasi_has_seed_pair = false;
    s.wasi_p3_seeded = false;
}

// SplitMix64, with a new little-endian word for each partial final chunk.
fn wasi_random_word(s: wrt::Store&) -> u64 {
    s.wasi_seed += 0x9e3779b97f4a7c15;
    return splitmix64(s.wasi_seed);
}

fn splitmix64(state: u64) -> u64 {
    var z = state;
    z = (z ^ (z >> 30)) * 0xbf58476d1ce4e5b9;
    z = (z ^ (z >> 27)) * 0x94d049bb133111eb;
    return z ^ (z >> 31);
}

fn wasi_random_fill(s: wrt::Store&, dst: u8[:]) -> bool {
    if !s.wasi_seeded { return dst.len == 0 || random_bytes(dst); }
    var word: u64 = 0;
    for i in dst.len {
        if (i & 7) == 0 { word = wasi_random_word(s); }
        dst[i] = word as! u8;
        word >>= 8;
    }
    return true;
}

struct PollEvent {
    fd: i64 = -1,
    userdata: u64 = 0,
    tag: u8 = 0,
    error: u32 = 0,
    nbytes: u64 = 0,
    flags: u16 = 0,
    delay: u64 = 0,
}

fn stdio_event(s: const wrt::Store&, event: PollEvent, id: u32) -> PollEvent {
    var ev = event;
    let tag = ev.tag;
    if id > 2 { ev.error = ERRNO_BADF; }
    else if (tag == 1) != (id == 0) { ev.error = ERRNO_NOTCAPABLE; }
    else if tag == 2 { ev.nbytes = 65536; }
    else if s.wasi_inherit_stdin { ev.error = ERRNO_NOSYS; }
    else {
        ev.nbytes = (s.wasi_stdin.len - s.wasi_stdin_pos) as u64;
        if ev.nbytes == 0 { ev.flags = 1; }
    }
    return ev;
}

fn poll_oneoff(s: wrt::Store&, mem: u32) -> wtype::Error {
    return poll_with(s, mem) { ev, id => stdio_event(s, ev, id) };
}

// Immediate guest events precede kernel readiness, even when the guest
// subscribed to the inherited streams first. Only report an expired clock
// when the descriptor poll timed out.
fn poll_inherited(s: const wrt::Store&, pending: const PollEvent[:], timeout: u64,
                  events: PollEvent[>..]&) -> i64 {
    var fds: u8[>..] = [];
    for ev in pending {
        binary::write_u32le(fds,ev.fd as u32);
        binary::write_u32le(fds,if ev.tag == 1 { 1 } else { 4 });
    }
    let start = clock_ns();
    let finite = events.len != 0;
    loop {
        if s.cancelled || (s.epoch_deadline >= 0 && clock_ns() >= s.epoch_deadline) { return -4; }
        var ms: i64 = -1;
        if timeout == 0 || (finite && s.wasi_virtual_clock) { ms = 0; }
        else if finite {
            let elapsed = (clock_ns()-start) as! u64;
            if elapsed >= timeout { ms = 0; }
            else {
                let left = (timeout-elapsed-1)/1000000+1;
                ms = if left > 2147483647 { 2147483647 } else { left as i64 };
            }
        }
        if s.epoch_deadline >= 0 && (ms < 0 || ms > 10) { ms = 10; }
        let count = native_socket(9,0,ms,fds);
        if count == -4 { continue; }
        if count < 0 { return count; }
        if count == 0 {
            if ms == 0 || (finite && ((clock_ns()-start) as! u64) >= timeout) { return 0; }
            continue;
        }
        for item,i in pending {
            let flags = fds[i*8+6];
            if flags == 0 { continue; }
            var ev = item;
            if (flags & 32) != 0 { ev.error = ERRNO_BADF; }
            else if (flags & 8) != 0 && (flags & 21) == 0 { ev.error = ERRNO_IO; }
            else {
                if (flags & 16) != 0 { ev.flags = 1; }
                var empty: u8[0] = [];
                if ev.tag == 1 {
                    let available = native_socket(12,ev.fd,0,empty);
                    if available >= 0 {
                        ev.nbytes = available as u64;
                        if available == 0 && (flags & 1) != 0 { ev.flags = 1; }
                    } else if (flags & 1) != 0 { ev.nbytes = 1; }
                } else {
                    ev.nbytes = if native_socket(13,ev.fd,0,empty) == 1 { 4096 } else { 65536 };
                }
            }
            events.push(ev);
        }
        return count;
    }
}

fn poll_with<Ready>(s: wrt::Store&, mem: u32) -> wtype::Error {
    let count_ptr: u64 = wtype::val_as_u32(s.stack.pop());
    let n: u64 = wtype::val_as_u32(s.stack.pop());
    var output: u64 = wtype::val_as_u32(s.stack.pop());
    var input: u64 = wtype::val_as_u32(s.stack.pop());
    if n == 0 { return errno(s, ERRNO_INVAL); }
    if n > 0xffffffff / 48 || !wrt::mem_check_range(s, mem, input, 48 * n)
        || !wrt::mem_check_range(s, mem, output, 32 * n) || !wrt::mem_check_range(s, mem, count_ptr, 4) {
        return errno(s, ERRNO_FAULT);
    }

    // Subscriptions may overlap the output. Read them all before writing.
    var events: PollEvent[>..] = [];
    var pending: PollEvent[>..] = [];
    var earliest: u64 = 0xffffffffffffffff;
    for _ in n as i64 {
        let data, _ = wrt::mem_load_u64(s, mem, input);
        let tag = wrt::mem_read_u8(s, mem, input + 8);
        let id, _ = wrt::mem_load_u32(s, mem, input + 16);
        var ev = PollEvent { userdata: data, tag: tag, .. };
        if tag == 0 {
            if id > 3 { ev.error = ERRNO_INVAL; }
            else {
                let timeout, _ = wrt::mem_load_u64(s, mem, input + 24);
                let flags, _ = wrt::mem_load_u16(s, mem, input + 40);
                let base: u64 = if (flags & 1) != 0 { wasi_peek_time(s, id) } else { 0 };
                if timeout > base { ev.delay = timeout - base; }
            }
        } else if tag == 1 || tag == 2 {
            ev = Ready(ev, id);
        } else { return errno(s, ERRNO_INVAL); }
        if ev.fd >= 0 { pending.push(ev); }
        else {
            if ev.delay < earliest { earliest = ev.delay; }
            events.push(ev);
        }
        input += 48;
    }
    var waited = false;
    if pending.len != 0 {
        let ready = poll_inherited(s,pending,earliest,events);
        if ready == -4 { return wtype::err_new(wtype::ErrorKind.ResourceLimit,"execution interrupted"); }
        if ready < 0 { return errno(s,ERRNO_IO); }
        if ready > 0 { earliest = 0; }
        else { waited = !s.wasi_virtual_clock; }
    }
    if earliest > 0 && !waited {
        if s.wasi_virtual_clock { wasi_advance(s, earliest); }
        else {
            let start = clock_ns();
            while true {
                if s.epoch_deadline >= 0 && clock_ns() >= s.epoch_deadline {
                    return wtype::err_new(wtype::ErrorKind.ResourceLimit,"execution interrupted");
                }
                if s.cancelled { return wtype::err_new(wtype::ErrorKind.ResourceLimit, "execution cancelled during poll_oneoff"); }
                let elapsed = (clock_ns() - start) as! u64;
                if elapsed >= earliest { break; }
                let ms = (earliest - elapsed - 1) / 1000000 + 1;
                sleep_ms(if ms > 10 { 10 } else { ms as i64 });
            }
        }
    }
    var count: u32 = 0;
    for ev in events {
        if ev.delay != earliest { continue; }
        let _ = wrt::mem_store_u64(s, mem, output, ev.userdata);
        let _ = wrt::mem_store_u64(s, mem, output + 8, (ev.error as u64) | ((ev.tag as u64) << 16));
        let _ = wrt::mem_store_u64(s, mem, output + 16, ev.nbytes);
        let _ = wrt::mem_store_u64(s, mem, output + 24, ev.flags);
        output += 32;
        count += 1;
    }
    let _ = wrt::mem_store_u32(s, mem, count_ptr, count);
    return errno(s, ERRNO_SUCCESS);
}
