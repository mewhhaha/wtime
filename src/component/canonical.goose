namespace wcomp;

import std;
import types.error;
import types.types;
import runtime.store;
import decode.reader;
import runtime.exec;
import wasi.store_machine;
import component.linker;
import component.future_values;
import component.objects;
import component.native;
import component.indirect;
import component.channels;
import component.events;
import component.strings;
import component.resource;
import component.transfers;
import component.error;
import component.reader;
import component.sections;
import component.scope;
import component.validation_canon;

fn core_type(ty: i64) -> wtype::ValType {
    if ty == F32 { return wtype::vt_f32(); }
    if ty == F64 { return wtype::vt_f64(); }
    if ty == S64 || ty == U64 { return wtype::vt_i64(); }
    return wtype::vt_i32();
}

fn lower_scalar(v: ComponentVal) -> wtype::Value {
    var bits = scalar_bits(v.ty, v.bits);
    if v.ty == S8 && bits >= 128 { bits |= 0xffffff00; }
    if v.ty == S16 && bits >= 32768 { bits |= 0xffff0000; }
    return wtype::Value { kind: core_type(v.ty).kind, lo: bits, .. };
}

fn lift_scalar(l: const ComponentLinker&, ty: i64, core: wtype::Value) -> ComponentVal, ComponentError {
    if core.kind != core_type(ty).kind { return ComponentVal {}, canon_error("unexpected core result type"); }
    if ty == CHAR && !valid_char(core.lo) { return ComponentVal {}, canon_error("invalid Unicode scalar value"); }
    let n = discriminants(l, ty);
    if n > 0 && core.lo >= (n as u64) {
        let tag = l.types[ty-128].tag;
        let label = if tag == 0x6a { "result" } else if tag == 0x6b { "option" } else if tag == 0x6d { "enum" } else { "variant" };
        var msg: u8[>..] = [];
        format(msg, label, " discriminant ", core.lo, " out of bounds");
        if tag == 0x6a || tag == 0x6b { msg.append(" (expected 0 or 1)"); }
        return ComponentVal {}, canon_error(msg);
    }
    return ComponentVal { ty: ty, bits: lifted_bits(ty, core.lo), .. }, ComponentError {};
}

fn direct_value(l: const ComponentLinker&, ty: i64) -> bool {
    if ty == ERROR_CONTEXT || (ty >= CHAR && ty <= BOOL) || handle_kind(l, ty) != 0 || channel_type(l, ty) { return true; }
    return (discriminants(l, ty) > 0 || flag_count(l, ty) > 0) && abi_layout(l, ty).flat == 1;
}

// A record concatenates its fields. A variant reserves the largest
// payload. Different 32-bit kinds join as i32, any wider mix as i64.
fn joined_kind(a: wtype::ValType, b: wtype::ValType) -> wtype::ValType {
    if a.kind == b.kind { return a; }
    if a.kind == wtype::ValKind.F64 || b.kind == wtype::ValKind.F64 ||
       a.kind == wtype::ValKind.I64 || b.kind == wtype::ValKind.I64 { return wtype::vt_i64(); }
    return wtype::vt_i32();
}

recursive fn flat_params(l: const ComponentLinker&, ty: i64, params: wtype::ValType[>..]&, depth: i64) -> bool {
    let width = abi_layout(l, ty).flat;
    if depth <= 0 || width == 0 || width > 16 { return false; }
    if ty == STRING || list_element(l, ty) != 0 {
        params.push(wtype::vt_i32());
        params.push(wtype::vt_i32());
        return true;
    }
    if flag_count(l, ty) > 0 {
        for _ in width { params.push(wtype::vt_i32()); }
        return true;
    }
    if direct_value(l, ty) { params.push(core_type(ty)); return true; }
    if ty < 128 { return false; }
    let t = l.types[ty-128];
    if discriminants(l, ty) > 0 {
        params.push(wtype::vt_i32());
        let start = params.len;
        for i in t.first..t.end {
            let child = l.fields[i].ty;
            if child == 0 { continue; }
            let end = params.len;
            if !flat_params(l, child, params, depth-1) { return false; }
            let width = params.len-end;
            for j in width {
                params[start+j] = if start+j < end { joined_kind(params[start+j], params[end+j]) } else { params[end+j] };
            }
            params.resize(if start+width > end { start+width } else { end }, wtype::vt_i32());
        }
        return true;
    }
    if t.tag != 0x72 && t.tag != 0x6f { return false; }
    for i in t.first..t.end {
        if !flat_params(l, l.fields[i].ty, params, depth-1) { return false; }
    }
    return true;
}

// A list stores elements in their aligned memory layout, not their flat
// call layout. Reserve sibling slots before lifting any nested children.
recursive fn lift_list(inst: ComponentInstance&, s: const wrt::Store&, options: CanonOptions, ty: i64,
    ptr: u64, length: u64, depth: i64) -> ComponentVal, ComponentError {
    let mem = options.memory;
    if byte_list(inst.bindings, ty) { return lift_bytes(inst, s, mem, ty, ptr, length); }
    let elem = list_element(inst.bindings, ty);
    let layout = abi_layout(inst.bindings, elem);
    if length > (inst.limits.max_list_elements as u64) {
        return ComponentVal {}, component_error(ComponentErrorKind.LimitExceeded, "list length exceeds limit");
    }
    if layout.size > 4294967295 { return ComponentVal {}, canon_error("list byte size overflow"); }
    let range = check_range(s, mem, ptr, length*(layout.size as u64), layout.alignment);
    if range.kind != ComponentErrorKind.None { return ComponentVal {}, range; }
    let start = inst.children.len;
    inst.children.resize(start+(length as i64), ComponentVal {});
    for i in (length as i64) {
        let v, e = lift_memory(inst, s, options, elem, ptr+((i*layout.size) as u64), depth-1);
        if e.kind != ComponentErrorKind.None { return ComponentVal {}, e; }
        inst.children[start+i] = v;
    }
    return ComponentVal { ty: ty, length: length as i64, first: start, .. }, ComponentError {};
}

recursive fn lift_memory(inst: ComponentInstance&, s: const wrt::Store&, options: CanonOptions, ty: i64,
    ptr: u64, depth: i64) -> ComponentVal, ComponentError {
    if depth <= 0 { return ComponentVal {}, canon_error("parameter nesting limit exceeded"); }
    let mem = options.memory;
    let layout = abi_layout(inst.bindings, ty);
    let range = check_range(s, mem, ptr, layout.size as u64, layout.alignment);
    if range.kind != ComponentErrorKind.None { return ComponentVal {}, range; }
    if ty == STRING || list_element(inst.bindings, ty) != 0 {
        let data, _ = wrt::mem_load_u32(s, mem as u32, ptr);
        let n, _ = wrt::mem_load_u32(s, mem as u32, ptr+4);
        if ty != STRING { return lift_list(inst, s, options, ty, data, n, depth); }
        return lift_text(inst, s, options, data, n);
    }
    let flags = flag_count(inst.bindings, ty);
    if flags > 32 {
        let start = inst.children.len;
        for i in layout.flat {
            let word, _ = wrt::mem_load_u32(s, mem as u32, ptr+((i*4) as u64));
            inst.children.push(ComponentVal { ty: U32, bits: (word as u64) & flag_mask(flags-i*32), .. });
        }
        return ComponentVal { ty: ty, first: start, length: layout.flat, .. }, ComponentError {};
    }
    let count = discriminants(inst.bindings, ty);
    if count > 0 || direct_value(inst.bindings, ty) {
        let width = if count > 0 { discriminant_size(count) } else { layout.size };
        var bits: u64 = 0;
        for i in width { bits |= (wrt::mem_read_u8(s, mem as u32, ptr+(i as u64)) as u64) << (8*i); }
        if count > 0 {
            if bits >= (count as u64) { return ComponentVal {}, canon_error("invalid variant discriminant"); }
            let t = inst.bindings.types[ty-128];
            let j = if t.tag == 0x6b { (bits as i64)-1 } else { bits as i64 };
            if j >= 0 && inst.bindings.fields[t.first+j].ty != 0 {
                let v, e = lift_memory(inst, s, options, inst.bindings.fields[t.first+j].ty, ptr+(layout.payload as u64), depth-1);
                if e.kind != ComponentErrorKind.None { return ComponentVal {}, e; }
                return variant_value(inst, ty, bits, v), ComponentError {};
            }
        } else if transfer_type(inst.bindings, ty) {
            let passed, e = pass_handle(inst, ty, bits as u32, false, options.scope);
            if e.kind != ComponentErrorKind.None { return ComponentVal {}, e; }
            bits = passed;
        } else if ty == CHAR && !valid_char(bits) { return ComponentVal {}, canon_error("invalid Unicode scalar value"); }
        else if ty == BOOL && bits != 0 { bits = 1; }
        else if flags > 0 { bits &= flag_mask(flags); }
        return ComponentVal { ty: ty, bits: lifted_bits(ty, bits), .. }, ComponentError {};
    }
    if ty < 128 { return ComponentVal {}, canon_error("unsupported memory parameter"); }
    let t = inst.bindings.types[ty-128];
    if t.tag != 0x72 && t.tag != 0x6f { return ComponentVal {}, canon_error("unsupported memory parameter"); }
    let start = inst.children.len;
    inst.children.resize(start+t.end-t.first, ComponentVal {});
    var offset: i64 = 0;
    for i in t.first..t.end {
        let child = inst.bindings.fields[i].ty;
        let field = abi_layout(inst.bindings, child);
        offset = align_to(offset, field.alignment);
        let v, e = lift_memory(inst, s, options, child, ptr+(offset as u64), depth-1);
        if e.kind != ComponentErrorKind.None { return ComponentVal {}, e; }
        inst.children[start+i-t.first] = v;
        offset += field.size;
    }
    return ComponentVal { ty: ty, length: t.end-t.first, first: start, .. }, ComponentError {};
}

