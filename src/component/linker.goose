namespace wcomp;

import std;
import runtime.store;
import aot.store_elf;
import wasi.store_machine;
import wasi.reactor;
import wasi.store_cont;
import wasi.store_collect;
import types.types;
import component.error;
import component.resource;
import component.semver;
import component.reader;
import component.sections;
import component.scope;
import component.validation_canon;

// Component primitive types have their wire opcode as ID. Zero denotes
// no result. Structured types are interned in the linker's own arena.
let BOOL: i64 = 0x7f;
let S8: i64 = 0x7e;
let U8: i64 = 0x7d;
let S16: i64 = 0x7c;
let U16: i64 = 0x7b;
let S32: i64 = 0x7a;
let U32: i64 = 0x79;
let S64: i64 = 0x78;
let U64: i64 = 0x77;
let F32: i64 = 0x76;
let F64: i64 = 0x75;
let CHAR: i64 = 0x74;
let ERROR_CONTEXT: i64 = 0x64;
let STRING: i64 = 0x73;

struct ComponentVal {
    ty: i64 = 0,
    bits: u64 = 0,
    length: i64 = 0,
    // Index into the instance's temporary children for aggregates.
    // Flags use bits up to 32 labels, then length U32 children, low word first.
    first: i64 = -1,
    // Set only by a cooperative host that wants to be polled again.
    pending: bool = false,
}

struct AbiLayout {
    size: i64 = 0,
    alignment: i64 = 1,
    flat: i64 = 0,
    payload: i64 = 0,
}

struct RuntimeType {
    tag: u8,
    first: i64 = 0,
    end: i64 = 0,
    result: i64 = 0,
    declaration: i64 = -1,
    resource: u32 = 0,
}

struct TypeField {
    name: wtype::Span = wtype::Span {},
    ty: i64 = 0,
}

struct ComponentFunc {
    scope: i64 = 0,
    signature: i64,
    host: bool,
    address: u32,
    options: CanonOptions = CanonOptions {},
}

struct Binding {
    name: wtype::Span,
    group: i64,
    sort: u8,
    index: i64,
}

struct ComponentHostCall {
    // A host-backed stream requests input, drains output or closes its peer.
    channel: i64 = -1,
    returned: bool = false,
    interrupt: bool = false,
    requested: i64 = 0,
    id: u32,
    destructor: PendingDtor = PendingDtor {},
    poll: i64 = -1,
    // A pending host operation can return an opaque token in result.bits.
    token: u64 = 0,
}

struct ResourceBinding {
    id: u32,
    name: wtype::Span,
    destructor: ResourceDestructor,
}

struct Adapter {
    scope: i64 = 0,
    op: u8 = 1,
    inputs: i64 = 0,
    indirect_result: bool = false,
    result_kind: wtype::ValKind = wtype::ValKind.I32,
    address: u32,
    target: i64,
    options: CanonOptions,
}

// Parent at a cooperative guest-to-guest canonical boundary. The
// runtime keeps checked stack prefixes and each native module's stack
// in place. A child only owns the suffix above these watermarks.
struct ParkedLift {
    stack: i64 = 0,
    frames: i64 = 0,
    locals: i64 = 0,
    labels: i64 = 0,
    active: i64 = -1,
    poll: wwasi::NativePoll = wwasi::NativePoll {},
    sync_lift: i64 = -1,
    sync_mark: i64 = 0,
    lower: PendingLower = PendingLower {},
}

struct PendingLower {
    child: bool = false,
    ready: bool = false,
    value: ComponentVal = ComponentVal {},
    adapter: i64 = -1,
    first: i64 = 0,
    mark: i64 = 0,
    bytes: i64 = 0,
    children: i64 = 0,
    retptr: u64 = 0,
    poll: i64 = 0,
    token: u64 = 0,
}

struct TaskFrame {
    callback: i64 = -1,
    scope: i64 = 0,
    callback_status: u32 = 0,
    callback_steps: i64 = 0,
    mark: i64 = 0,
    expected: i64 = 0,
    returned: bool = false,
    cancelled: bool = false,
    value: ComponentVal = ComponentVal {},
    slots: u32[2] = [0; 2],
}

struct Subtask {
    saved: SavedValue = SavedValue {},
    scheduled: bool = false,
    deadline: i64 = 0,
    scope: i64 = 0,
    handle: u32 = 0,
    set: u32 = 0,
    state: u32 = 0,
    result: ComponentVal = ComponentVal {},
}

