namespace wtype;

import std;

enum ErrorKind {
    None,
    Decode,
    Validation,
    DisabledFeature,
    ResourceLimit,
    Link,
    Trap,
    Host,
}

enum TrapCode {
    None,
    Unreachable,
    MemoryOutOfBounds,
    TableOutOfBounds,
    IntegerDivisionByZero,
    IntegerOverflow,
    InvalidConversionToInteger,
    IndirectCallTypeMismatch,
    NullReference,
    UnalignedAtomic,
    Other,
    Interrupt,
}

enum ErrorContext {
    None,
    Function,
    Type,
    Memory,
    Table,
    Global,
}

struct BacktraceFrame {
    func_index: u32,
    instance: i64,
    func_name: const u8[:] = "",
    module_name: const u8[:] = "",
    has_func_name: bool = false,
    has_module_name: bool = false,
}

let EMPTY_TRACE: BacktraceFrame[0] = [];

struct Error {
    kind: ErrorKind = ErrorKind.None,
    trap_code: TrapCode = TrapCode.None,
    has_offset: bool = false,
    // The public code and message for a bulk array range failure are
    // identical to linear memory. Keep the distinction for WAST assertions.
    array_bounds: bool = false,
    offset: i64 = 0,
    msg: u8[..256] = "",
    context: ErrorContext = ErrorContext.None,
    context_index: u32 = 0,
    frames: const BacktraceFrame[:] = EMPTY_TRACE,
    // Identifies guest frames while this error is inside a host callback.
    trace_token: u64 = 0,
}

fn err_ok() -> Error {
    Error {}
}

fn err_is_ok(e: const Error&) -> bool {
    e.kind == ErrorKind.None
}

fn err_new(kind: ErrorKind, message: const u8[:]) -> Error {
    var e = Error {
        kind: kind,
        trap_code: if kind == ErrorKind.Trap { TrapCode.Other } else { TrapCode.None },
        has_offset: false,
        offset: 0,
        msg: "",
        ..
    };
    let n = if message.len > 256 { 256 } else { message.len };
    e.msg.append(message[..n]);
    return e;
}

fn err_at(kind: ErrorKind, message: const u8[:], offset: i64) -> Error {
    var e = err_new(kind, message);
    e.has_offset = true;
    e.offset = offset;
    return e;
}

fn err_trap(code: TrapCode, message: const u8[:]) -> Error {
    var e = Error {
        kind: ErrorKind.Trap,
        trap_code: code,
        has_offset: false,
        offset: 0,
        msg: "",
        ..
    };
    let n = if message.len > 256 { 256 } else { message.len };
    e.msg.append(message[..n]);
    return e;
}

fn error_kind_name(kind: ErrorKind) -> const u8[:] {
    match kind {
        None => "None",
        Decode => "Decode",
        Validation => "Validation",
        DisabledFeature => "DisabledFeature",
        ResourceLimit => "ResourceLimit",
        Link => "Link",
        Trap => "Trap",
        Host => "Host",
    }
}

fn err_in_context(e: Error, context: ErrorContext, index: u32) -> Error {
    var result = e;
    result.context = context;
    result.context_index = index;
    return result;
}

fn err_with_backtrace(e: Error, frames: const BacktraceFrame[:]) -> Error {
    var result = e;
    result.frames = frames;
    return result;
}

fn format_frame(out: u8[>..]&, depth: i64, f: BacktraceFrame) {
    format(out, "\n  ", depth, ": ");
    if f.has_module_name { format(out, f.module_name, "::"); }
    if f.has_func_name {
        format(out, f.func_name, " (func ", f.func_index, ", instance ", f.instance, ")");
    } else {
        format(out, "func[", f.func_index, "] (instance ", f.instance, ")");
    }
}

fn format_error(out: u8[>..]&, e: const Error&) {
    format(out, error_kind_name(e.kind), ": ", e.msg);
    if e.has_offset {
        format(out, " at byte ", e.offset);
    }
    if e.context != ErrorContext.None {
        let entity = match e.context {
            Function => "Function", Type => "Type", Memory => "Memory",
            Table => "Table", Global => "Global", None => "",
        };
        format(out, " (", entity, "(", e.context_index, "))");
    }
    if e.frames.len > 0 {
        out.append("\nwasm backtrace:");
        for i in e.frames.len { format_frame(out, i, e.frames[i]); }
    }
}

fn cli_exit_code(kind: ErrorKind) -> i32 {
    match kind {
        None => 0,
        Decode => 2,
        Validation => 2,
        DisabledFeature => 2,
        Trap => 3,
        ResourceLimit => 5,
        Link => 1,
        Host => 1,
    }
}
