namespace wcomp;

import types.error;
import types.types;
import runtime.store;
import component.linker;
import component.channels;
import component.indirect;
import component.error;

struct WaitEvent {
    code: u32 = 0,
    handle: u32 = 0,
    payload: u32 = 0,
}

fn object_index(inst: const ComponentInstance&, scope: i64, handle: u32, set: bool) -> i64 {
    if handle == 0 { return -1; }
    for i in inst.objects.len {
        let obj = inst.objects[i];
        if obj.scope == scope && obj.handle == handle && obj.is_set == set { return i; }
    }
    return -1;
}

fn new_object(inst: ComponentInstance&, scope: i64, set: bool, message: const u8[:]) -> u32, ComponentError {
    if inst.live_handles >= inst.limits.max_resource_handles || inst.next_channel > 0xffffffff {
        return 0, component_error(ComponentErrorKind.LimitExceeded, "async handle limit exceeded");
    }
    if message.len > 65536 { return 0, component_error(ComponentErrorKind.LimitExceeded, "error-context debug message too long"); }
    let obj = AsyncObject { handle: inst.next_channel as u32, scope: scope, is_set: set,
        start: inst.debug_bytes.len, length: message.len };
    inst.next_channel += 1;
    inst.live_handles += 1;
    inst.debug_bytes.append(message);
    for i in inst.objects.len {
        if inst.objects[i].handle == 0 { inst.objects[i] = obj; return obj.handle, ComponentError {}; }
    }
    inst.objects.push(obj);
    return obj.handle, ComponentError {};
}

fn drop_object(inst: ComponentInstance&, scope: i64, handle: u32, set: bool) -> ComponentError {
    let i = object_index(inst, scope, handle, set);
    if i < 0 { return component_error(ComponentErrorKind.Resource, "invalid async handle"); }
    let obj = inst.objects[i];
    if set {
        for ch in inst.channels {
            if ch.read.set == handle || ch.write_set == handle {
                return component_error(ComponentErrorKind.Resource, "cannot drop waitable-set with live joined waitables");
            }
        }
    } else if obj.length > 0 {
        let end = inst.debug_bytes.len-obj.length;
        for j in obj.start..end { inst.debug_bytes[j] = inst.debug_bytes[j+obj.length]; }
        inst.debug_bytes.resize(end, 0);
        for j in inst.objects.len {
            if inst.objects[j].start > obj.start { inst.objects[j].start -= obj.length; }
        }
    }
    inst.objects[i] = AsyncObject {};
    inst.live_handles -= 1;
    return ComponentError {};
}

fn join_waitable(inst: ComponentInstance&, scope: i64, handle: u32, set: u32) -> ComponentError {
    if set != 0 && object_index(inst, scope, set, true) < 0 {
        return component_error(ComponentErrorKind.Resource, "invalid waitable-set handle");
    }
    for i in inst.channels.len {
        let ch = inst.channels[i];
        if ch.scope != scope || handle == 0 { continue; }
        if ch.reader == handle && (ch.host == 0 || !ch.host_reads) {
            inst.channels[i].read.set = set;
            return ComponentError {};
        }
        if ch.writer == handle && (ch.host == 0 || ch.host_reads) {
            inst.channels[i].write_set = set;
            return ComponentError {};
        }
    }
    return component_error(ComponentErrorKind.Resource, "invalid waitable");
}

// A blocked read retains a guest address, never a borrowed memory slice.
// Validate it again on delivery. A writer may have grown memory in between.
fn next_event(s: wrt::Store&, inst: ComponentInstance&, set: u32, wait: bool) -> WaitEvent, ComponentError {
    var index: i64 = -1;
    var pending = false;
    for i in inst.channels.len {
        let ch = inst.channels[i];
        if ch.read.set != set || ch.read.memory < 0 { continue; }
        pending = true;
        if ch.order != 0 && (index < 0 || ch.order < inst.channels[index].order) { index = i; }
    }
    if index < 0 {
        if wait && !pending { return WaitEvent {}, canon_error("deadlock waiting on waitable-set"); }
        return WaitEvent {}, ComponentError {};
    }
    let ch = inst.channels[index];
    let read = ch.read;
    var ev = WaitEvent { code: 4, handle: ch.reader, payload: CHANNEL_DROPPED };
    if inst.bindings.types[ch.ty-128].tag == 0x65 {
        let status, e = read_future(s, inst, index, read.memory, read.ptr);
        if e.kind != ComponentErrorKind.None { return WaitEvent {}, e; }
        ev.payload = status;
    } else {
        ev.code = 2;
        if ch.length > 0 {
            let width = stream_width(inst, index);
            let n = if ch.length/width < read.count { ch.length/width } else { read.count };
            let size = n*width;
            let range = check_range(s, read.memory, read.ptr, size as u64, width);
            if range.kind != ComponentErrorKind.None { return WaitEvent {}, range; }
            let err = wrt::mem_write_slice(s, read.memory as u32, read.ptr, inst.channel_bytes[ch.first..ch.first+size]);
            if !wtype::err_is_ok(err) { return WaitEvent {}, runtime_error(err); }
            consume_bytes(inst, index, size);
            ev.payload = (n as u32)<<4;
        }
    }
    inst.channels[index].order = 0;
    inst.channels[index].read = WaitTarget { set: set, .. };
    return ev, ComponentError {};
}

fn poll_set(s: wrt::Store&, inst: ComponentInstance&, target: WaitTarget, wait: bool) -> u32, ComponentError {
    let range = check_range(s, target.memory, target.ptr, 8, 4);
    if range.kind != ComponentErrorKind.None { return 0, range; }
    let ev, e = next_event(s, inst, target.set, wait);
    if e.kind != ComponentErrorKind.None { return 0, e; }
    if ev.code == 0 && wait {
        if !inst.cooperative || inst.call_depth != 1 { return 0, canon_error("waitable-set.wait would block"); }
        inst.waiting = target;
        inst.wake_ns = 0;
        s.pause_after_host = true;
        return 0, ComponentError {};
    }
    let _ = wrt::mem_store_u32(s, target.memory as u32, target.ptr, ev.handle);
    let _ = wrt::mem_store_u32(s, target.memory as u32, target.ptr+4, ev.payload);
    return ev.code, ComponentError {};
}
