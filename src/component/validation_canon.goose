namespace wcomp;

import std;
import component.reader;
import component.sections;
import component.scope;
import component.validation_types;

struct CanonOptions {
    scope: i64 = 0,
    encoding: i64 = -1,
    memory: i64 = -1,
    realloc: i64 = -1,
    post_return: i64 = -1,
    callback: i64 = -1,
    asynchronous: bool = false,
}

fn option_name(op: u8) -> const u8[:] {
    if op < 3 { return "string encoding"; }
    if op == 3 { return "memory"; }
    if op == 4 { return "realloc"; }
    if op == 5 { return "post-return"; }
    if op == 6 { return "async"; }
    return "callback";
}

fn check_memory(v: CompState&, index: i64) {
    if index < 0 { return; }
    let id = checked_index(v, CORE_MEMORY, index);
    if v.infos[id].memory64 {
        var msg: u8[>..] = [];
        format(msg, "canonical memory index ", index, " uses memory64 (i64); Canonical ABI requires 32-bit linear memory");
        invalid(v, msg);
    }
}

fn check_options(c: const Component&, v: CompState&, it: CompItem) -> CanonOptions {
    let tag = it.tag;
    let builtin = tag > 1;
    let label = canon_name(tag);
    let allow_async = !builtin || tag == 15 || tag == 16 || tag == 22 || tag == 23;
    let allow_realloc = !builtin || tag == 15 || tag == 22 || tag == 29;
    var options = CanonOptions {};
    var msg: u8[>..] = [];
    for i in it.options..it.end {
        let f = c.fields[i];
        let op = f.sort;
        let name = option_name(op);
        if (op == 4 && !allow_realloc) || (op == 6 && !allow_async) || ((op == 5 || op == 7) && tag != 0) {
            if builtin { format(msg, name, " canonical option is not valid on ", label); }
            else { format(msg, name, " canonical option is only valid on canon lift"); }
            invalid(v, msg);
            return options;
        }
        if (op < 3 && options.encoding >= 0) || (op == 3 && options.memory >= 0)
            || (op == 4 && options.realloc >= 0) || (op == 5 && options.post_return >= 0)
            || (op == 6 && options.asynchronous) || (op == 7 && options.callback >= 0) {
            if builtin { format(msg, "duplicate ", name, " option on ", label); }
            else { format(msg, "duplicate ", name, " canonical option"); }
            invalid(v, msg);
            return options;
        }
        if op >= 3 && op != 6 {
            let count = space_size(v, if op == 3 { CORE_MEMORY } else { CORE_FUNC });
            if f.value >= count {
                format(msg, if builtin { label } else { "canonical" }, " ", name, if op == 3 { "" } else { " func" },
                    " index ", f.value, " out of bounds (have ", count, ")");
                invalid(v, msg);
                return options;
            }
        }
        if op < 3 { options.encoding = op; }
        if op == 3 { options.memory = f.value; }
        if op == 4 { options.realloc = f.value; }
        if op == 5 { options.post_return = f.value; }
        if op == 6 { options.asynchronous = true; }
        if op == 7 { options.callback = f.value; }
    }
    if options.callback >= 0 && !options.asynchronous { invalid(v, "callback canonical option requires async canonical option"); }
    if options.post_return >= 0 && options.asynchronous { invalid(v, "post-return canonical option cannot be combined with async canonical option"); }
    if !v.retain_all { check_memory(v, options.memory); }
    if options.encoding < 0 { options.encoding = 0; }
    return options;
}

