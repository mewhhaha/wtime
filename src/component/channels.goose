namespace wcomp;

import types.error;
import types.types;
import runtime.store;
import component.linker;
import component.indirect;
import component.transfers;
import component.resource;
import component.error;
import wasi.reactor;

let CHANNEL_BLOCKED: u32 = 0xffffffff;
let CHANNEL_DROPPED: u32 = 1;
let CHANNEL_CANCELLED: u32 = 2;

// Keep a reference until the first release of capacity or cancellation.
// Reactor notifications can coalesce. Each registration is consumed once.
fn register_buffer_waker(inst: ComponentInstance&, w: wwasi::ReactorWaker) -> u64 {
    let token = inst.next_buffer_token;
    if w.address <= 0 || token == 0 { return 0; }
    inst.next_buffer_token = if token == 0xffffffffffffffff { 0 } else { token+1 };
    inst.buffer_wakers.push(BufferWaker { token, wwasi::waker_clone(w) });
    return token;
}

fn unregister_buffer_waker(inst: ComponentInstance&, token: u64) {
    for i in inst.buffer_wakers.len {
        if inst.buffer_wakers[i].token == token {
            wwasi::waker_close(inst.buffer_wakers[i].waker);
            let last = inst.buffer_wakers.len-1;
            if i != last { inst.buffer_wakers[i] = inst.buffer_wakers[last]; }
            inst.buffer_wakers.resize(last, BufferWaker { 0, wwasi::ReactorWaker {} });
            return;
        }
    }
}

fn release_buffer_wakers(inst: ComponentInstance&, wake: bool = false) {
    for i in inst.buffer_wakers.len {
        if wake { let _ = wwasi::reactor_wake(inst.buffer_wakers[i].waker); }
        wwasi::waker_close(inst.buffer_wakers[i].waker);
    }
    inst.buffer_wakers.clear();
}

fn free_buffered(inst: ComponentInstance&, count: i64) {
    if count == 0 { return; }
    inst.buffered_items -= count;
    if inst.buffer_wakers.len != 0 { release_buffer_wakers(inst, true); }
}

fn channel_capacity(inst: const ComponentInstance&) -> i64 {
    let n = inst.limits.max_list_elements;
    return (if n < 65536 { n } else { 65536 })-inst.buffered_items;
}

fn channel_element(inst: const ComponentInstance&, ty: i64) -> i64 {
    return inst.bindings.fields[inst.bindings.types[ty-128].first].ty;
}

// Slots are reusable. Guest-visible endpoint numbers never alias a dropped end.
fn new_channel(inst: ComponentInstance&, ty: i64, scope: i64 = 0) -> i64, ComponentError {
    if !channel_type(inst.bindings, ty) { return -1, canon_error("expected a stream or future"); }
    if inst.live_handles+2 > inst.limits.max_resource_handles || inst.next_channel >= 0xffffffff {
        return -1, component_error(ComponentErrorKind.LimitExceeded, "async handle limit exceeded");
    }
    var index = inst.channels.len;
    for i in index {
        if inst.channels[i].reader == 0 && inst.channels[i].writer == 0 { index = i; break; }
    }
    let ch = Channel { scope: scope, ty: ty, reader: inst.next_channel as u32, writer: (inst.next_channel+1) as u32, .. };
    inst.next_channel += 2;
    inst.live_handles += 2;
    if index == inst.channels.len { inst.channels.push(ch); }
    else { inst.channels[index] = ch; }
    return index, ComponentError {};
}

fn find_channel(inst: const ComponentInstance&, ty: i64, handle: u32, read: bool, scope: i64 = 0) -> i64 {
    if handle == 0 { return -1; }
    for i in inst.channels.len {
        let ch = inst.channels[i];
        if ch.scope == scope && ch.ty == ty && (!read || (ch.forward < 0 && !ch.held)) && (if read { ch.reader } else { ch.writer }) == handle
            && (ch.host == 0 || ch.host_reads != read) { return i; }
    }
    return -1;
}

