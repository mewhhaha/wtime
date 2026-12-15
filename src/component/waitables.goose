namespace wcomp;

import std;
import types.error;
import types.types;
import runtime.store;
import component.linker;
import component.resource;
import component.channels;
import component.indirect;
import component.error;

let SUBTASK_STARTING: u32 = 0;
let SUBTASK_STARTED: u32 = 1;
let SUBTASK_RETURNED: u32 = 2;
let SUBTASK_START_CANCELLED: u32 = 3;
let SUBTASK_RETURN_CANCELLED: u32 = 4;

fn subtask_index(inst: const ComponentInstance&, scope: i64, handle: u32) -> i64 {
    for t,i in inst.subtasks {
        if t.scope == scope && t.handle == handle && handle != 0 { return i; }
    }
    return -1;
}

fn invalid_subtask(handle: u32) -> ComponentError {
    var msg: u8[..64] = "";
    format(msg, "invalid subtask handle ", handle);
    return component_error(ComponentErrorKind.Resource, msg);
}

fn new_subtask(inst: ComponentInstance&, scope: i64) -> u32, ComponentError {
    if inst.live_handles >= inst.limits.max_resource_handles || inst.next_channel > 0xffffffff {
        return 0, component_error(ComponentErrorKind.LimitExceeded, "async handle limit exceeded");
    }
    let task = Subtask { scope: scope, handle: inst.next_channel as u32, .. };
    inst.next_channel += 1;
    inst.live_handles += 1;
    for i in inst.subtasks.len {
        if inst.subtasks[i].handle == 0 { inst.subtasks[i] = task; return task.handle, ComponentError {}; }
    }
    inst.subtasks.push(task);
    return task.handle, ComponentError {};
}

fn subtask_event(inst: ComponentInstance&, i: i64, state: u32) {
    inst.subtasks[i].state = state;
    let t = inst.subtasks[i];
    enqueue_event(inst, WaitEvent { code: 1, set: t.set, handle: t.handle, payload: state, .. });
}

fn subtask_state(inst: const ComponentInstance&, scope: i64, handle: u32) -> u32, ComponentError {
    let i = subtask_index(inst, scope, handle);
    if i < 0 { return 0, invalid_subtask(handle); }
    return inst.subtasks[i].state, ComponentError {};
}

fn start_subtask(inst: ComponentInstance&, scope: i64, handle: u32) -> ComponentError {
    let i = subtask_index(inst, scope, handle);
    if i < 0 { return invalid_subtask(handle); }
    if inst.subtasks[i].state != SUBTASK_STARTING { return component_error(ComponentErrorKind.Resource, "subtask already started or resolved"); }
    subtask_event(inst, i, SUBTASK_STARTED);
    return ComponentError {};
}

fn complete_subtask(inst: ComponentInstance&, scope: i64, handle: u32, value: ComponentVal) -> ComponentError {
    let i = subtask_index(inst, scope, handle);
    if i < 0 { return invalid_subtask(handle); }
    if inst.subtasks[i].state >= SUBTASK_RETURNED { return component_error(ComponentErrorKind.Resource, "subtask already resolved"); }
    // A subtask outlives the transient canonical argument and child arenas.
    if value.first >= 0 || value.ty == STRING || value.ty >= 128 || value.pending {
        return canon_error("unsupported subtask result");
    }
    inst.subtasks[i].result = value;
    subtask_event(inst, i, SUBTASK_RETURNED);
    return ComponentError {};
}

fn take_subtask_result(inst: ComponentInstance&, scope: i64, handle: u32) -> ComponentVal, ComponentError {
    let i = subtask_index(inst, scope, handle);
    if i < 0 { return ComponentVal {}, invalid_subtask(handle); }
    let value = inst.subtasks[i].result;
    inst.subtasks[i].result = ComponentVal {};
    return value, ComponentError {};
}

fn cancel_subtask(inst: ComponentInstance&, scope: i64, handle: u32) -> u32, ComponentError {
    let i = subtask_index(inst, scope, handle);
    if i < 0 { return 0, invalid_subtask(handle); }
    let state = inst.subtasks[i].state;
    if state == SUBTASK_RETURNED { return state, ComponentError {}; }
    if state > SUBTASK_RETURNED {
        var msg: u8[..64] = "";
        format(msg, "subtask ", handle, " was already cancelled");
        return 0, component_error(ComponentErrorKind.Resource, msg);
    }
    let cancelled = if state == SUBTASK_STARTING { SUBTASK_START_CANCELLED } else { SUBTASK_RETURN_CANCELLED };
    subtask_event(inst, i, cancelled);
    return cancelled, ComponentError {};
}

fn drop_subtask(inst: ComponentInstance&, scope: i64, handle: u32) -> ComponentError {
    let i = subtask_index(inst, scope, handle);
    if i < 0 { return invalid_subtask(handle); }
    let state = inst.subtasks[i].state;
    if state < SUBTASK_RETURNED {
        var msg: u8[..96] = "";
        format(msg, "cannot drop unresolved subtask ", handle, " in state ", if state == SUBTASK_STARTING { "Starting" } else { "Started" });
        return component_error(ComponentErrorKind.Resource, msg);
    }
    let _ = remove_events(inst.events, handle);
    inst.subtasks[i] = Subtask {};
    inst.live_handles -= 1;
    return ComponentError {};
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
        for t in inst.subtasks {
            if t.set == handle { return component_error(ComponentErrorKind.Resource, "cannot drop waitable-set with live joined waitables"); }
        }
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
    let task = subtask_index(inst, scope, handle);
    if task >= 0 {
        move_events(inst, handle, set);
        inst.subtasks[task].set = set;
        return ComponentError {};
    }
    for i in inst.channels.len {
        let ch = inst.channels[i];
        if ch.scope != scope || handle == 0 { continue; }
        if ch.reader == handle && (ch.host == 0 || !ch.host_reads) {
            move_events(inst, handle, set);
            inst.channels[i].read.set = set;
            return ComponentError {};
        }
        if ch.writer == handle && (ch.host == 0 || ch.host_reads) {
            move_events(inst, handle, set);
            inst.channels[i].write_set = set;
            return ComponentError {};
        }
    }
    return component_error(ComponentErrorKind.Resource, "invalid waitable");
}

