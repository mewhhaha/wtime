namespace wcomp;

import std;
import types.error;
import types.types;
import runtime.store;
import decode.reader;
import runtime.exec;
import component.linker;
import component.indirect;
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

fn scalar_bits(ty: i64, bits: u64) -> u64 {
    if ty == BOOL { return if bits == 0 { 0 } else { 1 }; }
    if ty == U8 || ty == S8 { return bits & 255; }
    if ty == U16 || ty == S16 { return bits & 65535; }
    if ty == U64 || ty == S64 || ty == F64 { return bits; }
    return bits & 4294967295;
}

fn lower_scalar(v: ComponentVal) -> wtype::Value {
    var bits = scalar_bits(v.ty, v.bits);
    if v.ty == S8 && bits >= 128 { bits |= 0xffffff00; }
    if v.ty == S16 && bits >= 32768 { bits |= 0xffff0000; }
    return wtype::Value { kind: core_type(v.ty).kind, lo: bits, .. };
}

fn valid_char(bits: u64) -> bool {
    return bits <= 0x10ffff && (bits < 0xd800 || bits > 0xdfff);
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
    return ComponentVal { ty: ty, bits: scalar_bits(ty, core.lo), .. }, ComponentError {};
}

fn direct_value(l: const ComponentLinker&, ty: i64) -> bool {
    if (ty >= CHAR && ty <= BOOL) || handle_kind(l, ty) != 0 { return true; }
    return (discriminants(l, ty) > 0 || single_flags(l, ty)) && abi_layout(l, ty).flat == 1;
}

fn direct_signature(l: const ComponentLinker&, sig: RuntimeType) -> bool {
    if sig.end-sig.first > 16 || (sig.result != 0 && !direct_value(l, sig.result)) { return false; }
    for i in sig.first..sig.end {
        if !direct_value(l, l.fields[i].ty) { return false; }
    }
    return true;
}

