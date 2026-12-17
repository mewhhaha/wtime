namespace wcomp;

import component.linker;
import component.error;
import component.objects;

// The caller reclaims its value and byte arenas when the import returns.
// Use offsets relative to the retained root so forwarding and compaction
// do not need to walk or rewrite a retained tree.
fn retain_future(inst: ComponentInstance&, index: i64, root: ComponentVal) -> ComponentError {
    if root.first < 0 && root.ty != STRING && !byte_list(inst.bindings,root.ty) {
        inst.channels[index].value = root;
        return ComponentError {};
    }
    let saved, err = retain_payload(inst,root);
    if err.kind == ComponentErrorKind.None {
        inst.channels[index].value = ComponentVal { ty: root.ty, .. };
        inst.channels[index].saved = saved;
    }
    return err;
}

fn retain_payload(inst: ComponentInstance&, root: ComponentVal) -> SavedValue, ComponentError {
    let first = inst.future_values.len;
    let bytes = inst.future_bytes.len;
    inst.future_values.push(root);
    var i = first;
    var level = first+1;
    var depth = inst.limits.max_type_depth;
    var error = ComponentError {};
    while i < inst.future_values.len {
        if i == level {
            level = inst.future_values.len;
            depth -= 1;
        }
        let v = inst.future_values[i];
        if depth <= 0 || v.length < 0 {
            error = canon_error("invalid future payload");
            break;
        }
        if v.ty == STRING || byte_list(inst.bindings, v.ty) {
            if v.length > inst.bytes.len || v.bits > ((inst.bytes.len-v.length) as u64) {
                error = canon_error("invalid byte list");
                break;
            }
            let at = v.bits as i64;
            inst.future_values[i].bits = (inst.future_bytes.len-bytes) as u64;
            inst.future_bytes.append(inst.bytes[at..at+v.length]);
        } else if v.first >= 0 {
            let count = if discriminants(inst.bindings,v.ty) > 0 { 1 } else { v.length };
            if v.first > inst.children.len-count {
                error = canon_error("invalid future children");
                break;
            }
            inst.future_values[i].first = inst.future_values.len-first;
            inst.future_values.append(inst.children[v.first..v.first+count]);
        }
        i += 1;
    }
    if error.kind != ComponentErrorKind.None {
        inst.future_values.resize(first,ComponentVal {});
        inst.future_bytes.resize(bytes,0);
        return SavedValue {}, error;
    }
    return SavedValue { first: first, count: inst.future_values.len-first,
        bytes: bytes, length: inst.future_bytes.len-bytes }, ComponentError {};
}

fn future_value(inst: ComponentInstance&, index: i64) -> ComponentVal {
    let saved = inst.channels[index].saved;
    if saved.count == 0 { return inst.channels[index].value; }
    return restore_payload(inst,saved);
}

fn restore_payload(inst: ComponentInstance&, saved: SavedValue) -> ComponentVal {
    let base = inst.children.len;
    let bytes = inst.bytes.len;
    inst.bytes.append(inst.future_bytes[saved.bytes..saved.bytes+saved.length]);
    var root = ComponentVal {};
    for i in saved.count {
        var v = inst.future_values[saved.first+i];
        if v.ty == STRING || byte_list(inst.bindings,v.ty) { v.bits += bytes as u64; }
        else if v.first >= 0 { v.first += base-1; }
        if i == 0 { root = v; }
        else { inst.children.push(v); }
    }
    return root;
}

fn release_future(inst: ComponentInstance&, index: i64) {
    let saved = inst.channels[index].saved;
    if saved.count == 0 { return; }
    inst.channels[index].saved = SavedValue {};
    release_payload(inst,saved);
}

fn release_payload(inst: ComponentInstance&, saved: SavedValue) {
    let end = inst.future_values.len-saved.count;
    let bytes = inst.future_bytes.len-saved.length;
    for i in saved.first..end { inst.future_values[i] = inst.future_values[i+saved.count]; }
    if saved.length != 0 {
        for i in saved.bytes..bytes { inst.future_bytes[i] = inst.future_bytes[i+saved.length]; }
    }
    if end > saved.first {
        for i in inst.stream_items.len {
            if inst.stream_items[i].saved.first >= saved.first+saved.count {
                inst.stream_items[i].saved.first -= saved.count;
                inst.stream_items[i].saved.bytes -= saved.length;
            }
        }
        for i in inst.subtasks.len {
            if inst.subtasks[i].saved.first > saved.first {
                inst.subtasks[i].saved.first -= saved.count;
                inst.subtasks[i].saved.bytes -= saved.length;
            }
        }
        for i in inst.channels.len {
            if inst.channels[i].saved.first > saved.first {
                inst.channels[i].saved.first -= saved.count;
                inst.channels[i].saved.bytes -= saved.length;
            }
        }
    }
    inst.future_values.resize(end,ComponentVal {});
    inst.future_bytes.resize(bytes,0);
}

// Stream items and futures share the retained arenas. Coalesce consecutive
// roots from a batch before compacting, even if several queues are live.
fn erase_stream_items(inst: ComponentInstance&, index: i64, skip: i64, n: i64) {
    var left = n;
    var offset = skip;
    var out: i64 = 0;
    var i: i64 = 0;
    while i < inst.stream_items.len {
        let item = inst.stream_items[i];
        if item.channel != index || offset > 0 || left == 0 {
            if item.channel == index && offset > 0 { offset -= 1; }
            inst.stream_items[out] = item;
            out += 1;
            i += 1;
            continue;
        }
        var span = item.saved;
        i += 1;
        left -= 1;
        while i < inst.stream_items.len && left > 0 {
            let next = inst.stream_items[i];
            if next.channel != index || next.saved.first != span.first+span.count { break; }
            span.count += next.saved.count;
            span.length += next.saved.length;
            left -= 1;
            i += 1;
        }
        // Delivery cloned these into the destination scope. Cancellation
        // and reader close take the same path without making a copy.
        for j in span.first..span.first+span.count {
            let item_value = inst.future_values[j];
            if item_value.ty == ERROR_CONTEXT {
                let _ = drop_object(inst,HOST_CONTEXT_SCOPE,item_value.bits as u32,false);
            }
        }
        release_payload(inst,span);
    }
    inst.stream_items.resize(out,StreamItem { channel: 0, saved: SavedValue {} });
}