recursive fn lift_flat(inst: ComponentInstance&, s: const wrt::Store&, options: CanonOptions, ty: i64,
    values: const wtype::Value[:], cursor: i64, depth: i64) -> ComponentVal, ComponentError {
    if depth <= 0 { return ComponentVal {}, canon_error("parameter nesting limit exceeded"); }
    if ty == STRING || list_element(inst.bindings, ty) != 0 {
        let ptr = values[cursor].lo & 0xffffffff;
        let size = values[cursor+1].lo & 0xffffffff;
        if ty == STRING { return lift_text(inst, s, options, ptr, size); }
        return lift_list(inst, s, options, ty, ptr, size, depth);
    }
    let flags = flag_count(inst.bindings, ty);
    if flags > 32 {
        let start = inst.children.len;
        let words = (flags+31)/32;
        for i in words {
            let word = values[cursor+i].lo & flag_mask(flags-i*32);
            inst.children.push(ComponentVal { ty: U32, bits: word, .. });
        }
        return ComponentVal { ty: ty, first: start, length: words, .. }, ComponentError {};
    }
    if direct_value(inst.bindings, ty) || discriminants(inst.bindings, ty) != 0 {
        // Core type checking has validated the joined signature. Recover
        // the selected case's bit pattern without numeric conversion.
        var raw = values[cursor];
        raw.kind = core_type(ty).kind;
        if raw.kind == wtype::ValKind.I32 { raw.lo &= 0xffffffff; }
        var arg, e = lift_scalar(inst.bindings, ty, raw);
        if e.kind != ComponentErrorKind.None { return ComponentVal {}, e; }
        if transfer_type(inst.bindings, ty) {
            let value, moved = pass_handle(inst, ty, arg.bits as! u32, false, options.scope);
            arg.bits = value as u64;
            return arg, moved;
        }
        if flags > 0 { arg.bits &= flag_mask(flags); }
        if discriminants(inst.bindings, ty) != 0 {
            let t = inst.bindings.types[ty-128];
            let j = if t.tag == 0x6b { (arg.bits as i64)-1 } else { arg.bits as i64 };
            if j >= 0 && inst.bindings.fields[t.first+j].ty != 0 {
                let child, err = lift_flat(inst, s, options, inst.bindings.fields[t.first+j].ty, values, cursor+1, depth-1);
                if err.kind != ComponentErrorKind.None { return ComponentVal {}, err; }
                return variant_value(inst, ty, arg.bits, child), ComponentError {};
            }
        }
        return arg, ComponentError {};
    }
    let t = inst.bindings.types[ty-128];
    let start = inst.children.len;
    inst.children.resize(start+t.end-t.first, ComponentVal {});
    var at = cursor;
    for i in t.first..t.end {
        let field = inst.bindings.fields[i].ty;
        let child, e = lift_flat(inst, s, options, field, values, at, depth-1);
        if e.kind != ComponentErrorKind.None { return ComponentVal {}, e; }
        inst.children[start+i-t.first] = child;
        at += abi_layout(inst.bindings, field).flat;
    }
    return ComponentVal { ty: ty, length: t.end-t.first, first: start, .. }, ComponentError {};
}

fn describe_core_types(out: u8[>..]&, types: const wtype::ValType[:]) {
    out.push('[');
    for i in types.len {
        if i > 0 { out.append(", "); }
        let k = types[i].kind;
        if k == wtype::ValKind.I32 { out.append("I32"); }
        else if k == wtype::ValKind.I64 { out.append("I64"); }
        else if k == wtype::ValKind.F32 { out.append("F32"); }
        else if k == wtype::ValKind.F64 { out.append("F64"); }
        else if k == wtype::ValKind.V128 { out.append("V128"); }
        else { out.append("Ref"); }
    }
    out.push(']');
}

fn check_signature(label: const u8[:], params: const wtype::ValType[:], results: const wtype::ValType[:],
    actual_params: const wtype::ValType[:], actual_results: const wtype::ValType[:]) -> ComponentError {
    fn same(a: const wtype::ValType[:], b: const wtype::ValType[:]) -> bool {
        if a.len != b.len { return false; }
        for i in a.len { if a[i].kind != b[i].kind { return false; } }
        return true;
    }
    if same(params, actual_params) && same(results, actual_results) { return ComponentError {}; }
    var msg: u8[>..] = [];
    msg.append(label);
    if label == "canonical realloc" {
        msg.append(" function must have signature (i32, i32, i32, i32) -> (i32)");
    } else {
        msg.append(" function signature mismatch: expected ");
        describe_core_types(msg, params);
        msg.append(" -> ");
        describe_core_types(msg, results);
    }
    msg.append(", got ");
    describe_core_types(msg, actual_params);
    msg.append(" -> ");
    describe_core_types(msg, actual_results);
    return component_error(ComponentErrorKind.Validation, msg);
}

// A lifted target can be a guest export or another component's lowered
// host import. Both must match before the instance becomes callable.
fn check_core_func(eng: const wrt::Engine&, s: const wrt::Store&, addr: i64, label: const u8[:],
    params: const wtype::ValType[:], results: const wtype::ValType[:]) -> ComponentError {
    if addr < 0 || addr >= s.funcs.len { return link_error("unknown core function"); }
    let f = s.funcs[addr];
    if f.is_host {
        return check_signature(label, params, results,
            s.host_val_types[f.host_params_start..f.host_params_start+f.host_params_len],
            s.host_val_types[f.host_results_start..f.host_results_start+f.host_results_len]);
    }
    let t = wrt::eng_subtype(eng, f.mod_id, f.type_idx);
    return check_signature(label, params, results, eng.pool.val_types[t.start1..t.start1+t.len1],
        eng.pool.val_types[t.start2..t.start2+t.len2]);
}

fn async_decl(eng: wrt::Engine&, s: wrt::Store&, inst: ComponentInstance&, v: CompState&,
    c: const Component&, it: CompItem, opts: CanonOptions) -> ComponentError {
    var params: wtype::ValType[>..] = [];
    var results: wtype::ValType[>..] = [];
    var target: i64 = 0;
    let op = it.tag;
    if op == 5 || op == 36 || op == 37 {
        // task.cancel and backpressure counters take no arguments.
    } else if op == 6 || op == 13 {
        params.push(wtype::vt_i32());
        if op == 6 { results.push(wtype::vt_i32()); }
    } else if op == 9 {
        if it.options-it.results == 1 { target = runtime_valtype(v, c.fields[it.results].value); }
        else if it.options > it.results { target = runtime_fields(inst.bindings, v, c, it.results, it.options, 0x72); }
        if abi_layout(inst.bindings, target).flat > 16 { params.push(wtype::vt_i32()); }
        else if target != 0 && !flat_params(inst.bindings, target, params, inst.limits.max_type_depth) {
            return canon_error("unsupported task.return type");
        }
    } else if op == 10 || op == 11 {
        target = it.index;
        if op == 10 { results.push(wtype::vt_i32()); }
        else { params.push(wtype::vt_i32()); }
    } else if op == 12 || op == 31 { results.push(wtype::vt_i32()); }
    else if op >= 28 && op <= 35 {
        params.push(wtype::vt_i32());
        if op != 30 && op != 34 { params.push(wtype::vt_i32()); }
        if op == 28 || op == 32 || op == 33 { results.push(wtype::vt_i32()); }
    } else if op >= 14 && op <= 27 {
        target = lookup(v, 3, it.index);
        if !channel_type(inst.bindings, target) { return canon_error("expected a stream or future type"); }
        let action = (op-14)%7;
        if action == 0 { results.push(wtype::vt_i64()); }
        else {
            params.push(wtype::vt_i32());
            if action <= 2 {
                params.push(wtype::vt_i32());
                if op < 21 { params.push(wtype::vt_i32()); }
            }
            if action < 5 { results.push(wtype::vt_i32()); }
        }
    } else { return canon_error("unsupported canonical builtin"); }
    let addr, err = wrt::store_create_host_func(eng, s, wrt::HOST_COMPONENT, s.funcs.len as u32, params, results);
    if !wtype::err_is_ok(err) { return runtime_error(err); }
    inst.adapters.push(Adapter { scope: inst.declaring_scope, op: op, inputs: params.len, address: addr, target: target, options: opts, .. });
    push_index(v, CORE_FUNC, addr as i64);
    return ComponentError {};
}

fn task_return(inst: ComponentInstance&, s: wrt::Store&, a: Adapter, base: i64) -> ComponentError {
    let i = inst.tasks.len-1;
    if i < 0 { return canon_error("canon task.return called with no active async task"); }
    if inst.tasks[i].returned { return canon_error("canon task.return called more than once for the active async task"); }
    if inst.tasks[i].expected != a.target { return canon_error("canon task.return result type does not match active async task signature"); }
    if a.target != 0 {
        let mark = inst.transfers.len;
        let depth = inst.limits.max_type_depth;
        if abi_layout(inst.bindings, a.target).flat > 16 {
            let value, err = lift_memory(inst, s, a.options, a.target, s.stack[base].lo, depth);
            finish_transfers(inst, mark, err.kind != ComponentErrorKind.None);
            if err.kind != ComponentErrorKind.None { return err; }
            inst.tasks[i].value = value;
        } else {
            let value, err = lift_flat(inst, s, a.options, a.target, s.stack, base, depth);
            finish_transfers(inst, mark, err.kind != ComponentErrorKind.None);
            if err.kind != ComponentErrorKind.None { return err; }
            inst.tasks[i].value = value;
        }
    }
    inst.tasks[i].returned = true;
    s.stack.resize(base, wtype::Value {});
    return ComponentError {};
}

// Validate the full guest buffer before checking either endpoint. Even
// a blocked read, a short write or a dropped peer must validate its range.
fn check_channel_buffer(s: const wrt::Store&, inst: const ComponentInstance&, a: Adapter,
    ptr: u64, count: i64) -> ComponentError {
    let stream = a.op < 21;
    let items = if stream { count } else { 1 };
    let operation = if a.op == 15 { "stream.read" } else { "stream.write" };
    if stream && count > inst.limits.max_list_elements {
        var msg: u8[..128] = "";
        format(msg, operation, " count ", count, " exceeds limit ", inst.limits.max_list_elements);
        return component_error(ComponentErrorKind.LimitExceeded, msg);
    }
    let ty = channel_element(inst, a.target);
    if ty == 0 { return ComponentError {}; }
    let layout = abi_layout(inst.bindings, ty);
    if items > 0 && layout.size > 4294967295/items {
        var msg: u8[..128] = "";
        format(msg, operation, " buffer byte length overflow");
        return canon_error(msg);
    }
    return check_range(s, a.options.memory, ptr, (layout.size*items) as u64, layout.alignment);
}

