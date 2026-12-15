namespace wcomp;

import std;
import component.linker;
import component.error;

// Scope zero belongs to the root component. Host copies must not be
// usable as guest handles, even if their numeric IDs coincide.
let HOST_CONTEXT_SCOPE: i64 = -1;

// Each component and the host have independent async handle spaces.
// Moving a readable consumes a fresh ID without increasing the live count.
fn reserve_async_ids(inst: ComponentInstance&, scope: i64, count: u64) -> u32, ComponentError {
    for i in inst.async_scopes.len {
        if inst.async_scopes[i].scope != scope { continue; }
        let next = inst.async_scopes[i].next;
        if next + count > 0xffffffff {
            return 0, component_error(ComponentErrorKind.LimitExceeded, "async handle ID space exhausted");
        }
        inst.async_scopes[i].next += count;
        return next as u32, ComponentError {};
    }
    inst.async_scopes.push(AsyncScope { scope: scope, next: 1+count });
    return 1, ComponentError {};
}

fn object_index(inst: const ComponentInstance&, scope: i64, handle: u32, set: bool) -> i64 {
    if handle == 0 { return -1; }
    for i in inst.objects.len {
        let obj = inst.objects[i];
        if obj.scope == scope && obj.handle == handle && obj.is_set == set { return i; }
    }
    return -1;
}

fn insert_object(inst: ComponentInstance&, scope: i64, set: bool, start: i64, length: i64) -> u32, ComponentError {
    if inst.live_handles >= inst.limits.max_resource_handles {
        return 0, component_error(ComponentErrorKind.LimitExceeded, "async handle limit exceeded");
    }
    let next, err = reserve_async_ids(inst, scope, 1);
    if err.kind != ComponentErrorKind.None { return 0, err; }
    let obj = AsyncObject { handle: next, scope: scope, is_set: set, start: start, length: length };
    inst.live_handles += 1;
    for i in inst.objects.len {
        if inst.objects[i].handle == 0 { inst.objects[i] = obj; return obj.handle, ComponentError {}; }
    }
    inst.objects.push(obj);
    return obj.handle, ComponentError {};
}

fn new_object(inst: ComponentInstance&, scope: i64, set: bool, message: const u8[:]) -> u32, ComponentError {
    if message.len > 65536 { return 0, component_error(ComponentErrorKind.LimitExceeded, "error-context debug message too long"); }
    let id, e = insert_object(inst, scope, set, inst.debug_bytes.len, message.len);
    if e.kind == ComponentErrorKind.None { inst.debug_bytes.append(message); }
    return id, e;
}

fn clone_context(inst: ComponentInstance&, from_scope: i64, to_scope: i64, handle: u32) -> u32, ComponentError {
    let i = object_index(inst, from_scope, handle, false);
    if i < 0 {
        var msg: u8[..64] = "";
        format(msg, "invalid error-context handle ", handle);
        return 0, component_error(ComponentErrorKind.Resource, msg);
    }
    let obj = inst.objects[i];
    return insert_object(inst, to_scope, false, obj.start, obj.length);
}

fn drop_object(inst: ComponentInstance&, scope: i64, handle: u32, set: bool) -> ComponentError {
    let i = object_index(inst, scope, handle, set);
    if i < 0 { return component_error(ComponentErrorKind.Resource, "invalid async handle"); }
    let obj = inst.objects[i];
    if set {
        for t in inst.subtasks {
            if t.scope == scope && t.set == handle { return component_error(ComponentErrorKind.Resource, "cannot drop waitable-set with live joined waitables"); }
        }
        for ch in inst.channels {
            if (ch.reader_scope == scope && ch.read.set == handle) || (ch.writer_scope == scope && ch.write_set == handle) {
                return component_error(ComponentErrorKind.Resource, "cannot drop waitable-set with live joined waitables");
            }
        }
    }
    inst.objects[i] = AsyncObject {};
    inst.live_handles -= 1;
    if obj.length > 0 {
        // Clones share an immutable span. Only its last handle can
        // remove it and shift the remaining message offsets.
        for other in inst.objects {
            if other.length > 0 && other.start == obj.start { return ComponentError {}; }
        }
        let end = inst.debug_bytes.len-obj.length;
        for j in obj.start..end { inst.debug_bytes[j] = inst.debug_bytes[j+obj.length]; }
        for j in inst.objects.len {
            if inst.objects[j].start > obj.start { inst.objects[j].start -= obj.length; }
        }
        inst.debug_bytes.resize(end, 0);
    }
    return ComponentError {};
}