// A record concatenates its fields. A variant reserves the largest payload
// even when the selected case is empty. Only accept matching slot types
// across cases here. Mixed numeric joins require bit reinterpretation.
recursive fn flat_params(l: const ComponentLinker&, ty: i64, params: wtype::ValType[>..]&, depth: i64) -> bool {
    let width = abi_layout(l, ty).flat;
    if depth <= 0 || width == 0 || width > 16 { return false; }
    if ty == STRING || list_element(l, ty) != 0 {
        params.push(wtype::vt_i32());
        params.push(wtype::vt_i32());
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
                if start+j < end && params[start+j].kind != params[end+j].kind { return false; }
                params[start+j] = params[end+j];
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
        if options.encoding != 0 { return ComponentVal {}, canon_error("expected UTF-8 string encoding"); }
        let str, e = lift_bytes(inst, s, mem, ty, data, n);
        if e.kind != ComponentErrorKind.None { return ComponentVal {}, e; }
        if !wdec::is_valid_utf8(byte_contents(inst, str)) { return ComponentVal {}, canon_error("invalid UTF-8 string"); }
        return str, ComponentError {};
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
        } else if handle_kind(inst.bindings, ty) != 0 {
            let passed, e = pass_handle(inst, ty, bits as u32, false);
            if e.kind != ComponentErrorKind.None { return ComponentVal {}, e; }
            bits = passed;
        } else if ty == CHAR && !valid_char(bits) { return ComponentVal {}, canon_error("invalid Unicode scalar value"); }
        else if ty == BOOL && bits != 0 { bits = 1; }
        else if single_flags(inst.bindings, ty) {
            let t = inst.bindings.types[ty-128];
            bits &= ((1 as u64) << ((t.end-t.first) as u64))-1;
        }
        return ComponentVal { ty: ty, bits: bits, .. }, ComponentError {};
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
    cursor: i64, depth: i64) -> ComponentVal, ComponentError {
    if depth <= 0 { return ComponentVal {}, canon_error("parameter nesting limit exceeded"); }
    if ty == STRING {
        if options.encoding != 0 { return ComponentVal {}, canon_error("expected UTF-8 string encoding"); }
        let str, e = lift_bytes(inst, s, options.memory, ty, s.stack[cursor].lo, s.stack[cursor+1].lo);
        if e.kind != ComponentErrorKind.None { return ComponentVal {}, e; }
        if !wdec::is_valid_utf8(byte_contents(inst, str)) { return ComponentVal {}, canon_error("invalid UTF-8 string"); }
        return str, ComponentError {};
    }
    if list_element(inst.bindings, ty) != 0 {
        return lift_list(inst, s, options, ty, s.stack[cursor].lo, s.stack[cursor+1].lo, depth);
    }
    if direct_value(inst.bindings, ty) || discriminants(inst.bindings, ty) != 0 {
        var arg, e = lift_scalar(inst.bindings, ty, s.stack[cursor]);
        if e.kind != ComponentErrorKind.None { return ComponentVal {}, e; }
        if handle_kind(inst.bindings, ty) != 0 {
            let value, moved = pass_handle(inst, ty, arg.bits as! u32, false);
            arg.bits = value as u64;
            return arg, moved;
        }
        if single_flags(inst.bindings, ty) {
            let t = inst.bindings.types[ty-128];
            arg.bits &= ((1 as u64) << ((t.end-t.first) as u64))-1;
        }
        if discriminants(inst.bindings, ty) != 0 {
            let t = inst.bindings.types[ty-128];
            let j = if t.tag == 0x6b { (arg.bits as i64)-1 } else { arg.bits as i64 };
            if j >= 0 && inst.bindings.fields[t.first+j].ty != 0 {
                let child, err = lift_flat(inst, s, options, inst.bindings.fields[t.first+j].ty, cursor+1, depth-1);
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
        let child, e = lift_flat(inst, s, options, field, at, depth-1);
        if e.kind != ComponentErrorKind.None { return ComponentVal {}, e; }
        inst.children[start+i-t.first] = child;
        at += abi_layout(inst.bindings, field).flat;
    }
    return ComponentVal { ty: ty, length: t.end-t.first, first: start, .. }, ComponentError {};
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
    if it.tag > 4 { return canon_error("unsupported canonical builtin"); }
    var opts = check_options(c, v, it);
    if rejected(v) { return runtime_error(v.err); }
    if opts.asynchronous { return canon_error("async canonical calls are unavailable"); }
    if opts.memory >= 0 {
        opts.memory = lookup(v, CORE_MEMORY, opts.memory);
        if s.mems[opts.memory].ty.index_type == wtype::IndexType.I64 {
            return component_error(ComponentErrorKind.Validation, "Canonical ABI requires 32-bit linear memory");
        }
    }
    if opts.realloc >= 0 { opts.realloc = lookup(v, CORE_FUNC, opts.realloc); }
    if opts.post_return >= 0 { opts.post_return = lookup(v, CORE_FUNC, opts.post_return); }
    if it.tag == 0 {
        let sig = lookup(v, 3, it.aux);
        if sig < 128 || (l.types[sig-128].tag != 0x40 && l.types[sig-128].tag != 0x43) { return link_error("invalid canon lift signature"); }
        let addr = lookup(v, CORE_FUNC, it.index);
        push_index(v, 1, l.funcs.len);
        l.funcs.push(ComponentFunc { signature: sig, host: false, address: addr as u32, options: opts });
        return ComponentError {};
    }
    let target = lookup(v, 1, it.index);
    let sig = l.types[l.funcs[target].signature-128];
    if sig.end-sig.first > 16 { return canon_error("canonical lowering requires spilled arguments"); }
    var params: wtype::ValType[>..] = [];
    var results: wtype::ValType[>..] = [];
    for i in sig.first..sig.end {
        let p = l.fields[i].ty;
        if !flat_params(l, p, params, inst.limits.max_type_depth) { return canon_error("unsupported canonical parameter type"); }
    }
    if params.len > 16 { return canon_error("canonical lowering requires spilled arguments"); }
    let indirect = abi_layout(l, sig.result).flat > 1;
    if indirect { params.push(wtype::vt_i32()); }
    else if sig.result != 0 {
        if !direct_value(l, sig.result) { return canon_error("unsupported canonical result type"); }
        results.push(core_type(sig.result));
    }
    let addr, err = wrt::store_create_host_func(eng, s, wrt::HOST_COMPONENT, s.funcs.len as u32, params, results);
    if !wtype::err_is_ok(err) { return runtime_error(err); }
    inst.adapters.push(Adapter { target: target, address: addr, inputs: params.len, indirect_result: indirect, options: opts, .. });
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

recursive fn invoke_component<H>(eng: wrt::Engine&, s: wrt::Store&, inst: ComponentInstance&, id: i64,
    args: const ComponentVal[:], result: ComponentVal&) -> ComponentError {
    if s.store_id != inst.store_id || s.engine_id != eng.engine_id { return link_error("component belongs to another Store"); }
    if id < 0 || id >= inst.bindings.funcs.len { return link_error("unknown component function"); }
    let f = inst.bindings.funcs[id];
    let sig = inst.bindings.types[f.signature-128];
    if args.len != sig.end-sig.first {
        var msg: u8[..128] = "";
        format(msg, "argument count mismatch: expected ", sig.end-sig.first, ", got ", args.len);
        return canon_error(msg);
    }
    for i in args.len {
        if !argument_matches(inst.bindings, inst.bindings.fields[sig.first+i].ty, args[i].ty) { return canon_error("component argument type mismatch"); }
        if args[i].ty == CHAR && !valid_char(args[i].bits) { return canon_error("invalid Unicode scalar value"); }
    }
    result = ComponentVal {};
    if f.host {
        let event = ComponentHostCall { id: f.address, .. };
        let e = H(event, args, &result);
        if e.kind != ComponentErrorKind.None { return e; }
        if result.ty != sig.result { return canon_error("component result type mismatch"); }
        return ComponentError {};
    }
    if !direct_signature(inst.bindings, sig) { return canon_error("canonical lifting requires indirect or aggregate values"); }
    if inst.call_depth >= s.limits.max_call_depth { return canon_error("component call stack exhausted"); }
    var raw: wtype::Value[16];
    let base = inst.transfers.len;
    for i in args.len {
        let ty = inst.bindings.fields[sig.first+i].ty;
        if handle_kind(inst.bindings, ty) != 0 {
            let value, e = pass_handle(inst, ty, args[i].bits as! u32, true);
            if e.kind != ComponentErrorKind.None { finish_transfers(inst, base, true); return e; }
            raw[i] = wtype::val_u32(value);
        } else { raw[i] = lower_scalar(args[i]); }
    }
    inst.call_depth += 1;
    let out = call_core(eng, s, inst, f.address, raw[..args.len], H);
    inst.call_depth -= 1;
    finish_transfers(inst, base, false);
    if out.kind != wrt::OutcomeKind.Returned { return core_failure(inst, out); }
    let count: i64 = if sig.result == 0 { 0 } else { 1 };
    if out.results_len != count { return canon_error("unexpected core result count"); }
    if count > 0 {
        raw[0] = s.last_results[out.results_start];
        let val, err = lift_scalar(inst.bindings, sig.result, raw[0]);
        if err.kind != ComponentErrorKind.None { return err; }
        result = val;
        if handle_kind(inst.bindings, sig.result) != 0 {
            let value, e = pass_handle(inst, sig.result, val.bits as! u32, false);
            if e.kind != ComponentErrorKind.None { return e; }
            result.bits = value as u64;
            finish_transfers(inst, base, false);
        }
    }
    if f.options.post_return >= 0 {
        let post = call_core(eng, s, inst, f.options.post_return as u32, raw[..count], H);
        return core_failure(inst, post);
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

recursive fn store_result<H>(eng: wrt::Engine&, s: wrt::Store&, inst: ComponentInstance&, adapter: Adapter,
    retptr: u64, result: ComponentVal, depth: i64) -> ComponentError {
    if depth <= 0 { return canon_error("indirect result nesting limit exceeded"); }
    let mem = adapter.options.memory;
    let list, cursor, e = store_payload(s, inst, mem, retptr, result);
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
            let err = store_result(eng, s, inst, adapter, cursor+(offset as u64), field, depth-1, H);
            if err.kind != ComponentErrorKind.None { return err; }
            offset += layout.size;
        }
        return ComponentError {};
    }
    let string = list.ty == STRING;
    let limit = if string { inst.limits.max_string_bytes } else { inst.limits.max_list_elements };
    if list.length < 0 || list.length > limit {
        return component_error(ComponentErrorKind.LimitExceeded, "list length exceeds limit");
    }
    var ptr: u32 = 0;
    if list.length > 0 {
        if string || elem == U8 {
            if list.length > inst.bytes.len || list.bits > ((inst.bytes.len-list.length) as u64) {
                return canon_error("invalid byte list");
            }
            if string && adapter.options.encoding != 0 { return canon_error("expected UTF-8 string encoding"); }
            if string && !wdec::is_valid_utf8(byte_contents(inst, list)) { return canon_error("invalid UTF-8 string"); }
        } else if list.first < 0 || list.first > inst.children.len-list.length { return canon_error("invalid list"); }
        if adapter.options.realloc < 0 { return canon_error("missing realloc canonical option"); }
        let layout = abi_layout(inst.bindings, if string { U8 } else { elem });
        let align = layout.alignment;
        if layout.size > 4294967295/list.length { return canon_error("list byte size overflow"); }
        let size = list.length*layout.size;
        let params: wtype::Value[4] = [wtype::val_u32(0), wtype::val_u32(0), wtype::val_u32(align as u32), wtype::val_u32(size as u32)];
        let out = call_core(eng, s, inst, adapter.options.realloc as u32, params, H);
        if out.kind != wrt::OutcomeKind.Returned { return core_failure(inst, out); }
        if out.results_len != 1 || s.last_results[out.results_start].kind != wtype::vt_i32().kind {
            return canon_error("unexpected realloc result");
        }
        ptr = wtype::val_as_u32(s.last_results[out.results_start]);
        let range = check_range(s, mem, ptr as u64, size as u64, align);
        if range.kind != ComponentErrorKind.None { return range; }
        if string || elem == U8 {
            let _ = wrt::mem_write_slice(s, mem as u32, ptr as u64, byte_contents(inst, list));
        } else {
            for i in list.length {
                let v = inst.children[list.first+i];
                if v.ty != elem { return canon_error("list element type mismatch"); }
                let err = store_result(eng, s, inst, adapter, (ptr as u64)+((i*layout.size) as u64), v, depth-1, H);
                if err.kind != ComponentErrorKind.None { return err; }
            }
        }
    }
    let _ = wrt::mem_store_u32(s, mem as u32, cursor, ptr);
    let _ = wrt::mem_store_u32(s, mem as u32, cursor+4, list.length as u32);
    return ComponentError {};
}

// Canonical lower adapters live in the core Store. Re-entering a different
// lifted component must leave the outer guest's frame and operand stack intact.
recursive fn dispatch_component<H>(eng: wrt::Engine&, s: wrt::Store&, inst: ComponentInstance&, kind: u32, addr: u32) -> wtype::Error {
    if kind != wrt::HOST_COMPONENT { return wtype::err_new(wtype::ErrorKind.Host, "unhandled host import"); }
    var selected: i64 = -1;
    for idx in inst.adapters.len {
        let adapter = inst.adapters[idx];
        if adapter.address != addr { continue; }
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
    var args: ComponentVal[16];
    let base = s.stack.len-adapter.inputs;
    let mark = inst.transfers.len;
    let start = inst.bytes.len;
    let children = inst.children.len;
    var cursor = base;
    for i in n {
        let ty = inst.bindings.fields[sig.first+i].ty;
        let arg, err = lift_flat(inst, s, adapter.options, ty, cursor, inst.limits.max_type_depth);
        args[i] = arg;
        cursor += abi_layout(inst.bindings, ty).flat;
        if err.kind != ComponentErrorKind.None {
            finish_transfers(inst, mark, true);
            inst.bytes.resize(start, 0);
            inst.children.resize(children, ComponentVal {});
            return adapter_failure(inst, err);
        }
    }
    let retptr: u64 = if adapter.indirect_result { s.stack[cursor].lo } else { 0 };
    s.stack.resize(base, wtype::Value {});
    var result = ComponentVal {};
    let e = invoke_component(eng, s, inst, target, args[..n], result, H);
    finish_transfers(inst, mark, false);
    var stored = e;
    if e.kind == ComponentErrorKind.None && adapter.indirect_result {
        stored = store_result(eng, s, inst, adapter, retptr, result, inst.limits.max_type_depth, H);
        finish_transfers(inst, mark, stored.kind != ComponentErrorKind.None);
    }
    inst.bytes.resize(start, 0);
    inst.children.resize(children, ComponentVal {});
    if stored.kind != ComponentErrorKind.None { return adapter_failure(inst, stored); }
    if adapter.indirect_result { return wtype::err_ok(); }
    if handle_kind(inst.bindings, sig.result) != 0 {
        let value, moved = pass_handle(inst, sig.result, result.bits as! u32, true);
        if moved.kind != ComponentErrorKind.None { return adapter_failure(inst, moved); }
        finish_transfers(inst, mark, false);
        s.stack.push(wtype::val_u32(value));
    } else if sig.result != 0 { s.stack.push(lower_scalar(result)); }
    return wtype::err_ok();
}

fn call_interface<H>(eng: wrt::Engine&, s: wrt::Store&, inst: ComponentInstance&, interface: const u8[:],
    name: const u8[:], args: const ComponentVal[:], result: ComponentVal&) -> ComponentError {
    result = ComponentVal {};
    let id, err = get_func(inst, name, interface);
    if err.kind != ComponentErrorKind.None { return err; }
    inst.error = ComponentError {};
    return invoke_component(eng, s, inst, id, args, result, H);
}