fn byte_stream(inst: const ComponentInstance&, index: i64) -> bool {
    let elem = channel_element(inst, inst.channels[index].ty);
    return elem == U8 || elem == S8;
}

// Queue stride, including one accounting byte for each unit. A unit
// never has a guest memory address, even for a suspended read.
fn stream_width(inst: const ComponentInstance&, index: i64) -> i64 {
    let elem = channel_element(inst, inst.channels[index].ty);
    if elem == 0 { return 1; }
    if inst.channels[index].drop_hook != 0 && handle_kind(inst.bindings, elem) == 0x69 { return 4; }
    if elem >= CHAR && elem <= BOOL { return abi_layout(inst.bindings, elem).size; }
    return 0;
}

fn new_bounded_stream(inst: ComponentInstance&, ty: i64, capacity: i64, scope: i64 = 0) -> i64, ComponentError {
    if capacity < 0 || !channel_type(inst.bindings, ty) || inst.bindings.types[ty-128].tag != 0x66 {
        return -1, canon_error("invalid bounded stream");
    }
    let i, e = new_channel(inst, ty, scope);
    if i >= 0 && capacity < inst.channels[i].capacity { inst.channels[i].capacity = capacity; }
    return i, e;
}

fn new_reserved_future(inst: ComponentInstance&, ty: i64, scope: i64 = 0) -> i64, ComponentError {
    if !channel_type(inst.bindings, ty) || inst.bindings.types[ty-128].tag != 0x65 {
        return -1, canon_error("expected a future");
    }
    if channel_capacity(inst) <= 0 {
        return -1, component_error(ComponentErrorKind.LimitExceeded, "async buffered item limit exceeded");
    }
    let i, e = new_channel(inst, ty, scope);
    if i >= 0 {
        inst.channels[i].reserved = true;
        inst.buffered_items += 1;
    }
    return i, e;
}

// A detached waitable keeps only its last notification. Moving between
// sets carries that notification to the tail of the new set.
fn remove_events(events: WaitEvent[>..]&, handle: u32) -> WaitEvent {
    var last = WaitEvent {};
    var keep: i64 = 0;
    for i in events.len {
        let ev = events[i];
        if ev.handle == handle { last = ev; }
        else { events[keep] = ev; keep += 1; }
    }
    events.resize(keep, WaitEvent {});
    return last;
}

fn enqueue_event(inst: ComponentInstance&, ev: WaitEvent) {
    if ev.set == 0 {
        for i in inst.events.len {
            if inst.events[i].handle == ev.handle { inst.events[i] = ev; return; }
        }
    }
    inst.events.push(ev);
}

// Freeze the first delivery count. Later writes belong to the next read.
fn notify_reader(inst: ComponentInstance&, index: i64) {
    let ch = inst.channels[index];
    if !ch.read.pending || ch.delivered { return; }
    var ev = WaitEvent { channel: index, handle: ch.reader, set: ch.read.set, code: 4, payload: CHANNEL_DROPPED };
    if inst.bindings.types[ch.ty-128].tag == 0x65 {
        if ch.ready { ev.payload = 0; }
    } else {
        ev.code = 2;
        if ch.length > 0 {
            let count = ch.length/stream_width(inst, index);
            ev.payload = ((if count < ch.read.count { count } else { ch.read.count }) as u32)<<4;
        }
    }
    inst.channels[index].delivered = true;
    enqueue_event(inst, ev);
}

fn notify_writer(inst: ComponentInstance&, index: i64, status: u32) {
    let ch = inst.channels[index];
    let code: u32 = if inst.bindings.types[ch.ty-128].tag == 0x65 { 5 } else { 3 };
    enqueue_event(inst, WaitEvent { channel: index, handle: ch.writer, set: ch.write_set, code: code, payload: status });
}

