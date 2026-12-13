namespace wcomp;

import types.error;
import types.types;
import runtime.store;
import component.linker;
import component.indirect;
import component.transfers;
import component.error;

let CHANNEL_BLOCKED: u32 = 0xffffffff;
let CHANNEL_DROPPED: u32 = 1;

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

fn stream_width(inst: const ComponentInstance&, index: i64) -> i64 {
    let elem = channel_element(inst, inst.channels[index].ty);
    if elem == U8 || elem == S8 { return 1; }
    if elem == U16 || elem == S16 { return 2; }
    if elem == U32 || elem == S32 { return 4; }
    if elem == U64 || elem == S64 { return 8; }
    return 0;
}

// Mark a completed read in delivery order, whether or not its endpoint
// has joined a set yet. The payload is committed when the event is taken.
fn notify_reader(inst: ComponentInstance&, index: i64) {
    if inst.channels[index].read.memory >= 0 && inst.channels[index].order == 0 {
        inst.channels[index].order = inst.next_event;
        inst.next_event += 1;
    }
}

// The packed arena contains only live, unread bytes. A host stream can
// drain the same slice immediately or supply bytes on the first guest read.
fn consume_bytes(inst: ComponentInstance&, index: i64, n: i64) {
    if n == 0 { return; }
    let first = inst.channels[index].first;
    let end = inst.channel_bytes.len-n;
    for j in first..end { inst.channel_bytes[j] = inst.channel_bytes[j+n]; }
    inst.channel_bytes.resize(end, 0);
    inst.channels[index].length -= n;
    inst.buffered_items -= n/stream_width(inst, index);
    for i in inst.channels.len {
        if inst.channels[i].first > first { inst.channels[i].first -= n; }
    }
}

fn reserve_bytes(inst: ComponentInstance&, index: i64, n: i64) -> i64 {
    if inst.channels[index].length == 0 { inst.channels[index].first = inst.channel_bytes.len; }
    let pos = inst.channels[index].first+inst.channels[index].length;
    var end = inst.channel_bytes.len;
    inst.channel_bytes.resize(end+n, 0);
    while end > pos {
        end -= 1;
        inst.channel_bytes[end+n] = inst.channel_bytes[end];
    }
    for i in inst.channels.len {
        if i != index && inst.channels[i].first >= pos { inst.channels[i].first += n; }
    }
    inst.channels[index].length += n;
    inst.buffered_items += n/stream_width(inst, index);
    if n > 0 { notify_reader(inst, index); }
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
            } else { inst.buffered_items -= 1; }
            inst.channels[i].ready = false;
            inst.channels[i].consumed = true;
        }
        inst.channels[i].reader = 0;
        inst.channels[i].read = WaitTarget {};
        inst.channels[i].order = 0;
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
    if read {
        consume_bytes(inst, index, inst.channels[index].length);
        if inst.channels[index].ready {
            inst.channels[index].ready = false;
            inst.buffered_items -= 1;
        }
        inst.channels[index].reader = 0;
        inst.channels[index].read = WaitTarget {};
        inst.channels[index].order = 0;
    } else {
        inst.channels[index].writer = 0;
        inst.channels[index].write_set = 0;
        notify_reader(inst, index);
        relay_future(inst, index);
    }
    inst.live_handles -= 1;
}

fn resolve_future(inst: ComponentInstance&, index: i64, value: ComponentVal) -> u32, ComponentError {
    let ch = inst.channels[index];
    if ch.reader == 0 { return CHANNEL_DROPPED, ComponentError {}; }
    if ch.ready || ch.consumed { return 0, canon_error("future already written"); }
    if value.ty != channel_element(inst, ch.ty) { return 0, canon_error("future payload type mismatch"); }
    if channel_capacity(inst) <= 0 { return CHANNEL_BLOCKED, ComponentError {}; }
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
    notify_reader(inst, index);
    inst.buffered_items += 1;
    relay_future(inst, index);
    return 0, ComponentError {};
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
    inst.channels[index].ready = false;
    inst.channels[index].consumed = true;
    inst.buffered_items -= 1;
    return 0, ComponentError {};
}

