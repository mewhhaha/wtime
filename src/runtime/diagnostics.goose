namespace wrt;

import types.types;

// All positions are relative to the function body, not the Engine pool.
// A diagnostic reference has a snapshot-local identity, never a Store handle.
struct ExecutionCursor {
    instance: i64 = 0,
    function_body: i64 = 0,
    source_pc: i64 = 0,
    prepared_pc: i64 = 0,
}

struct DiagnosticValue {
    kind: wtype::ValKind = wtype::ValKind.I32,
    lo: u64 = 0,
    hi: u64 = 0,
    category: wtype::RefKind = wtype::RefKind.Null,
    identity: i64 = -1,
}

struct DiagnosticLabel {
    start: i64,
    end: i64,
    height: i64,
    params: i64,
    results: i64,
    is_loop: bool,
    catches: i64,
}

struct DiagnosticFrame {
    cursor: ExecutionCursor,
    base: i64,
    locals_start: i64,
    local_count: i64,
    labels_start: i64,
    label_count: i64,
    module_fingerprint: u64,
}

struct PromptDepth {
    frames: i64,
    operands: i64,
}

// Counts describe the complete state. The flat arrays hold at most 64
// entries per frame or prefix, and at most eight memories and tables.
struct DiagnosticHeader {
    cursor: ExecutionCursor = ExecutionCursor {},
    frame_count: i64 = 0,
    operand_count: i64 = 0,
    prompt_count: i64 = 0,
    has_fuel: bool = false,
    remaining_fuel: u64 = 0,
    pending_boundary_charged: bool = false,
    active_root_groups: i64 = 0,
    published_value_count: i64 = 0,
    truncated: bool = false,
}

root struct DiagnosticSnapshot {
    cursor: ExecutionCursor = ExecutionCursor {},
    frames: DiagnosticFrame[>..] = [],
    frame_count: i64 = 0,
    locals: DiagnosticValue[>..] = [],
    labels: DiagnosticLabel[>..] = [],
    operands: DiagnosticValue[>..] = [],
    operand_count: i64 = 0,
    prompt_depths: PromptDepth[>..] = [],
    prompt_count: i64 = 0,
    has_fuel: bool = false,
    remaining_fuel: u64 = 0,
    pending_boundary_charged: bool = false,
    memory_lengths: u64[>..] = [],
    memory_prefixes: u8[>..] = [],
    globals: DiagnosticValue[>..] = [],
    table_prefixes: DiagnosticValue[>..] = [],
    table_prefix_lengths: i64[>..] = [],
    active_root_groups: i64 = 0,
    published_value_count: i64 = 0,
    truncated: bool = false,
}

struct CursorRequest {
    pending: bool = false,
    addr: u32 = 0,
    generation: u64 = 0,
    pc: i64 = 0,
    skip: i64 = 0,
}