fn check_lift_lower(c: const Component&, v: CompState&, it: CompItem) {
    let lift = it.tag == 0;
    let func = checked_index(v, if lift { CORE_FUNC } else { 1 }, it.index);
    if rejected(v) { return; }
    let opts = check_options(c, v, it);
    if rejected(v) { return; }
    let id = if lift { lookup(v, 3, it.aux) } else { func };
    var msg: u8[>..] = [];
    if lift {
        if opts.callback >= 0 {
            let cb = lookup(v, CORE_FUNC, opts.callback);
            if cb > 0 && !v.infos[cb].callback {
                format(msg, "canonical callback func ", opts.callback, " must have signature (i32, i32, i32) -> (i32)");
                invalid(v, msg);
                return;
            }
        }
        if id < 0 {
            format(msg, "canon lift func_type ", it.aux, " out of bounds");
            invalid(v, msg);
            return;
        }
        if v.infos[id].tag != 0x40 && v.infos[id].tag != 0x43 {
            format(msg, "canon lift type ", it.aux, " is not a function type");
            invalid(v, msg);
            return;
        }
    }
    if id > 0 && opts.asynchronous {
        let info = v.infos[id];
        if info.tag != 0x43 {
            format(msg, canon_name(it.tag), " with async option requires an async function type");
            invalid(v, msg);
        } else if !lift {
            if opts.memory < 0 && (info.value.pointer || info.value.flat > 4 || info.result.flat > 0) {
                invalid(v, "async canon lower requires a memory canonical option");
            }
            if info.result.pointer && opts.realloc < 0 {
                invalid(v, "async canon lower with pointer-containing result requires a realloc canonical option");
            }
        }
    }
    if lift { push_index(v, 1, id); }
    else { push_index(v, CORE_FUNC); }
}

fn check_payload(c: const Component&, v: CompState&, it: CompItem) {
    let tag = it.tag;
    let stream = tag < 21;
    let label = canon_name(tag);
    let id = lookup(v, 3, it.index);
    var msg: u8[>..] = [];
    if id < 0 || (stream && v.infos[id].tag != 0x66) || (!stream && v.infos[id].tag != 0x65) {
        format(msg, label, " type index ", it.index, if stream { " is not a stream type" } else { " is not a future type" });
        invalid(v, msg);
        return;
    }
    let read = tag == 15 || tag == 22;
    if read || tag == 16 || tag == 23 {
        let payload = v.infos[id].result;
        let opts = check_options(c, v, it);
        if payload.flat > 0 && opts.memory < 0 {
            format(msg, label, " with payload type requires a memory canonical option");
            invalid(v, msg);
        } else if read && payload.pointer && opts.realloc < 0 {
            format(msg, label, " with pointer-containing payload requires a realloc canonical option");
            invalid(v, msg);
        }
    }
}

fn check_canon(c: const Component&, v: CompState&, it: CompItem) {
    let tag = it.tag;
    let label = canon_name(tag);
    var msg: u8[>..] = [];
    if tag <= 1 { check_lift_lower(c, v, it); return; }
    if tag <= 4 {
        let id = lookup(v, 3, it.index);
        if id < 0 || v.infos[id].tag != 0x3f {
            format(msg, label, " type ", it.index, " is not a resource type");
            invalid(v, msg);
        } else if tag != 3 && !v.infos[id].local_resource {
            format(msg, label, " requires a locally-defined resource type");
            invalid(v, msg);
        }
    } else if tag == 9 {
        let result = check_values(c, v, it.first, it.options, "task.return named result", true);
        let opts = check_options(c, v, it);
        if (result.pointer || result.flat > 16) && opts.memory < 0 {
            invalid(v, "canon task.return requires a memory canonical option for pointer-containing or spilled results");
        }
    } else if tag == 10 || tag == 11 {
        if it.sort != 0x7f {
            let ty = if it.sort == 0x7e { "I64" } else if it.sort == 0x7d { "F32" } else if it.sort == 0x7c { "F64" } else if it.sort == 0x7b { "V128" } else { "Ref" };
            format(msg, label, " only supports i32 task-local storage slots, got ", ty);
            invalid(v, msg);
        } else if it.index > 1 {
            format(msg, label, " slot index ", it.index, " out of bounds (must be 0 or 1)");
            invalid(v, msg);
        }
    } else if tag >= 14 && tag <= 27 { check_payload(c, v, it); }
    else if tag == 28 || tag == 29 {
        let opts = check_options(c, v, it);
        if opts.memory < 0 {
            format(msg, label, " requires a memory canonical option");
            invalid(v, msg);
        } else if tag == 29 && opts.realloc < 0 {
            invalid(v, "canon error-context.debug-message requires a realloc canonical option");
        }
    } else if tag == 32 || tag == 33 { check_memory(v, it.index); }
    // task.return has a dynamic signature. Only stream.read and
    // stream.write have the callback ABI among the other built-ins.
    if tag == 9 { push_index(v, CORE_FUNC); }
    else {
        let id = save_info(v, StaticInfo { tag: 0x60, callback: tag == 15 || tag == 16, .. });
        push_index(v, CORE_FUNC, id);
    }
}