struct AsyncScope {
    scope: i64,
    next: u64,
}

struct WaitEvent {
    scope: i64 = 0,
    code: u32 = 0,
    handle: u32 = 0,
    payload: u32 = 0,
    set: u32 = 0,
    channel: i64 = -1,
}

struct WaitTarget {
    options: CanonOptions = CanonOptions {},
    scope: i64 = 0,
    // Unit payloads need no memory. A read may still be waiting on a writer.
    pending: bool = false,
    set: u32 = 0,
    memory: i64 = -1,
    ptr: u64 = 0,
    count: i64 = 0,
}

struct AsyncObject {
    handle: u32 = 0,
    scope: i64 = 0,
    is_set: bool = false,
    start: i64 = 0,
    length: i64 = 0,
}

struct BufferWaker {
    token: u64,
    waker: wwasi::ReactorWaker,
}

struct SavedValue {
    first: i64 = 0,
    count: i64 = 0,
    bytes: i64 = 0,
    length: i64 = 0,
}

struct StreamItem {
    channel: i64,
    saved: SavedValue,
}

struct Channel {
    reader_scope: i64 = 0,
    writer_scope: i64 = 0,
    read: WaitTarget = WaitTarget {},
    write_set: u32 = 0,
    delivered: bool = false,
    reserved: bool = false,
    rendezvous: bool = false,
    capacity: i64 = 65536, // stream items
    drop_hook: u32 = 0,
    staged_owner: u32 = 0, // original handle for cancellation of a staged own<T>
    staged: i64 = 0, // bytes or retained items after the readable slice
    ty: i64 = 0,
    reader: u32 = 0,
    writer: u32 = 0,
    first: i64 = 0,
    length: i64 = 0,
    ready: bool = false,
    consumed: bool = false,
    value: ComponentVal = ComponentVal {}, // inline scalar or retained root type
    saved: SavedValue = SavedValue {},
    host: u32 = 0,
    host_reads: bool = false,
    host_key: u64 = 0,
    completion: i64 = -1,
    forward: i64 = -1,
    held: bool = false,
}

// Group zero contains host definitions. Instantiation copies them so that
// one linker can be reused with multiple Stores. Each instance retains its
// own resolved types, core function addresses and interface export groups.
root struct ComponentLinker {
    store_bound: bool = false,
    names: u8[>..] = [],
    members: Binding[>..] = [],
    groups: i64 = 0,
    types: RuntimeType[>..] = [],
    layouts: AbiLayout[>..] = [],
    fields: TypeField[>..] = [],
    funcs: ComponentFunc[>..] = [],
    values: ComponentVal[>..] = [],
    resources: ResourceBinding[>..] = [],
}

// Each active canonical call owns one range of loans and transfers.
// Ownership changes become permanent when control passes to the callee.
// Loans remain active until it returns, including during reentrant calls.
struct Transfer {
    queue: i64 = -1,
    channel: i64 = -1,
    context: bool = false,
    scope: i64 = 0,
    ty: u32,
    owner: u32,
    handle: u32,
    owned: bool,
    resident: bool,
}

struct NativeModule {
    start: i64,
    base: i64,
    length: i64,
    elf: waot::StoreElf,
    types: i64,
    described: bool,
}

struct NativeTable {
    ptr: u64,
    ty: wtype::TableType,
}

struct NativeGlobal {
    cell: u64,
    ty: wtype::GlobalType,
    family: wtype::HeapKind,
}

struct NativeFrame {
    base: u64,
    floor: i64,
    hosts: i64,
    imports: u32,
    ready: bool,
}

struct NativeExport {
    index: i64,
    module_id: i64,
    func_index: u32,
    offset: u64,
    name: wtype::Span,
    handle: u32,
    trampoline: u64,
    record: u64,
    code: u64,
}

// Slots index this instance's stable exception records. The owner
// distinguishes unrelated Stores even if their tag IDs coincide.
struct NativeException {
    owner: u64 = 0,
    slot: i64 = -1,
}

struct NativeExceptionField {
    kind: wtype::ValKind,
    word: i64,
    managed: bool,
    canonical: i64,
}

struct NativeStructLayout {
    first: i64 = -1,
    count: i64 = 0,
}