// Copy each accepted root before returning control to the writer. Publish
// the whole prefix together so a failed lift never wakes a waiting reader.
fn write_stream_items(s: const wrt::Store&, inst: ComponentInstance&, index: i64,
    options: CanonOptions, ptr: u64, count: i64) -> u32, ComponentError {
    let ch = inst.channels[index];
    if ch.reader == 0 { return CHANNEL_DROPPED, ComponentError {}; }
    if count == 0 { return 0, ComponentError {}; }
    let n, staged, plan = stream_write_plan(inst,index,count,true);
    if plan.kind != ComponentErrorKind.None { return 0,plan; }
    let elem = channel_element(inst,ch.ty);
    let stride = abi_layout(inst.bindings,elem).size;
    let items = inst.stream_items.len;
    let roots = inst.future_values.len;
    let data = inst.future_bytes.len;
    let base = inst.transfers.len;
    let children = inst.children.len;
    let bytes = inst.bytes.len;
    for i in n {
        let mark = inst.transfers.len;
        let v, lifted = lift_memory(inst,s,options,elem,ptr+((i*stride) as u64),inst.limits.max_type_depth);
        var err = lifted;
        // Each error context is a fresh host clone, owned by this
        // queue until consumed or discarded. Never retain a borrow.
        if err.kind == ComponentErrorKind.None {
            for j in mark..inst.transfers.len {
                let t = inst.transfers[j];
                if t.channel == index || (t.channel < 0 && !t.context && !t.owned) {
                    err = canon_error("invalid stream handle transfer");
                    break;
                }
            }
        }
        if err.kind == ComponentErrorKind.None {
            let saved, e = retain_payload(inst,v);
            err = e;
            if e.kind == ComponentErrorKind.None { inst.stream_items.push(StreamItem { channel: index, saved: saved }); }
        }
        inst.children.resize(children,ComponentVal {});
        inst.bytes.resize(bytes,0);
        if err.kind != ComponentErrorKind.None {
            finish_transfers(inst,base,true);
            inst.stream_items.resize(items,StreamItem { channel: 0, saved: SavedValue {} });
            inst.future_values.resize(roots,ComponentVal {});
            inst.future_bytes.resize(data,0);
            return 0,err;
        }
    }
    if staged { stage_moves(inst,index,base); }
    finish_transfers(inst,base,false);
    inst.buffered_items += n;
    if staged {
        inst.channels[index].staged = n;
        return CHANNEL_BLOCKED, ComponentError {};
    }
    inst.channels[index].length += n;
    notify_reader(inst,index);
    return (n as u32)<<4,ComponentError {};
}

recursive fn read_stream_items<H>(eng: wrt::Engine&, s: wrt::Store&, inst: ComponentInstance&,
    index: i64, options: CanonOptions, ptr: u64, count: i64) -> u32, ComponentError {
    let ch = inst.channels[index];
    if count == 0 { return 0, ComponentError {}; }
    let available = readable_bytes(ch);
    if available == 0 { return if ch.writer == 0 { CHANNEL_DROPPED } else { CHANNEL_BLOCKED }, ComponentError {}; }
    let n = if available < count { available } else { count };
    let stride = abi_layout(inst.bindings,channel_element(inst,ch.ty)).size;
    let children = inst.children.len;
    let bytes = inst.bytes.len;
    let mark = inst.transfers.len;
    var copied: i64 = 0;
    for i in inst.stream_items.len {
        let item = inst.stream_items[i];
        if item.channel != index { continue; }
        let v = restore_payload(inst,item.saved);
        let err = store_value(eng,s,inst,options,ptr+((copied*stride) as u64),v,inst.limits.max_type_depth,H);
        inst.children.resize(children,ComponentVal {});
        inst.bytes.resize(bytes,0);
        if err.kind != ComponentErrorKind.None {
            finish_transfers(inst,mark,true);
            return 0,err;
        }
        copied += 1;
        if copied == n { break; }
    }
    finish_transfers(inst,mark,copied != n);
    if copied != n { return 0,canon_error("missing stream payload"); }
    finish_stream_read(inst,index,n);
    return (n as u32)<<4,ComponentError {};
}

// A delayed read uses the original adapter's memory, encoding and
// realloc even when a different adapter polls its waitable.
recursive fn deliver_channel<H>(eng: wrt::Engine&, s: wrt::Store&, inst: ComponentInstance&,
    index: i64, options: CanonOptions, ptr: u64, count: i64) -> u32, ComponentError {
    let ch = inst.channels[index];
    if inst.bindings.types[ch.ty-128].tag == 0x66 {
        return read_stream_items(eng,s,inst,index,options,ptr,count,H);
    }
    if ch.consumed { return 0, canon_error("future already read"); }
    if !ch.ready { return if ch.writer == 0 { CHANNEL_DROPPED } else { CHANNEL_BLOCKED }, ComponentError {}; }
    let bytes = inst.bytes.len;
    let children = inst.children.len;
    let base = inst.transfers.len;
    let value = future_value(inst,index);
    var err = ComponentError {};
    if value.ty != 0 {
        err = store_value(eng,s,inst,options,ptr,value,inst.limits.max_type_depth,H);
    }
    finish_transfers(inst,base,err.kind != ComponentErrorKind.None);
    inst.children.resize(children,ComponentVal {});
    inst.bytes.resize(bytes,0);
    if err.kind != ComponentErrorKind.None { return 0,err; }
    consume_future(inst,index);
    return 0,ComponentError {};
}

