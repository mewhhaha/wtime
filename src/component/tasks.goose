namespace wcomp;

import os;
import runtime.exec;
import runtime.store;
import wasi.store_machine;
import component.canonical;
import component.linker;
import component.error;
import component.events;
import component.transfers;
import types.types;
import types.error;

// A host re-export has no interpreter frames. Retain the original arguments
// across polls, and give the host a final poll on Store cancellation.
fn poll_host<H>(eng: wrt::Engine&, s: wrt::Store&, inst: ComponentInstance&, id: i64,
    result: ComponentVal&) -> i64, ComponentError {
    inst.wake_ns = -1;
    inst.parked = false;
    inst.cooperative = true;
    let err = invoke_component(eng, s, inst, id, inst.arguments, result, H);
    inst.cooperative = false;
    if err.kind == ComponentErrorKind.None && result.pending && !s.cancelled {
        inst.parked = true;
        inst.host_func = id;
        inst.host_poll += 1;
        inst.host_token = result.bits;
        if inst.wake_ns < 0 { inst.wake_ns = 0; }
        return inst.wake_ns, err;
    }
    inst.host_func = -1;
    inst.host_token = 0;
    inst.host_poll = 0;
    inst.arguments.clear();
    if s.cancelled { return -1, canon_error("execution cancelled"); }
    return -1, err;
}

// Poll one top-level async lift per Store. The core interpreter retains
// checked frames, fuel, labels and live roots while a host timer is pending.
// A nonnegative deadline means the caller should poll this instance again.
fn poll_interface<H>(eng: wrt::Engine&, s: wrt::Store&, inst: ComponentInstance&, interface: const u8[:],
    name: const u8[:], args: const ComponentVal[:], result: ComponentVal&) -> i64, ComponentError {
    return poll_lift(eng,s,inst,interface,name,args,result,false,H);
}

// Retain the checked interpreter frames or native stack across polls at
// a host import. The ordinary blocking call_interface API is unchanged.
fn poll_sync_interface<H>(eng: wrt::Engine&, s: wrt::Store&, inst: ComponentInstance&, interface: const u8[:],
    name: const u8[:], args: const ComponentVal[:], result: ComponentVal&) -> i64, ComponentError {
    return poll_lift(eng,s,inst,interface,name,args,result,true,H);
}

fn poll_lift<H>(eng: wrt::Engine&, s: wrt::Store&, inst: ComponentInstance&, interface: const u8[:],
    name: const u8[:], args: const ComponentVal[:], result: ComponentVal&, sync: bool) -> i64, ComponentError {
    if s.store_id != inst.store_id || s.engine_id != eng.engine_id { return -1, link_error("component belongs to another Store"); }
    if inst.call_depth != 0 { return -1, canon_error("cannot poll a nested component call"); }
    let outer = if inst.parents.len > 0 { inst.parents[0].sync_lift } else { inst.sync_lift };
    if inst.parked && sync != (outer >= 0) { return -1, canon_error("wrong poll mode for parked call"); }
    var failure = ComponentError {};
    loop {
        var due: i64 = -1;
        var local = ComponentVal {};
        if inst.lower.child && !s.cancelled {
            let lower = inst.lower;
            let target = inst.adapters[lower.adapter].target;
            inst.parents.push(ParkedLift { stack: s.stack.len, frames: s.frames.len, locals: s.locals.len,
                labels: s.labels.len, active: inst.native_active, poll: inst.native_poll, sync_lift: inst.sync_lift,
                sync_mark: inst.sync_mark, lower: lower });
            inst.native_poll = wwasi::NativePoll {};
            inst.lower = PendingLower {};
            inst.sync_lift = if inst.bindings.funcs[target].options.asynchronous { -1 } else { target };
            inst.wake_ns = -1;
            inst.parked = false;
            inst.cooperative = true;
            failure = invoke_component(eng,s,inst,target,inst.arguments[lower.first..],local,H);
            inst.cooperative = false;
            if inst.parked { due = inst.wake_ns; }
        } else {
            let mode = if inst.parked { inst.sync_lift >= 0 } else { sync };
            let deadline, err = poll_current(eng,s,inst,interface,name,args,local,mode,failure,H);
            due = deadline;
            failure = err;
        }
        // Crossing an adapter is internal. Return to the embedding
        // only for a real yield, an outstanding host call or completion.
        if due >= 0 && inst.lower.child && !s.cancelled { continue; }
        if inst.parents.len == 0 || due >= 0 {
            result = local;
            return due,failure;
        }
        // Reinstall the waiting import and publish its result exactly
        // once. Failures take the same path as an aborted host callback.
        let parent = inst.parents.pop();
        inst.sync_lift = parent.sync_lift;
        inst.sync_mark = parent.sync_mark;
        inst.native_poll = parent.poll;
        inst.lower = parent.lower;
        inst.lower.child = false;
        inst.lower.ready = true;
        inst.lower.poll = 1;
        inst.lower.value = local;
        inst.wake_ns = -1;
        inst.parked = true;
    }
}

