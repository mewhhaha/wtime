namespace wcomp;

import std;
import types.error;
import types.types;
import runtime.store;
import component.linker;
import component.future_values;
import component.objects;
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
    if inst.live_handles >= inst.limits.max_resource_handles {
        return 0, component_error(ComponentErrorKind.LimitExceeded, "async handle limit exceeded");
    }
    let id, err = reserve_async_ids(inst, scope, 1);
    if err.kind != ComponentErrorKind.None { return 0, err; }
    let task = Subtask { scope: scope, handle: id, .. };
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
    enqueue_event(inst, WaitEvent { scope: t.scope, code: 1, set: t.set, handle: t.handle, payload: state, .. });
}

fn subtask_state(inst: const ComponentInstance&, scope: i64, handle: u32) -> u32, ComponentError {
    let i = subtask_index(inst, scope, handle);
    if i < 0 { return 0, invalid_subtask(handle); }
    return inst.subtasks[i].state, ComponentError {};
}

fn subtask_name(state: u32) -> const u8[:] {
    if state == SUBTASK_STARTING { return "Starting"; }
    if state == SUBTASK_STARTED { return "Started"; }
    if state == SUBTASK_RETURNED { return "Returned"; }
    if state == SUBTASK_START_CANCELLED { return "StartCancelled"; }
    return "ReturnCancelled";
}

fn start_subtask(inst: ComponentInstance&, scope: i64, handle: u32) -> ComponentError {
    let i = subtask_index(inst, scope, handle);
    if i < 0 { return invalid_subtask(handle); }
    if inst.subtasks[i].state != SUBTASK_STARTING {
        var msg: u8[..128] = "";
        format(msg,"cannot start subtask ",handle," in state ",subtask_name(inst.subtasks[i].state));
        return component_error(ComponentErrorKind.Resource,msg);
    }
    subtask_event(inst, i, SUBTASK_STARTED);
    return ComponentError {};
}

fn complete_subtask(inst: ComponentInstance&, scope: i64, handle: u32, value: ComponentVal) -> ComponentError {
    let i = subtask_index(inst, scope, handle);
    if i < 0 { return invalid_subtask(handle); }
    if inst.subtasks[i].state >= SUBTASK_RETURNED {
        var msg: u8[..128] = "";
        format(msg,"cannot complete subtask ",handle," already in terminal state ",subtask_name(inst.subtasks[i].state));
        return component_error(ComponentErrorKind.Resource,msg);
    }
    if value.pending { return canon_error("subtask result is still pending"); }
    // A subtask outlives the transient canonical argument and child arenas.
    if value.first >= 0 || value.ty == STRING || byte_list(inst.bindings,value.ty) {
        let saved, err = retain_payload(inst,value);
        if err.kind != ComponentErrorKind.None { return err; }
        inst.subtasks[i].saved = saved;
    } else { inst.subtasks[i].result = value; }
    subtask_event(inst, i, SUBTASK_RETURNED);
    return ComponentError {};
}

fn take_subtask_result(inst: ComponentInstance&, scope: i64, handle: u32) -> ComponentVal, ComponentError {
    let i = subtask_index(inst, scope, handle);
    if i < 0 { return ComponentVal {}, invalid_subtask(handle); }
    let saved = inst.subtasks[i].saved;
    if saved.count != 0 {
        let root = restore_payload(inst,saved);
        inst.subtasks[i].saved = SavedValue {};
        release_payload(inst,saved);
        return root,ComponentError {};
    }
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
    let _ = remove_events(inst.events, scope, handle);
    let saved = inst.subtasks[i].saved;
    inst.subtasks[i] = Subtask {};
    if saved.count != 0 { release_payload(inst,saved); }
    inst.live_handles -= 1;
    return ComponentError {};
}

fn join_waitable(inst: ComponentInstance&, scope: i64, handle: u32, set: u32) -> ComponentError {
    if set != 0 && object_index(inst, scope, set, true) < 0 {
        return component_error(ComponentErrorKind.Resource, "invalid waitable-set handle");
    }
    let task = subtask_index(inst, scope, handle);
    if task >= 0 {
        move_events(inst, scope, handle, set);
        inst.subtasks[task].set = set;
        return ComponentError {};
    }
    for i in inst.channels.len {
        let ch = inst.channels[i];
        if handle == 0 { continue; }
        if ch.reader_scope == scope && ch.reader == handle && (ch.host == 0 || !ch.host_reads) {
            move_events(inst, scope, handle, set);
            inst.channels[i].read.set = set;
            return ComponentError {};
        }
        if ch.writer_scope == scope && ch.writer == handle && (ch.host == 0 || ch.host_reads) {
            move_events(inst, scope, handle, set);
            inst.channels[i].write_set = set;
            return ComponentError {};
        }
    }
    return component_error(ComponentErrorKind.Resource, "invalid waitable");
}

