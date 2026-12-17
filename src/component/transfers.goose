namespace wcomp;

import std;
import dictionary;
import component.linker;
import component.debug_type;
import component.objects;
import component.error;
import component.resource;

fn handle_kind(l: const ComponentLinker&, ty: i64) -> u8 {
    if ty < 128 || ty-128 >= l.types.len { return 0; }
    let tag = l.types[ty-128].tag;
    return if tag == 0x68 || tag == 0x69 { tag } else { 0 };
}

fn argument_matches(l: const ComponentLinker&, want: i64, got: i64) -> bool {
    if want == got { return true; }
    return handle_kind(l, want) == 0x68 && handle_kind(l, got) == 0x69
        && l.types[want-128].resource == l.types[got-128].resource;
}

fn transfer_type(l: const ComponentLinker&, ty: i64) -> bool {
    return ty == ERROR_CONTEXT || handle_kind(l, ty) != 0 || channel_type(l, ty);
}

fn rekey_reader(inst: ComponentInstance&, index: i64, scope: i64, id: u32) {
    let ch = inst.channels[index];
    for i in inst.events.len {
        let ev = inst.events[i];
        if ev.scope == ch.reader_scope && ev.handle == ch.reader {
            inst.events[i].scope = scope;
            inst.events[i].handle = id;
        }
    }
    inst.channels[index].reader = id;
    inst.channels[index].reader_scope = scope;
}

fn transfer_reader(inst: ComponentInstance&, ty: i64, raw: u32, src: i64, dest: i64) -> u32, ComponentError {
    let tag = inst.bindings.types[ty-128].tag;
    let kind = if tag == 0x65 { "future" } else { "stream" };
    var msg: u8[>..] = [];
    for i in inst.channels.len {
        let ch = inst.channels[i];
        if raw == 0 || ch.reader_scope != src || ch.reader != raw || ch.held || ch.forward >= 0 ||
            (ch.host != 0 && ch.host_reads) || inst.bindings.types[ch.ty-128].tag != tag { continue; }
        if ch.ty != ty {
            let expected = inst.bindings.types[ty-128];
            let actual = inst.bindings.types[ch.ty-128];
            format(msg, kind, " transfer: payload type mismatch (expected ");
            debug_component_type(inst.bindings,inst.bindings.fields[expected.first].ty,true,msg);
            msg.append(", handle has ");
            debug_component_type(inst.bindings,inst.bindings.fields[actual.first].ty,true,msg);
            msg.push(41);
        } else if ch.read.pending && !ch.delivered {
            format(msg, "cannot transfer ", kind, " readable handle while a read is pending");
        } else if ch.read.set != 0 {
            format(msg, "cannot transfer ", kind, " readable handle while joined to a waitable set");
        } else {
            let id, err = reserve_async_ids(inst, dest, 1);
            if err.kind != ComponentErrorKind.None { return 0, err; }
            inst.transfers.push(Transfer { channel: i, scope: src, owner: raw, handle: id, .. });
            rekey_reader(inst, i, dest, id);
            return id, ComponentError {};
        }
        return 0, component_error(ComponentErrorKind.Resource, msg);
    }
    format(msg, "invalid ", kind, " readable handle ", raw);
    return 0, component_error(ComponentErrorKind.Resource, msg);
}

fn pass_handle(inst: ComponentInstance&, ty: i64, raw: u32, to_guest: bool, scope: i64 = 0) -> u32, ComponentError {
    let from_scope = if to_guest { HOST_CONTEXT_SCOPE } else { scope };
    let dest = if to_guest { scope } else { HOST_CONTEXT_SCOPE };
    if channel_type(inst.bindings, ty) { return transfer_reader(inst, ty, raw, from_scope, dest); }
    if ty == ERROR_CONTEXT {
        let id, e = clone_context(inst, from_scope, dest, raw);
        if e.kind == ComponentErrorKind.None {
            inst.transfers.push(Transfer { context: true, scope: dest, handle: id, .. });
        }
        return id, e;
    }
    let rt = inst.bindings.types[ty-128];
    let id = rt.resource;
    if rt.tag == 0x69 {
        let handle, e = transfer_own(inst.resources, id, raw);
        if e.kind != ComponentErrorKind.None { return 0, e; }
        inst.transfers.push(Transfer { ty: id, owner: raw, handle: handle.table_id, owned: true, resident: false, .. });
        return handle.table_id, ComponentError {};
    }
    let resident = to_guest && !locally_defined(inst.resources, id);
    let handle, e = borrow_resource(inst.resources, id, raw, resident);
    if e.kind != ComponentErrorKind.None { return 0, e; }
    inst.transfers.push(Transfer { ty: id, owner: handle.table_id, handle: handle.table_id, owned: false, resident: resident, .. });
    return if to_guest && !resident { handle.rep } else { handle.table_id }, ComponentError {};
}

fn finish_transfers(inst: ComponentInstance&, base: i64, rollback: bool) {
    while inst.transfers.len > base {
        let t = inst.transfers.pop();
        if t.channel >= 0 {
            if rollback { rekey_reader(inst, t.channel, t.scope, t.owner); }
        } else if t.context {
            // The source is still live until conversion commits. Revoking
            // an unpublished clone never removes the shared message.
            if rollback {
                let i = object_index(inst, t.scope, t.handle, false);
                if i >= 0 {
                    inst.objects[i] = AsyncObject {};
                    inst.live_handles -= 1;
                }
            }
        } else if t.owned {
            if rollback { let _ = rollback_transfer_own(inst.resources, t.ty, t.owner, t.handle); }
        } else if t.resident {
            if inst.resources.handles.contains(t.handle) { let _, _ = drop_handle(inst.resources, t.ty, t.handle); }
        } else { end_lend(inst.resources, t.owner); }
    }
}

// A guest can stage exactly one item. Keep its ownership journal
// separate from nested calls until a read commits it or either peer
// cancels. Error contexts are copies managed by the retained payload.
fn stage_moves(inst: ComponentInstance&, index: i64, base: i64) {
    for j in base..inst.transfers.len {
        var t = inst.transfers[j];
        if !t.context {
            t.queue = index;
            inst.pending_moves.push(t);
        }
    }
}

fn settle_moves(inst: ComponentInstance&, index: i64, rollback: bool) {
    let base = inst.transfers.len;
    var out: i64 = 0;
    for i in inst.pending_moves.len {
        let t = inst.pending_moves[i];
        if t.queue == index {
            if rollback { inst.transfers.push(t); }
        } else {
            inst.pending_moves[out] = t;
            out += 1;
        }
    }
    inst.pending_moves.resize(out,Transfer { .. });
    finish_transfers(inst,base,rollback);
}

fn take_destructor<H>(pending: PendingDtor) -> ComponentError {
    let event = ComponentHostCall { id: pending.callback.id, destructor: pending };
    let args: ComponentVal[0] = [];
    var result = ComponentVal {};
    return H(event, args, &result);
}