struct NativeStructField {
    kind: wtype::ValKind,
    offset: u32,
    width: u8,
}

root struct ComponentInstance {
    context_imports: i64 = -1,
    context_exports: i64[>..] = [],
    context_engine: u64 = 0,
    context_next_image: i64 = 0,
    context_failed: bool = false,

    native_modules: NativeModule[>..] = [],
    native_funcs: NativeExport[>..] = [],
    native_data: u8[>..] = [],
    native_frames: u8[>..] = [],
    fiber_pool: wwasi::FiberPool = wwasi::FiberPool {},
    fiber_types: wwasi::FiberType[>..] = [],
    fiber_tags: wwasi::FiberTag[>..] = [],
    fiber_offsets: i32[>..] = [],
    fiber_stacks: wwasi::Fiber[>..] = [],
    fiber_handles: wwasi::FiberHandle[>..] = [],
    fiber_free_head: u64 = 0,
    fiber_bound: u8[>..] = [],
    native_ids: u32[>..] = [],
    native_descriptors: u8[>..] = [],
    native_overflow: i64 = 0,
    native_heap: i64 = 0,
    native_needs_heap: bool = false,
    native_continuations: bool = false,
    native_pins: u64[>..] = [],
    native_callers: wwasi::NativeCallers = wwasi::NativeCallers {},
    native_weak: wwasi::NativeWeakEdge[>..] = [],
    native_weak_limit: i64 = 0,
    native_structs: NativeStructLayout[>..] = [],
    native_fields: NativeStructField[>..] = [],
    gc_layouts: wwasi::HeapLayout[>..] = [],
    gc_tags: wwasi::HeapLayout[>..] = [],
    gc_fields: u32[>..] = [],
    gc_roots: wwasi::RootRange[>..] = [],
    gc_images: wwasi::TraceImage[>..] = [],
    gc_maps: u8[>..] = [],
    native_cursor: u64 = 0,
    native_limit: u64 = 0,
    native_heap_cap: i64 = 0,
    native_busy: bool[>..] = [],
    native_layouts: NativeFrame[>..] = [],
    native_tables: NativeTable[>..] = [],
    native_globals: NativeGlobal[>..] = [],
    native_tags: u32[>..] = [], // canonical signature by Store-wide tag ID
    native_tag_ends: i64[>..] = [],
    native_tag_fields: NativeExceptionField[>..] = [],
    exception_owner: u64 = 0,
    pending_exception: u64 = 0,
    exception_records: u64[>..] = [],
    native_active: i64 = -1,
    native_stack_base: i64 = 0,
    native_tail_bytes: i64 = 0,
    native_depth: i64 = 0,
    native_async_roots: i64 = 0,
    native_poll: wwasi::NativePoll = wwasi::NativePoll {},
    native_cross_calls: bool = false,
    native_pool: wwasi::NativePool&? = null,
    native_pool_store: u64 = 0,
    native_held: wwasi::NativeCounts = wwasi::NativeCounts {},
    native_memories: wwasi::NativeMemory[>..] = [],
    native_offsets: i64[>..] = [], // one start per published frame and a final end offset
    declaring_scope: i64 = 0,
    backpressure: u32 = 0,
    objects: AsyncObject[>..] = [],
    debug_bytes: u8[>..<] = [],
    events: WaitEvent[>..] = [],
    polling_children: bool = false,
    subtasks: Subtask[>..] = [],
    waiting: WaitTarget = WaitTarget {},
    cooperative: bool = false,
    observe_return: bool = false,
    wake_ns: i64 = -1,
    parked: bool = false,
    // A synchronous guest can wait for an asynchronous host import.
    // Its result still uses normal lifting and post-return processing.
    sync_lift: i64 = -1,
    sync_mark: i64 = 0,
    host_func: i64 = -1,
    host_poll: i64 = 0,
    host_token: u64 = 0,
    lower: PendingLower = PendingLower {},
    parents: ParkedLift[>..] = [],
    tasks: TaskFrame[>..] = [],
    sync_slots: u32[2] = [0; 2],
    channels: Channel[>..] = [],
    channel_bytes: u8[>..<] = [],
    stream_items: StreamItem[>..] = [],
    future_values: ComponentVal[>..<] = [],
    future_bytes: u8[>..<] = [],
    async_scopes: AsyncScope[>..] = [],
    live_handles: i64 = 0,
    buffered_items: i64 = 0,
    next_buffer_token: u64 = 1,
    buffer_wakers: BufferWaker[>..] = [],
    transfers: Transfer[>..] = [],
    pending_moves: Transfer[>..] = [],
    arguments: ComponentVal[>..] = [],
    children: ComponentVal[>..] = [],
    bytes: u8[>..] = [],
    limits: ComponentLimits = ComponentLimits {},
    bindings: ComponentLinker&,
    resources: ResourceTable&,
    store_id: u64 = 0,
    exports: i64 = -1,
    adapters: Adapter[>..] = [],
    call_depth: i64 = 0,
    may_leave: bool = true,
    error: ComponentError = ComponentError {},
}