recursive fn async_builtin<H>(eng: wrt::Engine&, s: wrt::Store&, inst: ComponentInstance&, a: Adapter) -> ComponentError {
    let base = s.stack.len-a.inputs;
    let op = a.op;
    if op == 5 {
        let i = inst.tasks.len-1;
        if i < 0 { return canon_error("canon task.cancel called with no active async task"); }
        if inst.tasks[i].returned { return canon_error("canon task.cancel called after task already returned or cancelled"); }
        inst.tasks[i].returned = true;
        inst.tasks[i].cancelled = true;
        return ComponentError {};
    }
    if op == 9 {
        let e = task_return(inst, s, a, base);
        // The guest may keep writing streams after publishing its result.
        if e.kind == ComponentErrorKind.None && inst.observe_return && inst.tasks.len == 1 {
            let event = ComponentHostCall { id: 0, returned: true, .. };
            var ignored = ComponentVal {};
            let values: ComponentVal[1] = [inst.tasks[0].value];
            return H(event, values, &ignored);
        }
        return e;
    }
    let handle: u32 = if a.inputs > 0 { s.stack[base].lo as! u32 } else { 0 };
    let ptr: u64 = if a.inputs > 1 { s.stack[base+1].lo & 0xffffffff } else { 0 };
    let count: i64 = if a.inputs > 2 { (s.stack[base+2].lo & 0xffffffff) as i64 } else { 0 };
    s.stack.resize(base, wtype::Value {});
    if op == 6 {
        let status, e = cancel_subtask(inst, a.scope, handle);
        if e.kind == ComponentErrorKind.None { s.stack.push(wtype::val_u32(status)); }
        return e;
    }
    if op == 13 { return drop_subtask(inst, a.scope, handle); }
    if op == 10 || op == 11 {
        let i = inst.tasks.len-1;
        if op == 10 {
            let value = if i < 0 { inst.sync_slots[a.target] } else { inst.tasks[i].slots[a.target] };
            s.stack.push(wtype::val_u32(value));
        } else if i < 0 { inst.sync_slots[a.target] = handle; }
        else { inst.tasks[i].slots[a.target] = handle; }
        return ComponentError {};
    }
    if op == 12 { s.stack.push(wtype::val_u32(0)); return ComponentError {}; }
    if op == 36 || op == 37 {
        if op == 36 {
            if inst.backpressure == 0xffffffff { return canon_error("backpressure counter overflow"); }
            inst.backpressure += 1;
        } else {
            if inst.backpressure == 0 { return canon_error("backpressure counter underflow"); }
            inst.backpressure -= 1;
        }
        return ComponentError {};
    }
    if op == 28 || op == 31 {
        let start = inst.bytes.len;
        if op == 28 {
            let _, e = lift_text(inst, s, a.options, handle as u64, ptr);
            if e.kind != ComponentErrorKind.None { inst.bytes.resize(start, 0); return e; }
        }
        let id, e = new_object(inst, a.scope, op == 31, inst.bytes[start..]);
        inst.bytes.resize(start, 0);
        if e.kind != ComponentErrorKind.None { return e; }
        s.stack.push(wtype::val_u32(id));
        return ComponentError {};
    }
    if op == 29 {
        let i = object_index(inst, a.scope, handle, false);
        if i < 0 { return component_error(ComponentErrorKind.Resource, "invalid error-context handle"); }
        let obj = inst.objects[i];
        let start = inst.bytes.len;
        inst.bytes.append(inst.debug_bytes[obj.start..obj.start+obj.length]);
        let text = ComponentVal { ty: STRING, bits: start as u64, length: obj.length, .. };
        let e = store_value(eng, s, inst, a.options, ptr, text, inst.limits.max_type_depth, H);
        inst.bytes.resize(start, 0);
        return e;
    }
    if op == 30 || op == 34 { return drop_object(inst, a.scope, handle, op == 34); }
    if op == 35 { return join_waitable(inst, a.scope, handle, ptr as u32); }
    if op == 32 || op == 33 {
        if object_index(inst, a.scope, handle, true) < 0 { return component_error(ComponentErrorKind.Resource, "invalid waitable-set handle"); }
        let target = WaitTarget { scope: a.scope, set: handle, memory: a.options.memory, ptr: ptr, count: count, .. };
        let code, e = poll_set_with(s, inst, target, op == 32) { store, instance, slot, target_read =>
            let _, error = deliver_channel(eng,store,instance,slot,target_read.options,target_read.ptr,target_read.count,H);
            error
        };
        if e.kind != ComponentErrorKind.None { return e; }
        s.stack.push(wtype::val_u32(code));
        return ComponentError {};
    }
    let action = (op-14)%7;
    if action == 0 {
        let index, e = new_channel(inst, a.target, a.scope);
        if e.kind != ComponentErrorKind.None { return e; }
        let ch = inst.channels[index];
        s.stack.push(wtype::val_u64((ch.reader as u64) | ((ch.writer as u64)<<32)));
        return ComponentError {};
    }
    if action == 1 || action == 2 {
        let range = check_channel_buffer(s, inst, a, ptr, count);
        if range.kind != ComponentErrorKind.None { return range; }
    }
    let read = action%2 == 1;
    let index = find_channel(inst, a.target, handle, read, a.scope);
    if index < 0 { return component_error(ComponentErrorKind.Resource, "invalid stream or future handle"); }
    if action >= 5 {
        if op < 21 {
            if read && stream_width(inst,index) == 0 {
                return close_item_reader(eng,s,inst,index,H);
            }
            return close_stream(inst, index, read, H);
        }
        let ch = inst.channels[index];
        if read && ch.read.pending && !ch.delivered { return component_error(ComponentErrorKind.Resource, "cannot drop future readable handle while a read is pending"); }
        if !read && ch.rendezvous { return component_error(ComponentErrorKind.Resource, "cannot drop future writable handle while a write is pending"); }
        if read { return close_future_reader(eng,s,inst,index,H); }
        close_endpoint(inst, index, false);
        if !read && inst.channels[index].host != 0 && inst.channels[index].host_reads && inst.channels[index].reader != 0 {
            return pump_stream(inst, index, 0, H);
        }
        return ComponentError {};
    }
    if action > 2 {
        let status, e = cancel_channel_with(s, inst, index, read) { store, instance, slot, target_read =>
            let _, error = deliver_channel(eng,store,instance,slot,target_read.options,target_read.ptr,target_read.count,H);
            error
        };
        if e.kind == ComponentErrorKind.None { s.stack.push(wtype::val_u32(status)); }
        return e;
    }
    if read && inst.channels[index].read.pending { return canon_error("read already pending"); }
    if op == 15 && stream_width(inst, index) == 0 && inst.channels[index].host != 0 {
        let elem = channel_element(inst, a.target);
        let layout = abi_layout(inst.bindings, elem);
        var n: i64 = 0;
        while n < count && n < 1024 && inst.channels[index].writer != 0 {
            let at = ptr+((layout.size*n) as u64);
            let range = check_range(s, a.options.memory, at, layout.size as u64, layout.alignment);
            if range.kind != ComponentErrorKind.None { return range; }
            let bytes = inst.bytes.len;
            let children = inst.children.len;
            let item, fetched = pull_item(inst, index, n == 0, H);
            var err = fetched;
            if err.kind == ComponentErrorKind.None && item.ty != 0 {
                let mark = inst.transfers.len;
                err = store_value(eng, s, inst, a.options, at, item, inst.limits.max_type_depth, H);
                finish_transfers(inst, mark, err.kind != ComponentErrorKind.None);
                if err.kind != ComponentErrorKind.None {
                    discard_result(eng, s, inst, item, inst.limits.max_type_depth, H);
                }
            }
            inst.bytes.resize(bytes, 0);
            inst.children.resize(children, ComponentVal {});
            if err.kind != ComponentErrorKind.None { return err; }
            if item.ty == 0 { break; }
            n += 1;
        }
        let status = if n == 0 && inst.channels[index].writer == 0 { CHANNEL_DROPPED } else { (n as u32)<<4 };
        s.stack.push(wtype::val_u32(status));
        return ComponentError {};
    }
    if op == 16 && stream_width(inst,index) == 0 && inst.channels[index].host == 0 {
        let status, e = write_stream_items(s,inst,index,a.options,ptr,count);
        if e.kind == ComponentErrorKind.None { s.stack.push(wtype::val_u32(status)); }
        return e;
    }
    if op < 21 && (!read || stream_width(inst,index) != 0) {
        let status, e = transfer_stream(s, inst, index, read, a.options.memory, ptr, count, H);
        if e.kind != ComponentErrorKind.None { return e; }
        if read && status == CHANNEL_BLOCKED {
            inst.channels[index].read = WaitTarget { options: a.options, pending: true, set: inst.channels[index].read.set, memory: a.options.memory, ptr: ptr, count: count };
        }
        s.stack.push(wtype::val_u32(status));
    } else if read {
        let status, e = deliver_channel(eng,s,inst,index,a.options,ptr,count,H);
        if e.kind != ComponentErrorKind.None { return e; }
        if status == CHANNEL_BLOCKED {
            inst.channels[index].read = WaitTarget { options: a.options, pending: true, set: inst.channels[index].read.set, memory: a.options.memory, ptr: ptr, count: count, .. };
        }
        s.stack.push(wtype::val_u32(status));
    } else {
        // A dropped reader never takes ownership of the guest payload.
        let ch = inst.channels[index];
        if ch.reader == 0 { s.stack.push(wtype::val_u32(CHANNEL_DROPPED)); return ComponentError {}; }
        if ch.ready || ch.consumed { return component_error(ComponentErrorKind.Resource, "future writable end has already been written"); }
        let ty = channel_element(inst, a.target);
        var value = ComponentVal {};
        let transfer = inst.transfers.len;
        let children = inst.children.len;
        let bytes = inst.bytes.len;
        if ty != 0 {
            let val, e = lift_memory(inst, s, a.options, ty, ptr, inst.limits.max_type_depth);
            if e.kind != ComponentErrorKind.None {
                finish_transfers(inst, transfer, true);
                inst.children.resize(children, ComponentVal {});
                inst.bytes.resize(bytes, 0);
                return e;
            }
            value = val;
        }
        let status, e = resolve_future(inst, index, value);
        finish_transfers(inst, transfer, e.kind != ComponentErrorKind.None || status != 0);
        inst.children.resize(children, ComponentVal {});
        inst.bytes.resize(bytes, 0);
        if e.kind != ComponentErrorKind.None { return e; }
        if status == CHANNEL_BLOCKED { return component_error(ComponentErrorKind.LimitExceeded, "async buffered item limit exceeded"); }
        s.stack.push(wtype::val_u32(status));
        if status == 0 && inst.channels[index].host != 0 && inst.channels[index].host_reads {
            return pump_stream(inst, index, 1, H);
        }
    }
    return ComponentError {};
}

fn canonical_decl(eng: wrt::Engine&, s: wrt::Store&, inst: ComponentInstance&, v: CompState&, c: const Component&, it: CompItem) -> ComponentError {
    let l = &inst.bindings;
    if it.tag >= 2 && it.tag <= 4 {
        let type_id = lookup(v, 3, it.index);
        if type_id < 128 || l.types[type_id-128].tag != 0x3f { return link_error("expected a resource type"); }
        let resource = l.types[type_id-128].resource;
        if it.tag != 3 && !locally_defined(inst.resources, resource) {
            return link_error("resource.new and resource.rep require a local resource");
        }
        let one: wtype::ValType[1] = [wtype::vt_i32()];
        let n: i64 = if it.tag == 3 { 0 } else { 1 };
        let addr, err = wrt::store_create_host_func(eng, s, wrt::HOST_COMPONENT, s.funcs.len as u32, one, one[..n]);
        if !wtype::err_is_ok(err) { return runtime_error(err); }
        inst.adapters.push(Adapter { op: it.tag, address: addr, target: resource as i64, options: CanonOptions {} });
        push_index(v, CORE_FUNC, addr as i64);
        return ComponentError {};
    }
    var opts = check_options(c, v, it);
    opts.scope = inst.declaring_scope;
    if rejected(v) { return runtime_error(v.err); }
    if it.tag == 32 || it.tag == 33 { opts.memory = it.index; }
    if opts.callback >= 0 {
        opts.callback = lookup(v, CORE_FUNC, opts.callback);
        let three: wtype::ValType[3] = [wtype::vt_i32(); 3];
        let e = check_core_func(eng, s, opts.callback, "canonical callback", three, three[..1]);
        if e.kind != ComponentErrorKind.None { return e; }
    }
    if opts.memory >= 0 {
        opts.memory = lookup(v, CORE_MEMORY, opts.memory);
        if s.mems[opts.memory].ty.index_type == wtype::IndexType.I64 {
            return component_error(ComponentErrorKind.Validation, "Canonical ABI requires 32-bit linear memory");
        }
    }
    if opts.realloc >= 0 {
        opts.realloc = lookup(v, CORE_FUNC, opts.realloc);
        let four: wtype::ValType[4] = [wtype::vt_i32(); 4];
        let e = check_core_func(eng, s, opts.realloc, "canonical realloc", four, four[..1]);
        if e.kind != ComponentErrorKind.None { return e; }
    }
    if it.tag > 4 { return async_decl(eng, s, inst, v, c, it, opts); }
    let lift = it.tag == 0;
    let target = lookup(v, if lift { CORE_FUNC } else { 1 }, it.index);
    let signature = if lift { lookup(v, 3, it.aux) } else { l.funcs[target].signature };
    if signature < 128 { return link_error("invalid canonical signature"); }
    let sig = l.types[signature-128];
    if sig.tag != 0x40 && sig.tag != 0x43 { return link_error("invalid canonical signature"); }
    let async_lower = opts.asynchronous && !lift;
    let spill = abi_layout(l, signature).flat > (if async_lower { 4 } else { 16 });
    var params: wtype::ValType[>..] = [];
    var results: wtype::ValType[>..] = [];
    if spill { params.push(wtype::vt_i32()); }
    else {
        for i in sig.first..sig.end {
            let p = l.fields[i].ty;
            if !flat_params(l, p, params, inst.limits.max_type_depth) { return canon_error("unsupported canonical parameter type"); }
        }
    }
    let indirect = abi_layout(l, sig.result).flat > (if async_lower { 0 } else { 1 });
    if async_lower {
        if indirect { params.push(wtype::vt_i32()); }
        results.push(wtype::vt_i32());
    } else if opts.asynchronous {
        // An async lift delivers its result via task.return.
        if opts.callback >= 0 { results.push(wtype::vt_i32()); }
    } else if indirect {
        if lift { results.push(wtype::vt_i32()); }
        else { params.push(wtype::vt_i32()); }
    }
    else if sig.result != 0 {
        if !flat_params(l, sig.result, results, inst.limits.max_type_depth) || results.len != 1 {
            return canon_error("unsupported canonical result type");
        }
    }
    if lift {
        let e = check_core_func(eng, s, target, "canon lift core", params, results);
        if e.kind != ComponentErrorKind.None { return e; }
        if opts.post_return >= 0 {
            opts.post_return = lookup(v, CORE_FUNC, opts.post_return);
            let unit: wtype::ValType[0] = [];
            let post = check_core_func(eng, s, opts.post_return, "canonical post-return", results, unit);
            if post.kind != ComponentErrorKind.None { return post; }
        }
        push_index(v, 1, l.funcs.len);
        l.funcs.push(ComponentFunc { scope: inst.declaring_scope, signature: signature, host: false, address: target as u32, options: opts });
        return ComponentError {};
    }
    let addr, err = wrt::store_create_host_func(eng, s, wrt::HOST_COMPONENT, s.funcs.len as u32, params, results);
    if !wtype::err_is_ok(err) { return runtime_error(err); }
    let kind = if results.len == 1 { results[0].kind } else { wtype::ValKind.I32 };
    inst.adapters.push(Adapter { target: target, address: addr, inputs: params.len,
        indirect_result: indirect, result_kind: kind, options: opts, .. });
    push_index(v, CORE_FUNC, addr as i64);
    return ComponentError {};
}

