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
}

struct Error {
    kind: ErrorKind = ErrorKind.None,
    trap_code: TrapCode = TrapCode.None,
    has_offset: bool = false,
    offset: i64 = 0,
    msg: u8[..256] = "",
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

fn format_error(out: u8[>..]&, e: const Error&) {
    format(out, error_kind_name(e.kind), ": ", e.msg);
    if e.has_offset {
        format(out, " at byte ", e.offset);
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