fn move_events(inst: ComponentInstance&, handle: u32, set: u32) {
    var ev = remove_events(inst.events, handle);
    if ev.code != 0 {
        ev.set = set;
        inst.events.push(ev);
    }
}

// A blocked read retains a guest address, never a borrowed memory slice.
// Validate it again on delivery. A writer may have grown memory in between.
fn commit_read(s: wrt::Store&, inst: ComponentInstance&, ev: WaitEvent) -> ComponentError {
    let index = ev.channel;
    let ch = inst.channels[index];
    let read = ch.read;
    if ev.code == 4 {
        let _, e = read_future(s, inst, index, read.memory, read.ptr);
        if e.kind != ComponentErrorKind.None { return e; }
    } else if ev.payload != CHANNEL_DROPPED {
        let width = stream_width(inst, index);
        let size = ((ev.payload>>4) as i64)*width;
        let err = deliver_stream(s, inst, index, read.memory, read.ptr, size);
        if err.kind != ComponentErrorKind.None { return err; }
        consume_bytes(inst, index, size);
    }
    inst.channels[index].delivered = false;
    inst.channels[index].read = WaitTarget { set: read.set, .. };
    return ComponentError {};
}

fn next_event(s: wrt::Store&, inst: ComponentInstance&, set: u32, wait: bool) -> WaitEvent, ComponentError {
    for i in inst.events.len {
        let ev = inst.events[i];
        if ev.set != set || set == 0 { continue; }
        if ev.channel >= 0 && (ev.code == 2 || ev.code == 4) {
            let e = commit_read(s, inst, ev);
            if e.kind != ComponentErrorKind.None { return WaitEvent {}, e; }
        }
        for j in i+1..inst.events.len { inst.events[j-1] = inst.events[j]; }
        inst.events.resize(inst.events.len-1, WaitEvent {});
        return ev, ComponentError {};
    }
    if wait {
        for t in inst.subtasks {
            if t.handle != 0 && t.set == set && t.state < SUBTASK_RETURNED { return WaitEvent {}, ComponentError {}; }
        }
        for ch in inst.channels {
            if (ch.read.set == set && ch.read.pending) || (ch.write_set == set && (ch.staged > 0 || ch.rendezvous)) {
                return WaitEvent {}, ComponentError {};
            }
        }
        return WaitEvent {}, canon_error("deadlock waiting on waitable-set");
    }
    return WaitEvent {}, ComponentError {};
}

fn cancel_channel(s: wrt::Store&, inst: ComponentInstance&, index: i64, read: bool) -> u32, ComponentError {
    let ch = inst.channels[index];
    let future = inst.bindings.types[ch.ty-128].tag == 0x65;
    if read {
        if ch.delivered {
            // Completion won the race. Commit exactly once, but preserve
            // the notification already queued for the waitable.
            for i in inst.events.len {
                let ev = inst.events[i];
                if ev.handle == ch.reader && ev.channel == index {
                    let e = commit_read(s, inst, ev);
                    if e.kind == ComponentErrorKind.None { inst.events[i].channel = -1; }
                    return ev.payload, e;
                }
            }
        }
        if ch.read.pending {
            inst.channels[index].read = WaitTarget { set: ch.read.set, .. };
            return CHANNEL_CANCELLED, ComponentError {};
        }
        if future && ch.consumed { return 0, ComponentError {}; }
        if ch.writer == 0 && !ch.ready && ch.length == 0 { return CHANNEL_DROPPED, ComponentError {}; }
    } else {
        if ch.staged > 0 {
            if ch.staged_owner != 0 {
                let elem = channel_element(inst, ch.ty);
                let id = queued_bits(inst, ch.first+ch.length, 4) as u32;
                if !rollback_transfer_own(inst.resources, inst.bindings.types[elem-128].resource, ch.staged_owner, id) {
                    return 0, canon_error("cannot restore cancelled stream owner");
                }
            }
            discard_staged(inst, index);
            return CHANNEL_CANCELLED, ComponentError {};
        }
        if ch.rendezvous {
            inst.channels[index].rendezvous = false;
            inst.channels[index].ready = false;
            free_buffered(inst, 1);
            return CHANNEL_CANCELLED, ComponentError {};
        }
        if future && (ch.ready || ch.consumed) { return 0, ComponentError {}; }
        if ch.reader == 0 { return CHANNEL_DROPPED, ComponentError {}; }
    }
    let kind = if future { "future.cancel-" } else { "stream.cancel-" };
    let detail = if read { "read called with no pending read" } else { "write called with no pending write" };
    var message: u8[>..] = [];
    message.append(kind);
    message.append(detail);
    return 0, component_error(ComponentErrorKind.Resource, message);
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