// A stream owns one packed span of readable bytes followed by a staged
// write. Keep both charged to the instance until consumed or discarded.
fn erase_bytes(inst: ComponentInstance&, index: i64, first: i64, n: i64) {
    if n == 0 { return; }
    let end = inst.channel_bytes.len-n;
    for j in first..end { inst.channel_bytes[j] = inst.channel_bytes[j+n]; }
    inst.channel_bytes.resize(end, 0);
    free_buffered(inst, n/stream_width(inst, index));
    for i in inst.channels.len {
        if inst.channels[i].first > first { inst.channels[i].first -= n; }
    }
}

fn discard_staged(inst: ComponentInstance&, index: i64) {
    let ch = inst.channels[index];
    erase_bytes(inst, index, ch.first+ch.length, ch.staged);
    inst.channels[index].staged_owner = 0;
    inst.channels[index].staged = 0;
}

fn consume_bytes(inst: ComponentInstance&, index: i64, n: i64) {
    if n == 0 { return; }
    let ch = inst.channels[index];
    erase_bytes(inst, index, ch.first, n);
    inst.channels[index].length -= n;
    if ch.staged > 0 {
        // The producer retries any suffix beyond the completion count.
        let width = stream_width(inst, index);
        let room = ch.capacity*width-inst.channels[index].length;
        let moved = if ch.staged < room { ch.staged } else { room };
        if moved > 0 {
            inst.channels[index].length += moved;
            inst.channels[index].staged -= moved;
            discard_staged(inst, index);
            notify_writer(inst, index, ((moved/width) as u32)<<4);
        }
    }
}

fn reserve_bytes(inst: ComponentInstance&, index: i64, n: i64, staged: bool = false) -> i64 {
    if inst.channels[index].length == 0 { inst.channels[index].first = inst.channel_bytes.len; }
    let pos = inst.channels[index].first+inst.channels[index].length;
    var end = inst.channel_bytes.len;
    for _ in n { inst.channel_bytes.push(0); }
    while end > pos {
        end -= 1;
        inst.channel_bytes[end+n] = inst.channel_bytes[end];
    }
    for i in inst.channels.len {
        if i != index && inst.channels[i].first >= pos { inst.channels[i].first += n; }
    }
    if staged { inst.channels[index].staged = n; }
    else { inst.channels[index].length += n; }
    inst.buffered_items += n/stream_width(inst, index);
    if n > 0 && !staged { notify_reader(inst, index); }
    return pos;
}

// Relay a completed future without allocating another buffer slot. A
// chain can arise when several components pass a body on to a consumer.
// Each hop consumes the source reader and closes the destination writer.
fn relay_future(inst: ComponentInstance&, index: i64) {
    var i = index;
    while inst.channels[i].forward >= 0 {
        let src = inst.channels[i];
        if !src.ready && src.writer != 0 { return; }
        let dest = src.forward;
        if src.ready {
            if inst.channels[dest].reader != 0 {
                inst.channels[dest].value = src.value;
                inst.channels[dest].payload = src.payload;
                inst.channels[dest].detail = src.detail;
                inst.channels[dest].ready = true;
            } else { free_buffered(inst, 1); }
            inst.channels[i].ready = false;
            inst.channels[i].consumed = true;
        }
        inst.channels[i].reader = 0;
        inst.channels[i].read = WaitTarget {};
        let _ = remove_events(inst.events, src.reader);
        inst.channels[i].delivered = false;
        if src.rendezvous {
            inst.channels[i].rendezvous = false;
            notify_writer(inst, i, 0);
        }
        if inst.channels[dest].reserved {
            inst.channels[dest].reserved = false;
            free_buffered(inst, 1);
        }
        inst.channels[i].forward = -1;
        inst.channels[dest].writer = 0;
        inst.channels[dest].write_set = 0;
        inst.live_handles -= 2;
        notify_reader(inst, dest);
        i = dest;
    }
}