fn link_error(msg: const u8[:]) -> ComponentError {
    return component_error(ComponentErrorKind.Link, msg);
}

fn canon_error(msg: const u8[:]) -> ComponentError {
    return component_error(ComponentErrorKind.CanonicalAbi, msg);
}

fn copy_linker(src: const ComponentLinker&, dst: ComponentLinker&) {
    dst.store_bound = src.store_bound;
    dst.groups = src.groups;
    dst.names.append(src.names);
    dst.members.append(src.members);
    dst.types.append(src.types);
    dst.layouts.append(src.layouts);
    dst.fields.append(src.fields);
    dst.funcs.append(src.funcs);
    dst.values.append(src.values);
    dst.resources.append(src.resources);
}

fn save_name(l: ComponentLinker&, text: const u8[:]) -> wtype::Span {
    let start = l.names.len;
    l.names.append(text);
    return wtype::Span { start: start, end: l.names.len };
}

fn core_external(member: Binding) -> wrt::ExternVal {
    var val = wrt::ExternVal { addr: member.index as u32, .. };
    if member.sort == CORE_TABLE { val.kind = wtype::ExternalKind.Table; }
    if member.sort == CORE_MEMORY { val.kind = wtype::ExternalKind.Memory; }
    if member.sort == CORE_GLOBAL { val.kind = wtype::ExternalKind.Global; }
    if member.sort == 0x84 { val.kind = wtype::ExternalKind.Tag; }
    return val;
}

fn member_name(l: const ComponentLinker&, id: i64) -> const u8[:] {
    let span = l.members[id].name;
    return l.names[span.start..span.end];
}

fn binding_index(l: const ComponentLinker&, group: i64, name: const u8[:], sort: u8, versions: bool = true) -> i64 {
    let fallback = versions && split_at(name, '@') < name.len;
    var best: i64 = -1;
    for i in l.members.len {
        let b = l.members[i];
        if b.group != group || (sort != 0 && b.sort != sort) { continue; }
        let key = member_name(l, i);
        if key == name { return i; }
        if fallback && wit_candidate(name, key, if best < 0 { "" } else { member_name(l, best) }) { best = i; }
    }
    return best;
}

fn new_bag(l: ComponentLinker&) -> i64 {
    l.groups += 1;
    return l.groups;
}

fn bind_member(l: ComponentLinker&, group: i64, name: const u8[:], sort: u8, index: i64) {
    let span = save_name(l, name);
    l.members.push(Binding { name: span, group: group, sort: sort, index: index });
}

fn linker_instance(l: ComponentLinker&, parent: i64, name: const u8[:]) -> i64 {
    let existing = binding_index(l, parent, name, 0, false);
    if existing >= 0 {
        if l.members[existing].sort != 5 { return -1; }
        return l.members[existing].index;
    }
    let group = new_bag(l);
    bind_member(l, parent, name, 5, group);
    return group;
}

// Preserve all labels for diagnostics. Function imports ignore parameter
// labels in compatible_signature, while records and variants require them.
fn intern_type(l: ComponentLinker&, ty: RuntimeType) -> i64 {
    for i in l.types.len {
        let old = l.types[i];
        if old.tag != ty.tag || old.end-old.first != ty.end-ty.first || old.result != ty.result
            || old.resource != ty.resource || old.declaration != ty.declaration { continue; }
        var same = true;
        for j in ty.end-ty.first {
            let a = l.fields[old.first+j];
            let b = l.fields[ty.first+j];
            if a.ty != b.ty || l.names[a.name.start..a.name.end] != l.names[b.name.start..b.name.end] {
                same = false;
                break;
            }
        }
        if same {
            if ty.end > ty.first { l.fields.resize(ty.first, TypeField {}); }
            return 128+i;
        }
    }
    let layout = compute_layout(l, ty);
    l.types.push(ty);
    l.layouts.push(layout);
    return 127+l.types.len;
}

