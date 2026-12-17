namespace wcomp;

import component.channels;
import component.linker;
import component.transfers;
import component.error;

// Read the same queue as the byte API, but return typed component values.
// Record streams supplied by a host have a separate pull_item callback.
fn pull_items(inst: ComponentInstance&, index: i64, count: i64, out: ComponentVal[>..]&) -> u32, ComponentError {
    let ch = inst.channels[index];
    let width = stream_width(inst, index);
    if ch.reader == 0 || ch.host != 0 || ch.read.pending || count < 0 || width == 0 ||
        inst.bindings.types[ch.ty-128].tag != 0x66 { return 0, canon_error("invalid stream read"); }
    if count == 0 { return 0, ComponentError {}; }
    let available = readable_bytes(ch)/width;
    if available == 0 { return if ch.writer == 0 { CHANNEL_DROPPED } else { CHANNEL_BLOCKED }, ComponentError {}; }
    let n = if available > count { count } else { available };
    let elem = channel_element(inst, ch.ty);
    for i in n { out.push(queued_value(inst, elem, ch.first+i*width, width)); }
    finish_stream_read(inst, index, n*width);
    return (n as u32)<<4, ComponentError {};
}

fn push_owned(inst: ComponentInstance&, index: i64, owners: const u32[:]) -> u32, ComponentError {
    let ch = inst.channels[index];
    let elem = channel_element(inst, ch.ty);
    if ch.writer == 0 || ch.host != 0 || handle_kind(inst.bindings, elem) != 0x69 ||
        inst.bindings.types[ch.ty-128].tag != 0x66 { return 0, canon_error("invalid owned stream write"); }
    if ch.reader == 0 { return CHANNEL_DROPPED, ComponentError {}; }
    if ch.drop_hook == 0 { return 0, canon_error("owned stream requires a readable drop hook"); }
    if owners.len == 0 { return 0, ComponentError {}; }
    let n, staged, plan = stream_write_plan(inst, index, owners.len, true);
    if plan.kind != ComponentErrorKind.None { return 0, plan; }
    let err = buffer_owned(inst, index, owners[..n], staged);
    if err.kind != ComponentErrorKind.None { return 0, err; }
    return if staged { CHANNEL_BLOCKED } else { (n as u32)<<4 }, ComponentError {};
}

// Goose host callbacks are statically dispatched. Store a host callback
// ID, then supply the normal host dispatcher on registration and close.
fn stream_set_on_readable_drop<H>(inst: ComponentInstance&, index: i64, id: u32) -> ComponentError {
    if index < 0 || index >= inst.channels.len || id == 0 { return canon_error("invalid stream drop hook"); }
    let ch = inst.channels[index];
    if ch.host != 0 || (ch.reader == 0 && ch.writer == 0) || inst.bindings.types[ch.ty-128].tag != 0x66 {
        return canon_error("invalid stream drop hook");
    }
    if ch.reader == 0 {
        let empty: ComponentVal[0] = [];
        var ignored = ComponentVal {};
        return H(ComponentHostCall { id: id, channel: index, .. }, empty, &ignored);
    }
    if stream_width(inst, index) == 0 && handle_kind(inst.bindings, channel_element(inst, ch.ty)) != 0x69 {
        return canon_error("unsupported stream element type");
    }
    inst.channels[index].drop_hook = id;
    return ComponentError {};
}