fn forward_future(inst: ComponentInstance&, source: i64, target: i64) -> ComponentError {
    let a = inst.channels[source];
    let b = inst.channels[target];
    if a.reader == 0 || a.forward >= 0 || b.writer == 0 || a.ty != b.ty || a.consumed || b.ready || b.consumed {
        return canon_error("invalid future transfer");
    }
    var end = target;
    while inst.channels[end].forward >= 0 { end = inst.channels[end].forward; }
    if end == source { return canon_error("cyclic future transfer"); }
    inst.channels[source].forward = target;
    relay_future(inst, source);
    return ComponentError {};
}

fn close_endpoint(inst: ComponentInstance&, index: i64, read: bool) {
    let ch = inst.channels[index];
    let _ = remove_events(inst.events, if read { ch.reader } else { ch.writer });
    if ch.reserved {
        inst.channels[index].reserved = false;
        free_buffered(inst, 1);
    }
    if ch.staged > 0 || ch.rendezvous {
        discard_staged(inst, index);
        inst.channels[index].rendezvous = false;
        if read { notify_writer(inst, index, CHANNEL_DROPPED); }
        else if ch.rendezvous {
            inst.channels[index].ready = false;
            free_buffered(inst, 1);
        }
    }
    if read {
        consume_bytes(inst, index, inst.channels[index].length);
        if inst.channels[index].ready {
            inst.channels[index].ready = false;
            free_buffered(inst, 1);
        }
        inst.channels[index].reader = 0;
        inst.channels[index].read = WaitTarget {};
        inst.channels[index].delivered = false;
    } else {
        inst.channels[index].writer = 0;
        inst.channels[index].write_set = 0;
        notify_reader(inst, index);
        relay_future(inst, index);
    }
    inst.live_handles -= 1;
}

fn resolve_future(inst: ComponentInstance&, index: i64, value: ComponentVal, rendezvous: bool = false) -> u32, ComponentError {
    let ch = inst.channels[index];
    if ch.reader == 0 { return CHANNEL_DROPPED, ComponentError {}; }
    if ch.ready || ch.consumed { return 0, canon_error("future already written"); }
    if value.ty != channel_element(inst, ch.ty) { return 0, canon_error("future payload type mismatch"); }
    if !ch.reserved && channel_capacity(inst) <= 0 { return CHANNEL_BLOCKED, ComponentError {}; }
    // Keep the selected variant and its optional scalar detail outside
    // the transient child arena, which is rewound after canonical lowering.
    if value.first >= 0 {
        if discriminants(inst.bindings, value.ty) == 0 || value.first >= inst.children.len {
            return 0, canon_error("unsupported future payload");
        }
        let child = inst.children[value.first];
        if child.ty == STRING || list_element(inst.bindings, child.ty) != 0 {
            return 0, canon_error("unsupported future payload");
        }
        if child.first >= 0 {
            if discriminants(inst.bindings, child.ty) == 0 || child.first >= inst.children.len {
                return 0, canon_error("unsupported nested future payload");
            }
            let detail = inst.children[child.first];
            if detail.first >= 0 || detail.ty == STRING || list_element(inst.bindings, detail.ty) != 0 {
                return 0, canon_error("unsupported nested future payload");
            }
            inst.channels[index].detail = detail;
        }
        inst.channels[index].payload = child;
    }
    inst.channels[index].value = value;
    inst.channels[index].ready = true;
    if ch.reserved { inst.channels[index].reserved = false; }
    else { inst.buffered_items += 1; }
    inst.channels[index].rendezvous = rendezvous && !ch.read.pending;
    notify_reader(inst, index);
    relay_future(inst, index);
    return if inst.channels[index].rendezvous { CHANNEL_BLOCKED } else { 0 }, ComponentError {};
}

fn future_value(inst: ComponentInstance&, index: i64) -> ComponentVal {
    let ch = inst.channels[index];
    var value = ch.value;
    if value.first >= 0 {
        var payload = ch.payload;
        if payload.first >= 0 {
            payload.first = inst.children.len;
            inst.children.push(ch.detail);
        }
        value.first = inst.children.len;
        inst.children.push(payload);
    }
    return value;
}