fn function_type(l: ComponentLinker&, params: const i64[:], result: i64, asynchronous: bool = false,
    labels: const u8[:][:] = []) -> i64 {
    let start = l.fields.len;
    for i in params.len {
        var label = wtype::Span {};
        if i < labels.len { label = save_name(l, labels[i]); }
        l.fields.push(TypeField { name: label, ty: params[i] });
    }
    return intern_type(l, RuntimeType { tag: if asynchronous { 0x43 } else { 0x40 },
        first: start, end: l.fields.len, result: result, .. });
}

fn linker_func(l: ComponentLinker&, group: i64, name: const u8[:], params: const i64[:], result: i64,
    callback: u32, asynchronous: bool = false, labels: const u8[:][:] = []) -> ComponentError {
    if group < 0 || group > l.groups { return link_error("unknown parent instance"); }
    if binding_index(l, group, name, 0, false) >= 0 { return link_error("duplicate component definition"); }
    if labels.len != 0 && labels.len != params.len { return link_error("wrong number of parameter names"); }
    let sig = function_type(l, params, result, asynchronous, labels);
    bind_member(l, group, name, 1, l.funcs.len);
    l.funcs.push(ComponentFunc { signature: sig, address: callback, host: true, .. });
    return ComponentError {};
}

fn get_func(inst: const ComponentInstance&, name: const u8[:], interface: const u8[:] = "") -> i64, ComponentError {
    var msg: u8[>..] = [];
    var group = inst.exports;
    if group < 0 { return -1, link_error("component instance is not initialized"); }
    if interface.len > 0 {
        let idx = binding_index(inst.bindings, group, interface, 5);
        if idx < 0 {
            format(msg, "unknown exported instance '", interface, "'");
            return -1, link_error(msg);
        }
        group = inst.bindings.members[idx].index;
    }
    let id = binding_index(inst.bindings, group, name, 1);
    if id >= 0 { return inst.bindings.members[id].index, ComponentError {}; }
    if interface.len > 0 { format(msg, "unknown function '", name, "' on exported interface '", interface, "'"); }
    else { format(msg, "unknown exported function '", name, "'"); }
    return -1, link_error(msg);
}

// Type IDs for structured arguments come from this instance's linker.
// Resolve once and reuse the checked ID with invoke_component.
fn get_typed_func(inst: const ComponentInstance&, name: const u8[:], params: const i64[:], result: i64,
    interface: const u8[:] = "") -> i64, ComponentError {
    let id, e = get_func(inst, name, interface);
    if e.kind != ComponentErrorKind.None { return -1, e; }
    let sig = inst.bindings.types[inst.bindings.funcs[id].signature-128];
    if sig.end-sig.first != params.len || sig.result != result {
        return -1, link_error("component function signature mismatch");
    }
    for i in params.len {
        if params[i] != inst.bindings.fields[sig.first+i].ty {
            return -1, link_error("component function parameter type mismatch");
        }
    }
    return id, ComponentError {};
}

fn linker_resource(l: ComponentLinker&, group: i64, name: const u8[:], id: u32,
    destructor: ResourceDestructor = ResourceDestructor {}) -> ComponentError {
    if group < 0 || group > l.groups { return link_error("unknown parent instance"); }
    if binding_index(l, group, name, 0, false) >= 0 { return link_error("duplicate component definition"); }
    let ty = intern_type(l, RuntimeType { tag: 0x3f, resource: id, .. });
    bind_member(l, group, name, 3, ty);
    l.resources.push(ResourceBinding { id: id, name: l.members[l.members.len-1].name, destructor: destructor });
    return ComponentError {};
}

fn handle_type(l: ComponentLinker&, resource: u32, owned: bool) -> i64 {
    return intern_type(l, RuntimeType { tag: if owned { 0x69 } else { 0x68 }, resource: resource, .. });
}

fn align_to(n: i64, alignment: i64) -> i64 {
    return (n+alignment-1) & (0-alignment);
}