fn pump_stream<H>(inst: ComponentInstance&, index: i64, n: i64) -> ComponentError {
    let event = ComponentHostCall { channel: index, requested: n, id: inst.channels[index].host, .. };
    let args: ComponentVal[0] = [];
    var out = ComponentVal {};
    return H(event, args, &out);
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
    let available = if read { inst.channels[index].length/width } else { channel_capacity(inst) };
    if available == 0 {
        return if read && inst.channels[index].writer == 0 { CHANNEL_DROPPED } else { CHANNEL_BLOCKED }, ComponentError {};
    }
    let n = if count < available { count } else { available };
    let bytes = n*width;
    let range = check_range(s, mem, ptr, bytes as u64, width);
    if range.kind != ComponentErrorKind.None { return 0, range; }
    if read {
        let first = inst.channels[index].first;
        let err = wrt::mem_write_slice(s, mem as u32, ptr, inst.channel_bytes[first..first+bytes]);
        if !wtype::err_is_ok(err) { return 0, runtime_error(err); }
        consume_bytes(inst, index, bytes);
    } else {
        let start = reserve_bytes(inst, index, bytes);
        for i in bytes { inst.channel_bytes[start+i] = wrt::mem_read_u8(s, mem as u32, ptr+(i as u64)); }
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
    if ch.reader == 0 || ch.host_reads || count < 0 || stream_width(inst, index) != 1 {
        return 0, canon_error("invalid byte stream read");
    }
    if count == 0 { return 0, ComponentError {}; }
    if ch.length == 0 && ch.host != 0 && ch.writer != 0 {
        let e = pump_stream(inst, index, count, H);
        if e.kind != ComponentErrorKind.None { return 0, e; }
    }
    let current = inst.channels[index];
    if current.length == 0 { return if current.writer == 0 { CHANNEL_DROPPED } else { CHANNEL_BLOCKED }, ComponentError {}; }
    let n = if current.length > count { count } else { current.length };
    bytes.append(inst.channel_bytes[current.first..current.first+n]);
    consume_bytes(inst, index, n);
    return (n as u32)<<4, ComponentError {};
}

fn take_future(inst: ComponentInstance&, index: i64) -> ComponentVal, ComponentError {
    let ch = inst.channels[index];
    if !ch.ready || ch.reader == 0 { return ComponentVal {}, canon_error("future is not ready"); }
    let value = future_value(inst, index);
    inst.channels[index].ready = false;
    inst.channels[index].consumed = true;
    inst.buffered_items -= 1;
    return value, ComponentError {};
}

fn push_bytes<H>(inst: ComponentInstance&, index: i64, data: const u8[:]) -> u32, ComponentError {
    let ch = inst.channels[index];
    if ch.writer == 0 || (ch.host != 0 && !ch.host_reads) || stream_width(inst, index) != 1 {
        return 0, canon_error("invalid byte stream write");
    }
    if ch.reader == 0 { return CHANNEL_DROPPED, ComponentError {}; }
    if data.len == 0 { return 0, ComponentError {}; }
    let room = channel_capacity(inst);
    if room <= 0 { return CHANNEL_BLOCKED, ComponentError {}; }
    let n = if data.len < room { data.len } else { room };
    let start = reserve_bytes(inst, index, n);
    for i in n { inst.channel_bytes[start+i] = data[i]; }
    if ch.host != 0 {
        let e = pump_stream(inst, index, n, H);
        if e.kind != ComponentErrorKind.None { return 0, e; }
    }
    return (n as u32)<<4, ComponentError {};
}

fn close_stream<H>(inst: ComponentInstance&, index: i64, read: bool) -> ComponentError {
    let ch = inst.channels[index];
    if (if read { ch.reader } else { ch.writer }) == 0 || (ch.host != 0 && ch.host_reads == read) {
        return canon_error("invalid stream endpoint");
    }
    close_endpoint(inst, index, read);
    if ch.host != 0 { return pump_stream(inst, index, 0, H); }
    return ComponentError {};
}