fn consume_future(inst: ComponentInstance&, index: i64) {
    if inst.channels[index].rendezvous {
        inst.channels[index].rendezvous = false;
        notify_writer(inst, index, 0);
    }
    inst.channels[index].ready = false;
    inst.channels[index].consumed = true;
    free_buffered(inst, 1);
}

fn read_future(s: wrt::Store&, inst: ComponentInstance&, index: i64, mem: i64, ptr: u64) -> u32, ComponentError {
    let ch = inst.channels[index];
    if ch.consumed { return 0, canon_error("future already read"); }
    if !ch.ready { return if ch.writer == 0 { CHANNEL_DROPPED } else { CHANNEL_BLOCKED }, ComponentError {}; }
    if ch.value.ty != 0 {
        let mark = inst.children.len;
        let val = future_value(inst, index);
        let base = inst.transfers.len;
        let next, _, e = store_payload(s, inst, mem, ptr, val);
        finish_transfers(inst, base, e.kind != ComponentErrorKind.None || next.ty != 0);
        inst.children.resize(mark, ComponentVal {});
        if e.kind != ComponentErrorKind.None { return 0, e; }
        if next.ty != 0 { return 0, canon_error("unsupported future payload"); }
    }
    consume_future(inst, index);
    return 0, ComponentError {};
}

fn pump_stream<H>(inst: ComponentInstance&, index: i64, n: i64) -> ComponentError {
    let event = ComponentHostCall { channel: index, requested: n, id: inst.channels[index].host, .. };
    let args: ComponentVal[0] = [];
    var out = ComponentVal {};
    return H(event, args, &out);
}

// Host byte writes may stage a slice. A canonical write lifts at most one
// blocked item, so it never transfers ownership of an unaccepted suffix.
fn stream_write_plan(inst: const ComponentInstance&, index: i64, count: i64, guest: bool) -> i64, bool, ComponentError {
    let ch = inst.channels[index];
    if ch.staged > 0 { return 0, false, component_error(ComponentErrorKind.Resource, "stream writable end already has a pending write"); }
    let global = channel_capacity(inst);
    if global <= 0 { return 0, false, component_error(ComponentErrorKind.LimitExceeded, "async buffered item limit exceeded"); }
    let width = stream_width(inst, index);
    var room = ch.capacity-ch.length/width;
    if ch.read.pending {
        if !ch.delivered { room += ch.read.count; }
        else {
            for ev in inst.events {
                if ev.channel == index && ev.handle == ch.reader { room += (ev.payload>>4) as i64; break; }
            }
        }
    }
    let n = if count < global { count } else { global };
    if room <= 0 { return if guest { 1 } else { n }, true, ComponentError {}; }
    return if n < room { n } else { room }, false, ComponentError {};
}

fn readable_bytes(ch: Channel) -> i64 {
    return if ch.length == 0 { ch.staged } else { ch.length };
}

fn finish_stream_read(inst: ComponentInstance&, index: i64, n: i64) {
    if inst.channels[index].length == 0 {
        // A zero-capacity stream delivers directly from the staged write.
        discard_staged(inst, index);
        notify_writer(inst, index, ((n/stream_width(inst, index)) as u32)<<4);
    } else { consume_bytes(inst, index, n); }
}

fn queued_bits(inst: const ComponentInstance&, pos: i64, width: i64) -> u64 {
    var bits: u64 = 0;
    for j in width { bits |= (inst.channel_bytes[pos+j] as u64) << (8*j); }
    return bits;
}

fn queued_value(inst: const ComponentInstance&, elem: i64, pos: i64, width: i64) -> ComponentVal {
    let bits = if elem == 0 { 0 } else { queued_bits(inst, pos, width) };
    return ComponentVal { ty: elem, bits: bits, .. };
}