fn abi_layout(l: const ComponentLinker&, ty: i64) -> AbiLayout {
    if ty >= 128 && ty-128 < l.layouts.len { return l.layouts[ty-128]; }
    if ty == 0 { return AbiLayout {}; }
    if ty == STRING { return AbiLayout { size: 8, alignment: 4, flat: 2, .. }; }
    let size: i64 = if ty >= U8 { 1 } else if ty >= U16 { 2 }
        else if ty == F64 || ty == U64 || ty == S64 { 8 } else { 4 };
    return AbiLayout { size: size, alignment: size, flat: 1, .. };
}

fn discriminant_size(count: i64) -> i64 {
    return if count <= 256 { 1 } else if count <= 65536 { 2 } else { 4 };
}

// Children are interned before their parents. Cache layouts once per
// structural type so repeated references never expand a type tree.
fn compute_layout(l: const ComponentLinker&, ty: RuntimeType) -> AbiLayout {
    let count = ty.end-ty.first;
    if ty.tag == 0x70 { return AbiLayout { size: 8, alignment: 4, flat: 2, .. }; }
    if ty.tag == 0x6e {
        let words = (count+31)/32;
        let size: i64 = if count <= 8 { 1 } else if count <= 16 { 2 } else { words*4 };
        return AbiLayout { size: size, alignment: if size < 4 { size } else { 4 }, flat: words, .. };
    }
    let variant = ty.tag == 0x71 || ty.tag == 0x6a || ty.tag == 0x6b || ty.tag == 0x6d;
    // Function arguments spill to the same aligned layout as a tuple.
    if !variant && ty.tag != 0x72 && ty.tag != 0x6f && ty.tag != 0x40 && ty.tag != 0x43 {
        return AbiLayout { size: 4, alignment: 4, flat: 1, .. };
    }
    var out = AbiLayout {};
    for i in ty.first..ty.end {
        let child = abi_layout(l, l.fields[i].ty);
        if child.alignment > out.alignment { out.alignment = child.alignment; }
        if variant {
            if child.size > out.size { out.size = child.size; }
            if child.flat > out.flat { out.flat = child.flat; }
        } else {
            if out.size <= 4294967295 { out.size = align_to(out.size, child.alignment)+child.size; }
            if out.flat <= 4294967295 { out.flat += child.flat; }
        }
    }
    if variant {
        let tag = discriminant_size(count);
        out.payload = align_to(tag, out.alignment);
        if tag > out.alignment { out.alignment = tag; }
        out.size += out.payload;
        out.flat += 1;
    }
    out.size = align_to(out.size, out.alignment);
    return out;
}

fn byte_list(l: const ComponentLinker&, ty: i64) -> bool {
    if ty < 128 || ty-128 >= l.types.len { return false; }
    let t = l.types[ty-128];
    return t.tag == 0x70 && t.end-t.first == 1 && l.fields[t.first].ty == U8;
}

fn discriminants(l: const ComponentLinker&, ty: i64) -> i64 {
    if ty < 128 || ty-128 >= l.types.len { return 0; }
    let t = l.types[ty-128];
    if t.tag == 0x6a || t.tag == 0x6b { return 2; }
    if t.tag == 0x71 || t.tag == 0x6d { return t.end-t.first; }
    return 0;
}

fn flag_count(l: const ComponentLinker&, ty: i64) -> i64 {
    if ty < 128 || ty-128 >= l.types.len { return 0; }
    let t = l.types[ty-128];
    return if t.tag == 0x6e { t.end-t.first } else { 0 };
}

fn channel_type(l: const ComponentLinker&, ty: i64) -> bool {
    if ty < 128 || ty-128 >= l.types.len { return false; }
    let tag = l.types[ty-128].tag;
    return tag == 0x65 || tag == 0x66;
}

fn runtime_valtype(v: const CompState&, raw: i64) -> i64 {
    if raw < 0 { return raw+128; }
    return lookup(v, 3, raw);
}

fn runtime_fields(l: ComponentLinker&, v: const CompState&, c: const Component&, first: i64, end: i64, tag: u8, result: i64 = 0) -> i64 {
    let start = l.fields.len;
    for i in first..end {
        let f = c.fields[i];
        let name = save_name(l, comp_name(c, f.name));
        l.fields.push(TypeField { name: name, ty: runtime_valtype(v, f.value) });
    }
    return intern_type(l, RuntimeType { tag: tag, first: start, end: l.fields.len, result: result, .. });
}