fn core_failure(inst: ComponentInstance&, outcome: wrt::RunOutcome) -> ComponentError {
    if inst.error.kind != ComponentErrorKind.None { return inst.error; }
    if outcome.kind == wrt::OutcomeKind.Error { return runtime_error(outcome.err); }
    if outcome.kind == wrt::OutcomeKind.Exception { return canon_error("uncaught WebAssembly exception"); }
    if outcome.kind == wrt::OutcomeKind.Suspended { return canon_error("component call suspended on unhandled tag"); }
    return ComponentError {};
}

// Share the core interpreter specialization across normal calls, post-return,
// guest destructors and realloc. Each distinct closure would otherwise
// generate another copy of the interpreter for each host callback.
recursive fn call_core<H>(eng: wrt::Engine&, s: wrt::Store&, inst: ComponentInstance&, address: u32,
    args: const wtype::Value[:]) -> wrt::RunOutcome {
    return wrt::invoke_func_with_host(eng, s, address, args) { kind, addr =>
        dispatch_component(eng, s, inst, kind, addr, H)
    };
}

// A polled native lift owns the idle Store until the root call returns.
// Save the active stack at a pending import. A failed or cancelled poll
// re-enters through the same trap path as a synchronous callback error.
recursive fn poll_native_core<H>(eng: wrt::Engine&, s: wrt::Store&, inst: ComponentInstance&,
    address: u32, args: const wtype::Value[:], failure: wtype::Error) -> wrt::RunOutcome {
    var poll = inst.native_poll;
    let parent = if inst.parents.len == 0 { ParkedLift {} } else { inst.parents[inst.parents.len-1] };
    if !poll.waiting {
        let valid = wrt::invocation_check(eng,s,address);
        if valid.kind == wrt::OutcomeKind.Error { return valid; }
        if inst.native_depth != inst.parents.len || s.stack.len != parent.stack {
            return wrt::host_error("native Store is active");
        }
        let target = s.funcs[address].host_id;
        if target >= inst.native_funcs.len || inst.native_busy[inst.native_funcs[target].index] {
            return wrt::host_error("native component is already active");
        }
    }
    let id = s.funcs[address].host_id;
    fn host(k: u32, target: u32) -> wtype::Error {
        return dispatch_component(eng,s,inst,k,target,H);
    }
    var err = wtype::err_ok();
    if poll.waiting {
        let empty: u8[0] = [];
        err = drive_native_export(s,inst,id,parent.stack,parent.active,empty,poll,failure,host);
    } else {
        poll.enabled = true;
        poll.address = address;
        poll.fuel_interval = s.async_fuel_interval;
        for v in args { s.stack.push(v); }
        err = start_native_export(s,inst,id,poll,host);
    }
    if poll.waiting {
        inst.native_poll = poll;
        // A fuel yield is runnable on the next executor turn. Leave
        // pending imports' own deadlines untouched.
        if poll.pending_debit != 0 { inst.wake_ns = 0; }
        return wrt::RunOutcome { kind: wrt::OutcomeKind.Paused, .. };
    }
    inst.native_poll = wwasi::NativePoll {};
    if !wtype::err_is_ok(err) {
        s.stack.resize(parent.stack,wtype::Value {});
        return wrt::stack_result(err);
    }
    let start = s.last_results.len;
    for v in s.stack[parent.stack..] { s.last_results.push(v); }
    s.stack.resize(parent.stack,wtype::Value {});
    return wrt::RunOutcome { kind: wrt::OutcomeKind.Returned, results_start: start, results_len: s.last_results.len-start, .. };
}

// Populate joined kinds and zero padding before lowering the selected cases.
fn init_flat(l: const ComponentLinker&, sig: RuntimeType, raw: wtype::Value[:], depth: i64) -> ComponentError {
    var types: wtype::ValType[>..] = [];
    for i in sig.first..sig.end {
        if !flat_params(l, l.fields[i].ty, types, depth) { return canon_error("unsupported canonical parameter type"); }
    }
    if types.len != raw.len { return canon_error("unexpected canonical parameter count"); }
    for i in types.len { raw[i] = wtype::Value { kind: types[i].kind, .. }; }
    return ComponentError {};
}

recursive fn lower_flat<H>(eng: wrt::Engine&, s: wrt::Store&, inst: ComponentInstance&, options: CanonOptions,
    ty: i64, value: ComponentVal, raw: wtype::Value[:], depth: i64) -> ComponentError {
    if depth <= 0 { return canon_error("parameter nesting limit exceeded"); }
    if !argument_matches(inst.bindings, ty, value.ty) { return canon_error("component argument type mismatch"); }
    if ty == STRING || list_element(inst.bindings, ty) != 0 {
        let ptr, len, e = lower_list(eng, s, inst, options, value, depth, H);
        raw[0].lo = ptr;
        raw[1].lo = len;
        return e;
    }
    let count = discriminants(inst.bindings, ty);
    if count > 0 {
        if value.bits >= (count as u64) { return canon_error("invalid variant discriminant"); }
        raw[0].lo = value.bits;
        let t = inst.bindings.types[ty-128];
        let index = if t.tag == 0x6b { (value.bits as i64)-1 } else { value.bits as i64 };
        if index < 0 || inst.bindings.fields[t.first+index].ty == 0 {
            if value.first >= 0 { return canon_error("unexpected variant payload"); }
            return ComponentError {};
        }
        if value.first < 0 || value.first >= inst.children.len { return canon_error("missing variant payload"); }
        let child = inst.children[value.first];
        return lower_flat(eng, s, inst, options, inst.bindings.fields[t.first+index].ty, child, raw[1..], depth-1, H);
    }
    if transfer_type(inst.bindings, ty) {
        let handle, e = pass_handle(inst, ty, value.bits as! u32, true, options.scope);
        raw[0].lo = handle;
        return e;
    }
    let flags = flag_count(inst.bindings, ty);
    if flags > 0 {
        for i in (flags+31)/32 {
            let word, e = flag_word(inst, value, flags, i);
            if e.kind != ComponentErrorKind.None { return e; }
            raw[i].lo = word;
        }
        return ComponentError {};
    }
    if direct_value(inst.bindings, ty) {
        if ty == CHAR && !valid_char(value.bits) { return canon_error("invalid Unicode scalar value"); }
        raw[0].lo = lower_scalar(value).lo;
        return ComponentError {};
    }
    let t = inst.bindings.types[ty-128];
    if value.length != t.end-t.first || value.first < 0 || value.first > inst.children.len-value.length {
        return canon_error("invalid record or tuple");
    }
    var cursor: i64 = 0;
    for i in value.length {
        let field = inst.bindings.fields[t.first+i].ty;
        let v = inst.children[value.first+i];
        let e = lower_flat(eng, s, inst, options, field, v, raw[cursor..], depth-1, H);
        if e.kind != ComponentErrorKind.None { return e; }
        cursor += abi_layout(inst.bindings, field).flat;
    }
    return ComponentError {};
}

recursive fn lower_params<H>(eng: wrt::Engine&, s: wrt::Store&, inst: ComponentInstance&, f: ComponentFunc,
    first: i64, raw: wtype::Value[:]) -> ComponentError {
    let sig = inst.bindings.types[f.signature-128];
    let layout = abi_layout(inst.bindings, f.signature);
    let depth = inst.limits.max_type_depth;
    var offset: i64 = 0;
    if layout.flat > 16 {
        let ptr, err = allocate_guest(eng, s, inst, f.options, layout.alignment, layout.size, H);
        if err.kind != ComponentErrorKind.None { return err; }
        raw[0] = wtype::val_u32(ptr);
        for i in sig.end-sig.first {
            let ty = inst.bindings.fields[sig.first+i].ty;
            let item = abi_layout(inst.bindings, ty);
            offset = align_to(offset, item.alignment);
            var v = inst.arguments[first+i];
            v.ty = ty;
            let e = store_value(eng, s, inst, f.options, (ptr as u64)+(offset as u64), v, depth, H);
            if e.kind != ComponentErrorKind.None { return e; }
            offset += item.size;
        }
    } else {
        let err = init_flat(inst.bindings, sig, raw, depth);
        if err.kind != ComponentErrorKind.None { return err; }
        for i in sig.end-sig.first {
            let ty = inst.bindings.fields[sig.first+i].ty;
            let e = lower_flat(eng, s, inst, f.options, ty, inst.arguments[first+i], raw[offset..], depth, H);
            if e.kind != ComponentErrorKind.None { return e; }
            offset += abi_layout(inst.bindings, ty).flat;
        }
    }
    return ComponentError {};
}

// A callback returning WAIT or YIELD has finished its core invocation.
// Only the task and its callback status survive. In contrast, a blocked
// import inside that invocation resumes the saved core frames first.
recursive fn drive_callback<H>(eng: wrt::Engine&, s: wrt::Store&, inst: ComponentInstance&,
    previous: wrt::RunOutcome) -> wrt::RunOutcome {
    let i = inst.tasks.len-1;
    let task = inst.tasks[i];
    var status = task.callback_status;
    var resuming = status != 0;
    inst.tasks[i].callback_status = 0;
    var out = previous;
    var failure = ComponentError {};
    let cooperative = inst.cooperative && inst.call_depth == 1;
    loop {
        if !resuming {
            if out.kind != wrt::OutcomeKind.Returned { return out; }
            if out.results_len != 1 { failure = canon_error("expected callback status"); break; }
            status = wtype::val_as_u32(s.last_results[out.results_start]);
            if (status & 15) == 0 { return out; }
            inst.tasks[i].callback_steps += 1;
            if inst.tasks[i].callback_steps > 65536 {
                failure = component_error(ComponentErrorKind.LimitExceeded, "async callback loop exceeded step limit");
                break;
            }
        }
        let code = status & 15;
        var event = WaitEvent {};
        var pending = false;
        if code == 2 {
            let set = status >> 4;
            if object_index(inst, task.scope, set, true) < 0 { failure = canon_error("invalid waitable-set handle"); break; }
            let ev, e = next_event_with(s, inst, set, true, task.scope) { store, instance, slot, target_read =>
                let _, error = deliver_channel(eng,store,instance,slot,target_read.options,target_read.ptr,target_read.count,H);
                error
            };
            if e.kind != ComponentErrorKind.None { failure = e; break; }
            event = ev;
            pending = ev.code == 0;
        } else if code == 1 {
            pending = cooperative && !resuming;
        } else {
            var msg: u8[..80] = "";
            format(msg, "unknown async callback status code ", code);
            failure = canon_error(msg);
            break;
        }
        if pending {
            if !cooperative { failure = canon_error("async callback WAIT blocked with no ready events"); break; }
            inst.tasks[i].callback_status = status;
            inst.wake_ns = 0;
            return wrt::RunOutcome { kind: wrt::OutcomeKind.Paused, .. };
        }
        resuming = false;
        let values: wtype::Value[3] = [wtype::val_u32(event.code), wtype::val_u32(event.handle), wtype::val_u32(event.payload)];
        let addr = task.callback as u32;
        if cooperative && s.funcs[addr].host_kind == wrt::HOST_NATIVE {
            out = poll_native_core(eng, s, inst, addr, values, wtype::err_ok(), H);
        } else {
            out = call_core(eng, s, inst, addr, values, H);
        }
    }
    return wrt::RunOutcome { kind: wrt::OutcomeKind.Error, err: adapter_failure(inst, failure), .. };
}