// Transfer only the accepted prefix. A failed transfer must restore every
// earlier owner before the caller can retry. A blocked write owns one item.
fn buffer_owned(inst: ComponentInstance&, index: i64, owners: const u32[:], staged: bool) -> ComponentError {
    let elem = channel_element(inst, inst.channels[index].ty);
    // Resolve the original IDs before moving any owner. A later input
    // must not refer to an ID allocated by an earlier transfer.
    for owner in owners {
        let _, err = get_checked(inst.resources, inst.bindings.types[elem-128].resource, owner);
        if err.kind != ComponentErrorKind.None { return err; }
    }
    let mark = inst.transfers.len;
    for owner in owners {
        let _, err = pass_handle(inst, elem, owner, false);
        if err.kind != ComponentErrorKind.None {
            finish_transfers(inst, mark, true);
            return err;
        }
    }
    let start = reserve_bytes(inst, index, 4*owners.len, staged);
    for i in owners.len {
        let id = inst.transfers[mark+i].handle;
        for j in 4 { inst.channel_bytes[start+i*4+j] = (id >> (8*j)) as! u8; }
    }
    if staged { inst.channels[index].staged_owner = owners[0]; }
    finish_transfers(inst, mark, false);
    return ComponentError {};
}

fn deliver_stream(s: wrt::Store&, inst: const ComponentInstance&, index: i64, mem: i64,
    ptr: u64, size: i64) -> ComponentError {
    let ch = inst.channels[index];
    if channel_element(inst, ch.ty) == 0 { return ComponentError {}; }
    let range = check_range(s, mem, ptr, size as u64, stream_width(inst, index));
    if range.kind != ComponentErrorKind.None { return range; }
    let err = wrt::mem_write_slice(s, mem as u32, ptr, inst.channel_bytes[ch.first..ch.first+size]);
    if !wtype::err_is_ok(err) { return runtime_error(err); }
    return ComponentError {};
}

fn buffer_stream(s: const wrt::Store&, inst: ComponentInstance&, index: i64, mem: i64,
    ptr: u64, n: i64, staged: bool) -> ComponentError {
    let elem = channel_element(inst, inst.channels[index].ty);
    if elem == 0 {
        let _ = reserve_bytes(inst, index, n, staged);
        return ComponentError {};
    }
    let width = stream_width(inst, index);
    let bytes = n*width;
    let range = check_range(s, mem, ptr, bytes as u64, width);
    if range.kind != ComponentErrorKind.None { return range; }

    if handle_kind(inst.bindings, elem) == 0x69 {
        var ids: u32[>..] = [];
        for i in n {
            let id, err = wrt::mem_load_u32(s, mem as u32, ptr+((4*i) as u64));
            if !wtype::err_is_ok(err) { return runtime_error(err); }
            ids.push(id);
        }
        return buffer_owned(inst, index, ids, staged);
    }
    // Validate the entire accepted character prefix
    // before reserving space, which can publish a pending read event.
    var chars: u32[>..] = [];
    if elem == CHAR {
        for i in n {
            let code, err = wrt::mem_load_u32(s, mem as u32, ptr+((4*i) as u64));
            if !wtype::err_is_ok(err) { return runtime_error(err); }
            if !valid_char(code) {
                var msg: u8[>..] = "invalid Unicode scalar value ";
                append_address(msg, code);
                msg.append(" for char");
                return canon_error(msg);
            }
            chars.push(code);
        }
    }
    let start = reserve_bytes(inst, index, bytes, staged);
    if elem == BOOL || elem == F32 || elem == F64 || elem == CHAR {
        for i in n {
            var bits: u64 = 0;
            if elem == CHAR { bits = chars[i]; }
            else {
                for j in width {
                    let byte = wrt::mem_read_u8(s, mem as u32, ptr+((i*width+j) as u64));
                    bits |= (byte as u64) << (8*j);
                }
                bits = lifted_bits(elem, bits);
            }
            for j in width { inst.channel_bytes[start+i*width+j] = (bits >> (8*j)) as! u8; }
        }
    } else {
        for i in bytes { inst.channel_bytes[start+i] = wrt::mem_read_u8(s, mem as u32, ptr+(i as u64)); }
    }
    return ComponentError {};
}