fn poll_current<H>(eng: wrt::Engine&, s: wrt::Store&, inst: ComponentInstance&, interface: const u8[:],
    name: const u8[:], args: const ComponentVal[:], result: ComponentVal&, sync: bool, child_error: ComponentError) -> i64, ComponentError {
    let parent = if inst.parents.len == 0 { ParkedLift {} } else { inst.parents[inst.parents.len-1] };
    if !inst.parked {
        if s.frames.len != 0 || s.locals.len != 0 || s.labels.len != 0 || s.stack.len != 0 || s.quantum != 0 {
            return -1, canon_error("async call requires an idle Store");
        }
        let id, err = get_func(inst, name, interface);
        if err.kind != ComponentErrorKind.None { return -1, err; }
        let f = inst.bindings.funcs[id];
        if !sync && f.host && inst.bindings.types[f.signature-128].tag == 0x43 {
            if inst.arguments.len != 0 { return -1, canon_error("async call requires idle arguments"); }
            for arg in args { inst.arguments.push(arg); }
            return poll_host(eng, s, inst, id, result, H);
        }
        if sync {
            if f.host || f.options.asynchronous {
                return -1, canon_error("expected a synchronous lift");
            }
            inst.sync_lift = id;
        } else if !f.options.asynchronous { return -1, canon_error("expected an async lift"); }
        inst.error = ComponentError {};
        inst.wake_ns = -1;
        inst.cooperative = true;
        let e = invoke_component(eng, s, inst, id, args, result, H);
        inst.cooperative = false;
        if sync && !inst.parked { inst.sync_lift = -1; inst.wake_ns = -1; }
        return inst.wake_ns, e;
    }
    if !s.cancelled && clock_ns() < inst.wake_ns { return inst.wake_ns, ComponentError {}; }
    if inst.host_func >= 0 { return poll_host(eng, s, inst, inst.host_func, result, H); }
    inst.wake_ns = -1;
    inst.parked = false;
    inst.call_depth += 1;
    inst.cooperative = true;
    var failed = child_error;
    if failed.kind != ComponentErrorKind.None {
        let lower = inst.lower;
        inst.lower = PendingLower {};
        finish_transfers(inst,lower.mark,false);
        inst.arguments.resize(lower.first,ComponentVal {});
        inst.bytes.resize(lower.bytes,0);
        inst.children.resize(lower.children,ComponentVal {});
    } else if inst.lower.adapter >= 0 { failed = drive_lower(eng, s, inst, inst.lower, H); }
    else if s.cancelled {
        inst.waiting = WaitTarget {};
        failed = canon_error("execution cancelled");
    } else if inst.waiting.set != 0 {
        let target = inst.waiting;
        inst.waiting = WaitTarget {};
        let code, err = poll_set_with(s, inst, target, true) { store, instance, slot, target_read =>
            let _, error = deliver_channel(eng,store,instance,slot,target_read.options,target_read.ptr,target_read.count,H);
            error
        };
        s.pause_after_host = false;
        failed = err;
        if code != 0 { s.stack[s.stack.len-1] = wtype::val_u32(code); }
    }
    if failed.kind != ComponentErrorKind.None {
        if inst.native_poll.waiting {
            // Unwind the active machine stack before clearing its lower
            // arguments. Return the original host error to the poller.
            let empty: wtype::Value[0] = [];
            let failure = wtype::err_new(wtype::ErrorKind.Host,failed.message);
            let _ = poll_native_core(eng,s,inst,inst.native_poll.address,empty,failure,H);
        }
        s.frames.resize(parent.frames,wrt::CallFrame { .. });
        s.locals.resize(parent.locals,wtype::Value {});
        s.labels.resize(parent.labels,wrt::LabelFrame {});
        s.stack.resize(parent.stack,wtype::Value {});
        inst.call_depth -= 1;
        inst.cooperative = false;
        if sync {
            finish_transfers(inst,inst.sync_mark,false);
            inst.sync_lift = -1;
        } else {
            let task = inst.tasks.pop();
            finish_transfers(inst, task.mark, false);
        }
        return -1, failed;
    }
    if inst.wake_ns >= 0 {
        inst.call_depth -= 1;
        inst.cooperative = false;
        inst.parked = true;
        return inst.wake_ns, ComponentError {};
    }
    inst.waiting = WaitTarget {};
    var out = wrt::RunOutcome {};
    let callback = !sync && inst.tasks[inst.tasks.len-1].callback >= 0;
    // A parked callback between core calls has no frames to resume.
    if !callback || inst.tasks[inst.tasks.len-1].callback_status == 0 {
        if inst.native_poll.waiting {
            let empty: wtype::Value[0] = [];
            out = poll_native_core(eng,s,inst,inst.native_poll.address,empty,wtype::err_ok(),H);
        } else {
            out = wrt::run_active_frames(eng, s, parent.stack, parent.frames, parent.locals, parent.labels) { kind, addr =>
                wrt::stack_result(dispatch_component(eng, s, inst, kind, addr, H))
            };
        }
    }
    if callback { out = drive_callback(eng, s, inst, out, H); }
    inst.call_depth -= 1;
    if sync {
        inst.cooperative = false;
        if out.kind == wrt::OutcomeKind.Paused && (inst.lower.adapter >= 0 || inst.native_poll.pending_debit != 0) {
            inst.parked = true;
            return inst.wake_ns, ComponentError {};
        }
        let id = inst.sync_lift;
        inst.sync_lift = -1;
        inst.wake_ns = -1;
        return -1, finish_sync(eng,s,inst,id,inst.sync_mark,out,result,H);
    }
    let e = finish_task(inst, out, result);
    inst.cooperative = false;
    return inst.wake_ns, e;
}