fn finish_task(inst: ComponentInstance&, out: wrt::RunOutcome, result: ComponentVal&) -> ComponentError {
    if out.kind == wrt::OutcomeKind.Paused && inst.cooperative && inst.wake_ns >= 0 {
        inst.parked = true;
        return ComponentError {};
    }
    let task = inst.tasks.pop();
    finish_transfers(inst, task.mark, false);
    inst.wake_ns = -1;
    inst.parked = false;
    if out.kind != wrt::OutcomeKind.Returned { return core_failure(inst, out); }
    if !task.returned { return canon_error("async lifted function exited without calling task.return or task.cancel"); }
    if task.cancelled { return canon_error("async lifted task was cancelled via task.cancel"); }
    result = task.value;
    return ComponentError {};
}

fn host_result_error(inst: const ComponentInstance&, sig: RuntimeType, actual: i64) -> ComponentError {
    if inst.call_depth > 0 && sig.tag == 0x43 {
        let raw = inst.native_modules.len == 0;
        if actual == 0 && sig.result != 0 {
            return canon_error(if raw { "non-void async lowered component function returned no value" }
                else { "non-void component function returned no value" });
        }
        if actual != 0 && sig.result == 0 {
            return canon_error(if raw { "void async lowered component function returned a value" }
                else { "void component function returned a value" });
        }
    }
    return canon_error("component result type mismatch");
}

recursive fn invoke_component<H>(eng: wrt::Engine&, s: wrt::Store&, inst: ComponentInstance&, id: i64,
    args: const ComponentVal[:], result: ComponentVal&) -> ComponentError {
    if s.store_id != inst.store_id || s.engine_id != eng.engine_id { return link_error("component belongs to another Store"); }
    if inst.parked { return canon_error("component instance has a parked call"); }
    if id < 0 || id >= inst.bindings.funcs.len { return link_error("unknown component function"); }
    let f = inst.bindings.funcs[id];
    let sig = inst.bindings.types[f.signature-128];
    if args.len != sig.end-sig.first {
        var msg: u8[..128] = "";
        format(msg, "argument count mismatch: expected ", sig.end-sig.first, ", got ", args.len);
        return canon_error(msg);
    }
    var scalar_args = args.len <= 16 && inst.limits.max_type_depth > 0;
    for i in args.len {
        if !argument_matches(inst.bindings, inst.bindings.fields[sig.first+i].ty, args[i].ty) { return canon_error("component argument type mismatch"); }
        if args[i].ty < CHAR || args[i].ty > BOOL { scalar_args = false; }
        if args[i].ty == CHAR && !valid_char(args[i].bits) { return canon_error("invalid Unicode scalar value"); }
    }
    result = ComponentVal {};
    if f.host {
        let polling = inst.cooperative && inst.call_depth == 0 && sig.tag == 0x43;
        let event = ComponentHostCall { id: f.address, poll: if polling { inst.host_poll } else { -1 },
            token: if polling { inst.host_token } else { 0 }, .. };
        let e = H(event, args, &result);
        if e.kind != ComponentErrorKind.None { return e; }
        if result.pending && polling { return ComponentError {}; }
        if result.pending || result.ty != sig.result { return host_result_error(inst, sig, result.ty); }
        return ComponentError {};
    }
    if f.options.asynchronous && inst.tasks.len >= 256 {
        return component_error(ComponentErrorKind.LimitExceeded, "async task nesting depth limit 256 exceeded");
    }
    if inst.parents.len+inst.call_depth >= s.limits.max_call_depth { return canon_error("component call stack exhausted"); }
    var raw: wtype::Value[16] = [wtype::Value {}; 16];
    let base = inst.transfers.len;
    let width = abi_layout(inst.bindings, f.signature).flat;
    let n: i64 = if width > 16 { 1 } else { width };
    if scalar_args && width == args.len {
        // Already checked above. Primitive arguments each occupy one core
        // slot and cannot allocate guest storage or transfer resources.
        for i in args.len { raw[i] = lower_scalar(args[i]); }
    } else {
        // Guest allocation may invoke core code. Keep only offsets into the
        // instance arena across calls so nested frames cannot invalidate slices.
        let first = inst.arguments.len;
        for arg in args { inst.arguments.push(arg); }
        let lowered = lower_params(eng, s, inst, f, first, raw[..n], H);
        inst.arguments.resize(first, ComponentVal {});
        if lowered.kind != ComponentErrorKind.None { finish_transfers(inst, base, true); return lowered; }
    }
    if f.options.asynchronous { inst.tasks.push(TaskFrame { mark: base, expected: sig.result,
        callback: f.options.callback, scope: f.scope, .. }); }
    inst.call_depth += 1;
    var out = if inst.cooperative && inst.call_depth == 1 && (inst.sync_lift == id || f.options.asynchronous) &&
        s.funcs[f.address].host_kind == wrt::HOST_NATIVE {
        poll_native_core(eng,s,inst,f.address,raw[..n],wtype::err_ok(),H)
    } else { call_core(eng, s, inst, f.address, raw[..n], H) };
    if f.options.callback >= 0 { out = drive_callback(eng, s, inst, out, H); }
    inst.call_depth -= 1;
    if f.options.asynchronous { return finish_task(inst, out, result); }
    if inst.sync_lift == id && inst.call_depth == 0 && out.kind == wrt::OutcomeKind.Paused &&
        (inst.lower.adapter >= 0 || inst.native_poll.pending_debit != 0) {
        inst.sync_mark = base;
        inst.parked = true;
        return ComponentError {};
    }
    return finish_sync(eng,s,inst,id,base,out,result,H);
}

recursive fn finish_sync<H>(eng: wrt::Engine&, s: wrt::Store&, inst: ComponentInstance&, id: i64,
    base: i64, out: wrt::RunOutcome, result: ComponentVal&) -> ComponentError {
    let f = inst.bindings.funcs[id];
    let sig = inst.bindings.types[f.signature-128];
    var raw: wtype::Value[1] = [wtype::Value {}];
    finish_transfers(inst, base, false);
    if out.kind != wrt::OutcomeKind.Returned { return core_failure(inst, out); }
    let count: i64 = if sig.result == 0 { 0 } else { 1 };
    if out.results_len != count { return canon_error("unexpected core result count"); }
    if count > 0 {
        raw[0] = s.last_results[out.results_start];
        let bytes = inst.bytes.len;
        let children = inst.children.len;
        var error = ComponentError {};
        if abi_layout(inst.bindings, sig.result).flat > 1 {
            if raw[0].kind != wtype::ValKind.I32 { return canon_error("expected indirect result pointer"); }
            let val, e = lift_memory(inst, s, f.options, sig.result, raw[0].lo, inst.limits.max_type_depth);
            result = val;
            error = e;
        } else {
            let val, e = lift_flat(inst, s, f.options, sig.result, raw, 0, inst.limits.max_type_depth);
            result = val;
            error = e;
        }
        finish_transfers(inst, base, error.kind != ComponentErrorKind.None);
        if error.kind != ComponentErrorKind.None {
            inst.bytes.resize(bytes, 0);
            inst.children.resize(children, ComponentVal {});
            return error;
        }
    }
    if f.options.post_return >= 0 {
        let previous = inst.may_leave;
        inst.may_leave = false;
        let post = call_core(eng, s, inst, f.options.post_return as u32, raw[..count], H);
        inst.may_leave = previous;
        let error = core_failure(inst, post);
        if error.kind != ComponentErrorKind.None {
            discard_result(eng, s, inst, result, inst.limits.max_type_depth, H);
            result = ComponentVal {};
        }
        return error;
    }
    return ComponentError {};
}

recursive fn run_destructor<H>(eng: wrt::Engine&, s: wrt::Store&, inst: ComponentInstance&, pending: PendingDtor) -> ComponentError {
    let cb = pending.callback;
    if cb.kind == DestructorKind.None { return ComponentError {}; }
    if cb.kind != DestructorKind.Guest { return take_destructor(pending, H); }
    if cb.store_id != s.store_id { return resource_error("resource destructor belongs to another Store"); }
    let args: wtype::Value[1] = [wtype::val_u32(pending.rep)];
    let out = call_core(eng, s, inst, cb.id, args, H);
    return core_failure(inst, out);
}

fn drop_resource<H>(eng: wrt::Engine&, s: wrt::Store&, inst: ComponentInstance&, handle: ResourceHandle) -> ComponentError {
    if inst.store_id != s.store_id { return link_error("component belongs to another Store"); }
    let pending, err = drop_handle(inst.resources, handle.type_id, handle.table_id);
    if err.kind != ComponentErrorKind.None { return err; }
    return run_destructor(eng, s, inst, pending, H);
}