fn transfer_stream<H>(s: wrt::Store&, inst: ComponentInstance&, index: i64, read: bool,
    mem: i64, ptr: u64, count: i64) -> u32, ComponentError {
    let ch = inst.channels[index];
    let width = stream_width(inst, index);
    if width == 0 { return 0, canon_error("unsupported stream element type"); }
    if !read && ch.reader == 0 { return CHANNEL_DROPPED, ComponentError {}; }
    if count == 0 { return 0, ComponentError {}; }
    if read && ch.length == 0 && ch.host != 0 && !ch.host_reads && ch.writer != 0 {
        let e = pump_stream(inst, index, count, H);
        if e.kind != ComponentErrorKind.None { return 0, e; }
    }
    var n = count;
    var staged = false;
    if read {
        let available = readable_bytes(inst.channels[index])/width;
        if available == 0 {
            return if inst.channels[index].writer == 0 { CHANNEL_DROPPED } else { CHANNEL_BLOCKED }, ComponentError {};
        }
        if n > available { n = available; }
    } else {
        let accepted, blocked, e = stream_write_plan(inst, index, count, true);
        if e.kind != ComponentErrorKind.None { return 0, e; }
        n = accepted;
        staged = blocked;
    }
    if read {
        let err = deliver_stream(s, inst, index, mem, ptr, n*width);
        if err.kind != ComponentErrorKind.None { return 0, err; }
        finish_stream_read(inst, index, n*width);
    } else {
        let err = buffer_stream(s, inst, index, mem, ptr, n, staged);
        if err.kind != ComponentErrorKind.None { return 0, err; }
        if staged { return CHANNEL_BLOCKED, ComponentError {}; }
        if ch.host != 0 && ch.host_reads {
            let e = pump_stream(inst, index, n, H);
            if e.kind != ComponentErrorKind.None { return 0, e; }
        }
    }
    return (n as u32) << 4, ComponentError {};
}

// Host-facing reads of a stream of records. An empty item with a closed
// writer is EOF. Children of the returned value live in the instance arena.
fn pull_item<H>(inst: ComponentInstance&, index: i64, wait: bool = true) -> ComponentVal, ComponentError {
    let ch = inst.channels[index];
    if ch.reader == 0 || ch.host_reads { return ComponentVal {}, canon_error("invalid readable stream"); }
    if ch.writer == 0 { return ComponentVal {}, ComponentError {}; }
    if ch.host == 0 { return ComponentVal {}, canon_error("no host producer"); }
    let event = ComponentHostCall { channel: index, requested: if wait { 1 } else { 0 }, id: ch.host, .. };
    let args: ComponentVal[0] = [];
    var item = ComponentVal {};
    let e = H(event, args, &item);
    if e.kind != ComponentErrorKind.None { return ComponentVal {}, e; }
    if item.ty != 0 && item.ty != channel_element(inst, ch.ty) { return ComponentVal {}, canon_error("stream element type mismatch"); }
    return item, ComponentError {};
}

fn pull_bytes<H>(inst: ComponentInstance&, index: i64, count: i64, bytes: u8[>..]&) -> u32, ComponentError {
    let ch = inst.channels[index];
    if ch.reader == 0 || ch.host_reads || ch.read.pending || count < 0 || !byte_stream(inst, index) {
        return 0, canon_error("invalid byte stream read");
    }
    if count == 0 { return 0, ComponentError {}; }
    if ch.length == 0 && ch.host != 0 && ch.writer != 0 {
        let e = pump_stream(inst, index, count, H);
        if e.kind != ComponentErrorKind.None { return 0, e; }
    }
    let current = inst.channels[index];
    let available = readable_bytes(current);
    if available == 0 { return if current.writer == 0 { CHANNEL_DROPPED } else { CHANNEL_BLOCKED }, ComponentError {}; }
    let n = if available > count { count } else { available };
    bytes.append(inst.channel_bytes[current.first..current.first+n]);
    finish_stream_read(inst, index, n);
    return (n as u32)<<4, ComponentError {};
}