// Poll due calls and sleep once for the earliest pending timer. Each slot
// owns a distinct Store and instance supplied by the embedding callback.
fn run_concurrent<Poll>(n: i64, results: ComponentVal[:], errors: ComponentError[:]) {
    var deadlines: i64[>..] = [];
    deadlines.resize(n, 0);
    var active = n;
    while active > 0 {
        var next: i64 = 9223372036854775807;
        for i in n {
            if deadlines[i] < 0 { continue; }
            if deadlines[i] <= clock_ns() {
                let deadline, err = Poll(i, &results[i]);
                errors[i] = err;
                deadlines[i] = if err.kind == ComponentErrorKind.None { deadline } else { -1 };
                if deadlines[i] < 0 { active -= 1; continue; }
            }
            if deadlines[i] < next { next = deadlines[i]; }
        }
        if active == 0 { break; }
        let delay = next-clock_ns();
        if delay > 0 { sleep_ms((delay-1)/1000000+1); }
    }
}

// Schedule host work in a component namespace. The returned handle is a
// normal subtask, so guests use waitable.join, subtask.cancel and drop.
fn schedule_subtask(inst: ComponentInstance&, scope: i64) -> u32, ComponentError {
    let id, err = new_subtask(inst,scope);
    if err.kind == ComponentErrorKind.None {
        let i = subtask_index(inst,scope,id);
        inst.subtasks[i].scheduled = true;
    }
    return id,err;
}

// One turn per ready child, with an absolute wake time in nanoseconds.
// Poll may enqueue children, cancel a sibling or reuse a dropped slot.
// Only the (scope, handle) pairs present at entry can run in this turn.
fn poll_subtasks<Poll>(inst: ComponentInstance&, now: i64) -> i64, ComponentError {
    if inst.polling_children { return -1,canon_error("cannot recursively poll subtasks"); }
    inst.polling_children = true;
    var ready: i64[>..] = [];
    var ids: u32[>..] = [];
    var scopes: i64[>..] = [];
    for t,i in inst.subtasks {
        if t.scheduled && t.state < SUBTASK_RETURNED && t.deadline <= now {
            ready.push(i);
            ids.push(t.handle);
            scopes.push(t.scope);
        }
    }
    var failure = ComponentError {};
    for index,k in ready {
        let t = inst.subtasks[index];
        if !t.scheduled || t.handle != ids[k] || t.scope != scopes[k] || t.state >= SUBTASK_RETURNED { continue; }
        if t.state == SUBTASK_STARTING { subtask_event(inst,index,SUBTASK_STARTED); }
        let bytes = inst.bytes.len;
        let children = inst.children.len;
        var value = ComponentVal {};
        let due, err = Poll(t.scope,t.handle,&value);
        var status = err;
        let current = inst.subtasks[index];
        if current.handle == t.handle && current.scope == t.scope && current.state < SUBTASK_RETURNED {
            if status.kind == ComponentErrorKind.None {
                if due < 0 { status = complete_subtask(inst,t.scope,t.handle,value); }
                else { inst.subtasks[index].deadline = due; }
            }
            if status.kind != ComponentErrorKind.None { let _, _ = cancel_subtask(inst,t.scope,t.handle); }
        }
        inst.bytes.resize(bytes,0);
        inst.children.resize(children,ComponentVal {});
        if failure.kind == ComponentErrorKind.None { failure = status; }
    }
    inst.polling_children = false;
    var next: i64 = -1;
    for t in inst.subtasks {
        if t.scheduled && t.state < SUBTASK_RETURNED && (next < 0 || t.deadline < next) { next = t.deadline; }
    }
    return next,failure;
}