fn move_events(inst: ComponentInstance&, scope: i64, handle: u32, set: u32) {
    var ev = remove_events(inst.events, scope, handle);
    if ev.code != 0 {
        ev.set = set;
        inst.events.push(ev);
    }
}

fn commit_read_stream(s: wrt::Store&, inst: ComponentInstance&, index: i64, ev: WaitEvent, read: WaitTarget) -> ComponentError {
    if ev.payload != CHANNEL_DROPPED {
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

fn check_wait_deadlock(inst: const ComponentInstance&, set: u32, scope: i64) -> ComponentError {
    for t in inst.subtasks {
        if t.scope == scope && t.handle != 0 && t.set == set && t.state < SUBTASK_RETURNED { return ComponentError {}; }
    }
    for ch in inst.channels {
        if (ch.reader_scope == scope && ch.read.set == set && ch.read.pending) ||
            (ch.writer_scope == scope && ch.write_set == set && (ch.staged > 0 || ch.rendezvous)) {
            return ComponentError {};
        }
    }
    return canon_error("deadlock waiting on waitable-set");
}

// A blocked read retains a guest address, never a borrowed memory slice.
// Validate it again on delivery. A writer may have grown memory in between.
fn commit_read_with<F>(s: wrt::Store&, inst: ComponentInstance&, ev: WaitEvent) -> ComponentError {
    let index = ev.channel;
    var read = inst.channels[index].read;
    if ev.code == 2 { read.count = (ev.payload>>4) as i64; }
    if ev.code == 4 || (ev.payload != CHANNEL_DROPPED && stream_width(inst,index) == 0) {
        let e = F(s, inst, index, read);
        if e.kind != ComponentErrorKind.None { return e; }
        inst.channels[index].delivered = false;
        inst.channels[index].read = WaitTarget { set: read.set, .. };
        return ComponentError {};
    }
    return commit_read_stream(s, inst, index, ev, read);
}

fn next_event_with<F>(s: wrt::Store&, inst: ComponentInstance&, set: u32, wait: bool, scope: i64) -> WaitEvent, ComponentError {
    for i in inst.events.len {
        let ev = inst.events[i];
        if ev.scope != scope || ev.set != set || set == 0 { continue; }
        if ev.channel >= 0 && (ev.code == 2 || ev.code == 4) {
            let e = commit_read_with(s, inst, ev, F);
            if e.kind != ComponentErrorKind.None { return WaitEvent {}, e; }
        }
        for j in i+1..inst.events.len { inst.events[j-1] = inst.events[j]; }
        inst.events.resize(inst.events.len-1, WaitEvent {});
        return ev, ComponentError {};
    }
    if wait { return WaitEvent {}, check_wait_deadlock(inst, set, scope); }
    return WaitEvent {}, ComponentError {};
}

fn cancel_channel_with<F>(s: wrt::Store&, inst: ComponentInstance&, index: i64, read: bool) -> u32, ComponentError {
    let ch = inst.channels[index];
    let future = inst.bindings.types[ch.ty-128].tag == 0x65;
    if read {
        if ch.delivered {
            // Completion won the race. Commit exactly once, but preserve
            // the notification already queued for the waitable.
            for i in inst.events.len {
                let ev = inst.events[i];
                if ev.scope == ch.reader_scope && ev.handle == ch.reader && ev.channel == index {
                    let e = commit_read_with(s, inst, ev, F);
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
            release_future(inst,index);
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

fn poll_set_with<F>(s: wrt::Store&, inst: ComponentInstance&, target: WaitTarget, wait: bool) -> u32, ComponentError {
    let range = check_range(s, target.memory, target.ptr, 8, 4);
    if range.kind != ComponentErrorKind.None { return 0, range; }
    let ev, e = next_event_with(s, inst, target.set, wait, target.scope, F);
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
