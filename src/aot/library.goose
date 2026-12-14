namespace waot;

import types.types;
import decode.module;

// Library Protocol v1 uses one-based trap codes on every target.
let LIBRARY_TRAPS: const u8[:][22] = [
    "Trap: unreachable",
    "Trap: out of bounds",
    "Trap: table out of bounds",
    "Trap: indirect call type mismatch",
    "Trap: integer divide by zero",
    "Trap: integer overflow",
    "Trap: invalid integer conversion",
    "ResourceLimit: call depth exhausted",
    "ResourceLimit: memory too large",
    "ResourceLimit: memory allocation overflow",
    "ResourceLimit: memory limit",
    "ResourceLimit: memory allocation failed",
    "module does not export _start",
    "Host: function value count mismatch",
    "'_start' is not a function",
    "Host: argument type mismatch",
    "host import result does not fit its declared type",
    "callback produced results when it shouldn't",
    "Host: host failure",
    "program exit",
    "Host: generator raised StopIteration",
    "Unsupported CPU ISA",
];

fn library_narrow(k: wtype::ValKind) -> bool {
    return k == wtype::ValKind.I32 || k == wtype::ValKind.F32;
}

fn library_fixed_target(m: const wdec::Module&, funcs: const i64[:], name: const u8[:], arg: bool) -> i64 {
    var target: i64 = -1;
    for ex in m.exports {
        if ex.kind != wtype::ExternalKind.Func || wdec::mod_slice(m,ex.name) != name { continue; }
        let idx,_ = wdec::mod_func_type_idx(m,ex.index);
        let ty = m.subtypes[idx];
        if ty.len2 == 1 && m.val_types[ty.start2].kind == wtype::ValKind.I32 &&
            ty.len1 == (if arg { 1 } else { 0 }) && (!arg || m.val_types[ty.start1].kind == wtype::ValKind.I32) {
            target = funcs[ex.index];
        }
    }
    return target;
}
