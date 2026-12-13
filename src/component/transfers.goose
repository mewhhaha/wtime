namespace wcomp;

import std;
import dictionary;
import component.linker;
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

fn pass_handle(inst: ComponentInstance&, ty: i64, raw: u32, to_guest: bool) -> u32, ComponentError {
    let rt = inst.bindings.types[ty-128];
    let id = rt.resource;
    if rt.tag == 0x69 {
        let handle, e = transfer_own(inst.resources, id, raw);
        if e.kind != ComponentErrorKind.None { return 0, e; }
        inst.transfers.push(Transfer { ty: id, owner: raw, handle: handle.table_id, owned: true, resident: false });
        return handle.table_id, ComponentError {};
    }
    let resident = to_guest && !locally_defined(inst.resources, id);
    let handle, e = borrow_resource(inst.resources, id, raw, resident);
    if e.kind != ComponentErrorKind.None { return 0, e; }
    inst.transfers.push(Transfer { ty: id, owner: handle.table_id, handle: handle.table_id, owned: false, resident: resident });
    return if to_guest && !resident { handle.rep } else { handle.table_id }, ComponentError {};
}

fn finish_transfers(inst: ComponentInstance&, base: i64, rollback: bool) {
    while inst.transfers.len > base {
        let t = inst.transfers.pop();
        if t.owned {
            if rollback { let _ = rollback_transfer_own(inst.resources, t.ty, t.owner, t.handle); }
        } else if t.resident {
            if inst.resources.handles.contains(t.handle) { let _, _ = drop_handle(inst.resources, t.ty, t.handle); }
        } else { end_lend(inst.resources, t.owner); }
    }
}

fn take_destructor<H>(pending: PendingDtor) -> ComponentError {
    let event = ComponentHostCall { id: pending.callback.id, destructor: pending };
    let args: ComponentVal[0] = [];
    var result = ComponentVal {};
    return H(event, args, &result);
}