// A readable future nested in a discarded result can itself own a
// delivered payload. Detach it before running any guest destructors.
recursive fn close_future_reader<H>(eng: wrt::Engine&, s: wrt::Store&, inst: ComponentInstance&, index: i64) -> ComponentError {
    let ch = inst.channels[index];
    if !ch.ready || ch.rendezvous {
        close_endpoint(inst,index,true);
        return ComponentError {};
    }
    inst.channels[index].read = WaitTarget {};
    let bytes = inst.bytes.len;
    let mark = inst.children.len;
    let value, e = take_future(inst,index);
    if e.kind != ComponentErrorKind.None { return e; }
    close_endpoint(inst,index,true);
    discard_result(eng,s,inst,value,inst.limits.max_type_depth,H);
    inst.bytes.resize(bytes,0);
    inst.children.resize(mark,ComponentVal {});
    return ComponentError {};
}

// Detach committed leaves before invoking destructors. A callback can
// reuse the channel slot or compact the payload arena. Blocked writes
// still belong to their writer and close_endpoint rolls those back.
recursive fn close_item_reader<H>(eng: wrt::Engine&, s: wrt::Store&, inst: ComponentInstance&, index: i64) -> ComponentError {
    let mark = inst.children.len;
    var left = inst.channels[index].length;
    for item in inst.stream_items {
        if left == 0 { break; }
        if item.channel != index { continue; }
        for j in item.saved.first..item.saved.first+item.saved.count {
            let v = inst.future_values[j];
            if handle_kind(inst.bindings,v.ty) == 0x69 || channel_type(inst.bindings,v.ty) { inst.children.push(v); }
        }
        left -= 1;
    }
    let end = inst.children.len;
    let err = close_stream(inst,index,true,H);
    if err.kind == ComponentErrorKind.None {
        for j in mark..end {
            let v = inst.children[j];
            discard_result(eng,s,inst,v,inst.limits.max_type_depth,H);
        }
    }
    inst.children.resize(mark,ComponentVal {});
    return err;
}

// A returned value belongs to the adapter until delivery succeeds. On
// failure, first roll back partial transfers, then drop the restored owners.
// Destructors can re-enter the guest, so retain indices instead of slices.
recursive fn discard_result<H>(eng: wrt::Engine&, s: wrt::Store&, inst: ComponentInstance&,
    value: ComponentVal, depth: i64) {
    if depth <= 0 || value.ty < 128 || value.ty-128 >= inst.bindings.types.len { return; }
    let ty = inst.bindings.types[value.ty-128];
    if channel_type(inst.bindings, value.ty) {
        let i = find_channel(inst, value.ty, value.bits as! u32, true);
        if i >= 0 {
            if ty.tag == 0x65 {
                let _ = close_future_reader(eng,s,inst,i,H);
                return;
            }
            if ty.tag == 0x66 && stream_width(inst,i) == 0 {
                let _ = close_item_reader(eng,s,inst,i,H);
                return;
            }
            if ty.tag == 0x66 && inst.channels[i].drop_hook != 0 {
                let _ = drop_stream_reader(inst, i, H);
                return;
            }
            close_endpoint(inst, i, true);
            if ty.tag == 0x66 && inst.channels[i].host != 0 { let _ = pump_stream(inst, i, 0, H); }
        }
        return;
    }
    if ty.tag == 0x69 {
        let pending, err = drop_handle(inst.resources, ty.resource, value.bits as! u32);
        if err.kind == ComponentErrorKind.None {
            let _ = run_destructor(eng, s, inst, pending, H);
        }
        return;
    }
    if value.first < 0 { return; }
    let count = if discriminants(inst.bindings, value.ty) > 0 { 1 } else { value.length };
    if count <= 0 || count > inst.children.len || value.first > inst.children.len-count { return; }
    for i in count {
        let item = inst.children[value.first+i];
        discard_result(eng, s, inst, item, depth-1, H);
    }
}

recursive fn resource_builtin<H>(eng: wrt::Engine&, s: wrt::Store&, inst: ComponentInstance&, adapter: Adapter) -> ComponentError {
    let arg = wtype::val_as_u32(s.stack.pop());
    let id = adapter.target as u32;
    if adapter.op == 3 {
        let pending, e = drop_handle(inst.resources, id, arg);
        if e.kind != ComponentErrorKind.None { return e; }
        return run_destructor(eng, s, inst, pending, H);
    }
    if adapter.op == 2 {
        let handle, e = new_own(inst.resources, id, arg);
        if e.kind != ComponentErrorKind.None { return e; }
        s.stack.push(wtype::val_u32(handle));
    } else {
        let value, e = rep(inst.resources, id, arg);
        if e.kind != ComponentErrorKind.None { return e; }
        s.stack.push(wtype::val_u32(value));
    }
    return ComponentError {};
}

fn adapter_failure(inst: ComponentInstance&, e: ComponentError) -> wtype::Error {
    inst.error = e;
    // Unwind through the normal guest trap path to capture the calling
    // Wasm frames. Preserve the component error category for the embedding.
    return wtype::err_trap(wtype::TrapCode.Other, e.message);
}

recursive fn store_value<H>(eng: wrt::Engine&, s: wrt::Store&, inst: ComponentInstance&, options: CanonOptions,
    retptr: u64, result: ComponentVal, depth: i64) -> ComponentError {
    if depth <= 0 { return canon_error("indirect result nesting limit exceeded"); }
    let mem = options.memory;
    let list, cursor, e = store_payload(s, inst, mem, retptr, result, options.scope);
    if e.kind != ComponentErrorKind.None || list.ty == 0 { return e; }
    let elem = list_element(inst.bindings, list.ty);
    if elem == 0 && list.ty != STRING {
        let t = inst.bindings.types[list.ty-128];
        if list.length != t.end-t.first || list.first < 0 || list.first > inst.children.len-list.length {
            return canon_error("invalid record or tuple");
        }
        var offset: i64 = 0;
        for i in list.length {
            let field = inst.children[list.first+i];
            if field.ty != inst.bindings.fields[t.first+i].ty { return canon_error("field type mismatch"); }
            let layout = abi_layout(inst.bindings, field.ty);
            offset = align_to(offset, layout.alignment);
            let err = store_value(eng, s, inst, options, cursor+(offset as u64), field, depth-1, H);
            if err.kind != ComponentErrorKind.None { return err; }
            offset += layout.size;
        }
        return ComponentError {};
    }
    let ptr, length, err = lower_list(eng, s, inst, options, list, depth, H);
    if err.kind != ComponentErrorKind.None { return err; }
    let _ = wrt::mem_store_u32(s, mem as u32, cursor, ptr);
    let _ = wrt::mem_store_u32(s, mem as u32, cursor+4, length);
    return ComponentError {};
}

recursive fn allocate_guest<H>(eng: wrt::Engine&, s: wrt::Store&, inst: ComponentInstance&,
    options: CanonOptions, align: i64, size: i64) -> u32, ComponentError {
    if size < 0 || size > 4294967295 { return 0, canon_error("allocation exceeds memory32"); }
    if options.memory < 0 { return 0, canon_error("missing memory canonical option"); }
    if options.realloc < 0 { return 0, canon_error("missing realloc canonical option"); }
    let params: wtype::Value[4] = [wtype::val_u32(0), wtype::val_u32(0), wtype::val_u32(align as u32), wtype::val_u32(size as u32)];
    let previous = inst.may_leave;
    inst.may_leave = false;
    let out = call_core(eng, s, inst, options.realloc as u32, params, H);
    inst.may_leave = previous;
    if out.kind != wrt::OutcomeKind.Returned { return 0, core_failure(inst, out); }
    if out.results_len != 1 || s.last_results[out.results_start].kind != wtype::vt_i32().kind {
        return 0, canon_error("unexpected realloc result");
    }
    let ptr = wtype::val_as_u32(s.last_results[out.results_start]);
    return ptr, check_range(s, options.memory, ptr as u64, size as u64, align);
}

recursive fn lower_list<H>(eng: wrt::Engine&, s: wrt::Store&, inst: ComponentInstance&, options: CanonOptions,
    list: ComponentVal, depth: i64) -> u32, u32, ComponentError {
    let elem = list_element(inst.bindings, list.ty);
    let string = list.ty == STRING;
    if list.length < 0 || (!string && list.length > inst.limits.max_list_elements) {
        return 0, 0, component_error(ComponentErrorKind.LimitExceeded, "list length exceeds limit");
    }
    if list.length == 0 { return 0, 0, ComponentError {}; }
    if string || elem == U8 {
        if list.length > inst.bytes.len || list.bits > ((inst.bytes.len-list.length) as u64) {
            return 0, 0, canon_error("invalid byte list");
        }
        let mark = inst.bytes.len;
        var start = list.bits as i64;
        var length = list.length as u32;
        var size = list.length;
        var align: i64 = 1;
        if string && options.encoding != 0 {
            let count, e = encode_text(inst, list, options.encoding);
            if e.kind != ComponentErrorKind.None { return 0, 0, e; }
            start = mark;
            size = inst.bytes.len-mark;
            align = text_alignment(inst, options.encoding == 2 && count < 0x80000000);
            length = count;
        } else if string {
            if size > inst.limits.max_string_bytes {
                return 0, 0, component_error(ComponentErrorKind.LimitExceeded, "string exceeds max_string_bytes");
            }
            if !wdec::is_valid_utf8(byte_contents(inst, list)) { return 0, 0, canon_error("invalid UTF-8 string"); }
        }
        let ptr, e = allocate_guest(eng, s, inst, options, align, size, H);
        if e.kind == ComponentErrorKind.None {
            let _ = wrt::mem_write_slice(s, options.memory as u32, ptr as u64, inst.bytes[start..start+size]);
        }
        inst.bytes.resize(mark, 0);
        return ptr, length, e;
    }
    if list.first < 0 || list.first > inst.children.len-list.length { return 0, 0, canon_error("invalid list"); }
    let layout = abi_layout(inst.bindings, elem);
    if layout.size > 4294967295/list.length { return 0, 0, canon_error("list byte size overflow"); }
    let ptr, e = allocate_guest(eng, s, inst, options, layout.alignment, list.length*layout.size, H);
    if e.kind != ComponentErrorKind.None { return 0, 0, e; }
    for i in list.length {
        let v = inst.children[list.first+i];
        if v.ty != elem { return 0, 0, canon_error("list element type mismatch"); }
        let err = store_value(eng, s, inst, options, (ptr as u64)+((i*layout.size) as u64), v, depth-1, H);
        if err.kind != ComponentErrorKind.None { return 0, 0, err; }
    }
    return ptr, list.length as u32, ComponentError {};
}

