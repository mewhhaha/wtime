namespace wcomp;

import std;
import types.error;

enum ComponentErrorKind {
    None, Decode, Validation, LimitExceeded, Link, CanonicalAbi, Resource, WitParse, Runtime,
}

struct ComponentError {
    kind: ComponentErrorKind = ComponentErrorKind.None,
    message: u8[..256] = "",
    offset: i64 = -1,
    runtime_error: wtype::Error = wtype::Error {},
}

fn component_error(kind: ComponentErrorKind, msg: const u8[:]) -> ComponentError {
    var e = ComponentError { kind: kind, .. };
    e.message.append(msg[..if msg.len < 256 { msg.len } else { 256 }]);
    return e;
}

// The CLI can include a guest backtrace. HTTP responses and the C API
// expose only the component error's display text.
fn component_display_text(message: const u8[:]) -> const u8[:] {
    let trace = find(message,"\nwasm backtrace:\n");
    return message[..if trace < 0 { message.len } else { trace }];
}

fn runtime_error(err: wtype::Error) -> ComponentError {
    if wtype::err_is_ok(err) { return ComponentError {}; }
    var e = component_error(ComponentErrorKind.Runtime, err.msg);
    e.runtime_error = err;
    if err.has_offset { e.offset = err.offset; }
    return e;
}

fn component_error_name(kind: ComponentErrorKind) -> const u8[:] {
    match kind {
        None => "None",
        Decode => "Decode",
        Validation => "Validation",
        LimitExceeded => "LimitExceeded",
        Link => "Link",
        CanonicalAbi => "CanonicalAbi",
        Resource => "Resource",
        WitParse => "WitParse",
        Runtime => "Runtime",
    }
}