fn take_future(inst: ComponentInstance&, index: i64) -> ComponentVal, ComponentError {
    let ch = inst.channels[index];
    if !ch.ready || ch.reader == 0 || ch.read.pending { return ComponentVal {}, canon_error("future is not ready"); }
    let value = future_value(inst, index);
    consume_future(inst, index);
    return value, ComponentError {};
}

fn push_bytes<H>(inst: ComponentInstance&, index: i64, data: const u8[:]) -> u32, ComponentError {
    let ch = inst.channels[index];
    if ch.writer == 0 || (ch.host != 0 && !ch.host_reads) || !byte_stream(inst, index) {
        return 0, canon_error("invalid byte stream write");
    }
    if ch.reader == 0 { return CHANNEL_DROPPED, ComponentError {}; }
    if data.len == 0 { return 0, ComponentError {}; }
    let n, staged, plan = stream_write_plan(inst, index, data.len, false);
    if plan.kind != ComponentErrorKind.None { return 0, plan; }
    let start = reserve_bytes(inst, index, n, staged);
    for i in n { inst.channel_bytes[start+i] = data[i]; }
    if staged { return CHANNEL_BLOCKED, ComponentError {}; }
    if ch.host != 0 {
        let e = pump_stream(inst, index, n, H);
        if e.kind != ComponentErrorKind.None { return 0, e; }
    }
    return (n as u32)<<4, ComponentError {};
}

fn drop_stream_reader<H>(inst: ComponentInstance&, index: i64) -> ComponentError {
    let ch = inst.channels[index];
    if ch.drop_hook == 0 {
        close_endpoint(inst, index, true);
        return ComponentError {};
    }
    let elem = channel_element(inst, ch.ty);
    let width = stream_width(inst, index);
    var items: ComponentVal[>..] = [];
    // A delivered read has a frozen prefix at the front of the queue.
    // Rust returns the unread suffix, then that prefix, then staged items.
    var delivered: i64 = 0;
    if ch.delivered {
        for ev in inst.events {
            if ev.channel == index && ev.handle == ch.reader { delivered = ((ev.payload>>4) as i64)*width; }
        }
    }
    for i in (ch.length+ch.staged)/width {
        var offset = i*width;
        if offset < ch.length { offset = (offset+delivered)%ch.length; }
        items.push(queued_value(inst, elem, ch.first+offset, width));
    }
    // A callback may re-enter the host and reuse this channel slot.
    close_endpoint(inst, index, true);
    var ignored = ComponentVal {};
    return H(ComponentHostCall { id: ch.drop_hook, channel: index, .. }, items, &ignored);
}

fn close_stream<H>(inst: ComponentInstance&, index: i64, read: bool) -> ComponentError {
    let ch = inst.channels[index];
    if (if read { ch.reader } else { ch.writer }) == 0 || (ch.host != 0 && ch.host_reads == read) {
        return canon_error("invalid stream endpoint");
    }
    if !read && ch.staged != 0 { return component_error(ComponentErrorKind.Resource, "cannot drop stream writable handle while a write is pending"); }
    if read && ch.read.pending && !ch.delivered { return component_error(ComponentErrorKind.Resource, "cannot drop stream readable handle while a read is pending"); }
    if read && ch.drop_hook != 0 { return drop_stream_reader(inst, index, H); }
    close_endpoint(inst, index, read);
    if ch.host != 0 { return pump_stream(inst, index, 0, H); }
    return ComponentError {};
}