// Interpreted async imports cross the core runtime's host-error boundary.
// Native calls can retain the original component error and guest trace.
fn import_failure(inst: ComponentInstance&, adapter: Adapter, err: ComponentError) -> wtype::Error {
    if inst.native_modules.len != 0 || (adapter.op <= 4 && !adapter.options.asynchronous) {
        return adapter_failure(inst, err);
    }
    if !wtype::err_is_ok(err.runtime_error) {
        let re = err.runtime_error;
        var out = wtype::Error {
            kind: re.kind,
            trap_code: re.trap_code,
            has_offset: re.has_offset,
            array_bounds: re.array_bounds,
            offset: re.offset,
            context: re.context,
            context_index: re.context_index,
            trace_token: re.trace_token,
            ..
        };
        out.msg.append(re.msg);
        return out;
    }
    if err.kind == ComponentErrorKind.CanonicalAbi || err.kind == ComponentErrorKind.Resource {
        return wtype::err_trap(wtype::TrapCode.Other, err.message);
    }
    var kind = wtype::ErrorKind.Host;
    if err.kind == ComponentErrorKind.LimitExceeded { kind = wtype::ErrorKind.ResourceLimit; }
    if err.kind == ComponentErrorKind.Link { kind = wtype::ErrorKind.Link; }
    if err.kind == ComponentErrorKind.Decode { kind = wtype::ErrorKind.Decode; }
    if err.kind == ComponentErrorKind.Validation { kind = wtype::ErrorKind.Validation; }
    return wtype::err_new(kind, err.message);
}

// Canonical lower adapters live in the core Store. Re-entering a different
// lifted component must leave the outer guest's frame and operand stack intact.
recursive fn dispatch_component<H>(eng: wrt::Engine&, s: wrt::Store&, inst: ComponentInstance&, kind: u32, addr: u32) -> wtype::Error {
    if kind == wrt::HOST_NATIVE {
        return native_export(s,inst,addr) { k,id => dispatch_component(eng,s,inst,k,id,H) };
    }
    if kind == wrt::HOST_INTERRUPT {
        let empty: ComponentVal[0] = [];
        var ignored = ComponentVal {};
        let e = H(ComponentHostCall { id: 0, interrupt: true, .. }, empty, &ignored);
        if e.kind != ComponentErrorKind.None { return adapter_failure(inst,e); }
        return wtype::err_ok();
    }
    if kind != wrt::HOST_COMPONENT { return wtype::err_new(wtype::ErrorKind.Host, "unhandled host import"); }
    if !inst.may_leave { return adapter_failure(inst, canon_error("cannot leave component instance")); }
    var selected: i64 = -1;
    for idx in inst.adapters.len {
        let adapter = inst.adapters[idx];
        if adapter.address != addr { continue; }
        if adapter.op > 4 {
            let err = async_builtin(eng, s, inst, adapter, H);
            if err.kind != ComponentErrorKind.None { return import_failure(inst, adapter, err); }
            return wtype::err_ok();
        }
        if adapter.op != 1 {
            let err = resource_builtin(eng, s, inst, adapter, H);
            if err.kind != ComponentErrorKind.None { return adapter_failure(inst, err); }
            return wtype::err_ok();
        }
        selected = idx;
        break;
    }
    if selected < 0 { return wtype::err_new(wtype::ErrorKind.Host, "foreign component adapter"); }
    let adapter = inst.adapters[selected];
    let target = adapter.target;
    let sig = inst.bindings.types[inst.bindings.funcs[target].signature-128];
    let n = sig.end-sig.first;
    let first = inst.arguments.len;
    let layout = abi_layout(inst.bindings, inst.bindings.funcs[target].signature);
    let spill = layout.flat > (if adapter.options.asynchronous { 4 } else { 16 });
    let base = s.stack.len-adapter.inputs;
    let mark = inst.transfers.len;
    let start = inst.bytes.len;
    let children = inst.children.len;
    var cursor = base;
    var ptr: u64 = 0;
    if spill {
        ptr = s.stack[cursor].lo;
        cursor += 1;
        let range = check_range(s, adapter.options.memory, ptr, layout.size as u64, layout.alignment);
        if range.kind != ComponentErrorKind.None { return import_failure(inst, adapter, range); }
    }
    var offset: i64 = 0;
    for i in n {
        let ty = inst.bindings.fields[sig.first+i].ty;
        let item = abi_layout(inst.bindings, ty);
        var err = ComponentError {};
        if spill {
            offset = align_to(offset, item.alignment);
            let arg, e = lift_memory(inst, s, adapter.options, ty, ptr+(offset as u64), inst.limits.max_type_depth);
            inst.arguments.push(arg);
            err = e;
            offset += item.size;
        } else {
            let arg, e = lift_flat(inst, s, adapter.options, ty, s.stack, cursor, inst.limits.max_type_depth);
            inst.arguments.push(arg);
            err = e;
            cursor += item.flat;
        }
        if err.kind != ComponentErrorKind.None {
            finish_transfers(inst, mark, true);
            inst.bytes.resize(start, 0);
            inst.children.resize(children, ComponentVal {});
            inst.arguments.resize(first, ComponentVal {});
            return import_failure(inst, adapter, err);
        }
    }
    let retptr: u64 = if adapter.indirect_result { s.stack[cursor].lo } else { 0 };
    s.stack.resize(base, wtype::Value {});
    let state = PendingLower { adapter: selected, first: first, mark: mark, bytes: start, children: children, retptr: retptr, .. };
    let e = drive_lower(eng, s, inst, state, H);
    if e.kind != ComponentErrorKind.None { return import_failure(inst, adapter, e); }
    return wtype::err_ok();
}

// Keep the lifted arguments and transfers alive across Pending polls.
// Async lowers use an i32 subtask status. A synchronous scalar lower
// reserves a typed slot until it can deliver the real value on resume.
recursive fn drive_lower<H>(eng: wrt::Engine&, s: wrt::Store&, inst: ComponentInstance&, state: PendingLower) -> ComponentError {
    let adapter = inst.adapters[state.adapter];
    let f = inst.bindings.funcs[adapter.target];
    let sig = inst.bindings.types[f.signature-128];
    let first = state.first;
    let mark = state.mark;
    let retptr = state.retptr;
    inst.lower = PendingLower {};
    var result = ComponentVal {};
    var e = ComponentError {};
    if state.ready {
        result = state.value;
    } else if inst.cooperative && !f.host && inst.call_depth == 1 && !s.cancelled &&
        (adapter.options.asynchronous || inst.sync_lift >= 0) {
        // Leave the caller immediately after the import. The next poll
        // enters the child with an independent callback and host token.
        inst.lower = state;
        inst.lower.child = true;
        inst.wake_ns = 0;
        if adapter.options.asynchronous { s.stack.push(wtype::val_u32(2)); }
        else if !adapter.indirect_result && sig.result != 0 {
            s.stack.push(wtype::Value { kind: adapter.result_kind, .. });
        }
        s.pause_after_host = true;
        return ComponentError {};
    } else if s.cancelled {
        if state.token != 0 {
            let event = ComponentHostCall { id: f.address, poll: state.poll, token: state.token, .. };
            let _ = H(event, inst.arguments[first..], &result);
        }
        e = canon_error("execution cancelled");
    }
    else if inst.cooperative && f.host && inst.call_depth == 1 && inst.native_depth <= inst.parents.len+1 &&
        (adapter.options.asynchronous || inst.sync_lift >= 0) {
        let event = ComponentHostCall { id: f.address, poll: state.poll, token: state.token, .. };
        e = H(event, inst.arguments[first..], &result);
        if e.kind == ComponentErrorKind.None && result.pending {
            inst.lower = state;
            inst.lower.poll += 1;
            inst.lower.token = result.bits;
            if inst.wake_ns < 0 { inst.wake_ns = 0; }
            if state.poll == 0 {
                if adapter.options.asynchronous { s.stack.push(wtype::val_u32(2)); }
                else if !adapter.indirect_result && sig.result != 0 {
                    s.stack.push(wtype::Value { kind: adapter.result_kind, .. });
                }
                s.pause_after_host = true;
            }
            return ComponentError {};
        }
        if e.kind == ComponentErrorKind.None && result.ty != sig.result { e = host_result_error(inst, sig, result.ty); }
    } else { e = invoke_component(eng, s, inst, adapter.target, inst.arguments[first..], result, H); }
    inst.arguments.resize(first, ComponentVal {});
    finish_transfers(inst, mark, false);
    var stored = e;
    var flat: wtype::Value[1] = [wtype::Value { kind: adapter.result_kind, .. }];
    if e.kind == ComponentErrorKind.None && adapter.indirect_result {
        stored = store_value(eng, s, inst, adapter.options, retptr, result, inst.limits.max_type_depth, H);
        finish_transfers(inst, mark, stored.kind != ComponentErrorKind.None);
        if stored.kind != ComponentErrorKind.None {
            discard_result(eng, s, inst, result, inst.limits.max_type_depth, H);
        }
    } else if e.kind == ComponentErrorKind.None && !adapter.options.asynchronous && sig.result != 0 {
        // The host may have returned a tuple or record borrowing argument children.
        stored = lower_flat(eng, s, inst, adapter.options, sig.result, result, flat, inst.limits.max_type_depth, H);
        finish_transfers(inst, mark, stored.kind != ComponentErrorKind.None);
    }
    inst.bytes.resize(state.bytes, 0);
    inst.children.resize(state.children, ComponentVal {});
    if stored.kind != ComponentErrorKind.None { return stored; }
    if adapter.options.asynchronous {
        if state.poll > 0 { return ComponentError {}; }
        // SubtaskState::Returned. A timer may park the caller until
        // completion, with the status on its checked operand stack.
        s.stack.push(wtype::val_u32(2));
        if inst.cooperative && inst.wake_ns >= 0 { s.pause_after_host = true; }
        return ComponentError {};
    }
    if adapter.indirect_result { return ComponentError {}; }
    if state.poll > 0 && sig.result != 0 { let _ = s.stack.pop(); }
    if sig.result != 0 { s.stack.push(flat[0]); }
    return ComponentError {};
}

fn call_interface<H>(eng: wrt::Engine&, s: wrt::Store&, inst: ComponentInstance&, interface: const u8[:],
    name: const u8[:], args: const ComponentVal[:], result: ComponentVal&) -> ComponentError {
    result = ComponentVal {};
    let id, err = get_func(inst, name, interface);
    if err.kind != ComponentErrorKind.None { return err; }
    inst.error = ComponentError {};
    return invoke_component(eng, s, inst, id, args, result, H);
}
