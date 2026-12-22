namespace wrt;

import std;
import dictionary;
import types.error;
import types.features;
import types.types;
import decode.module;
import runtime.pool_limits;

// Engine and Store identities share one sequence, as in the Rust runtime. The native bootstrap runs
// this code on one host thread.
var next_runtime_id: u64 = 1;

struct CanonicalTypeId {
    engine: u64,
    index: u32,
}

struct CanonicalGroup {
    key_start: i64,
    key_len: i64,
    first: u32,
    next: i64,
}

// ---- Multi-module validated pool (flat arenas) ----

// Optional hints borrow signatures, locals and handlers from the same
// module. Arena offsets stay valid when another module is compiled.
struct LabelPlan {
    source_pc: i64,
    params: i64,
    results: i64,
    handlers_start: i64,
    handlers_len: i64,
}

struct FunctionPlan {
    body: i64,
    type_index: i64,
    local_count: i64,
    stack_peak: i64,
    maximum_nesting: i64,
    locals_start: i64,
    labels_start: i64,
    labels_len: i64,
}

struct FunctionPlans {
    functions_start: i64,
    functions_len: i64,
    labels_start: i64,
    retained_bytes: i64,
    work: i64,
}

struct ModuleEntry {
    plan_index: i64 = -1,
    hint_offsets_start: i64 = -1,
    bytes_start: i64 = 0,
    bytes_len: i64 = 0,
    subtypes_start: i64 = 0,
    subtypes_len: i64 = 0,
    val_types_start: i64 = 0,
    val_types_len: i64 = 0,
    fields_start: i64 = 0,
    fields_len: i64 = 0,
    imports_start: i64 = 0,
    imports_len: i64 = 0,
    functions_start: i64 = 0,
    functions_len: i64 = 0,
    tables_start: i64 = 0,
    tables_len: i64 = 0,
    memories_start: i64 = 0,
    memories_len: i64 = 0,
    globals_start: i64 = 0,
    globals_len: i64 = 0,
    customs_start: i64 = 0,
    customs_len: i64 = 0,
    exports_start: i64 = 0,
    exports_len: i64 = 0,
    has_start: bool = false,
    start_func: u32 = 0,
    elements_start: i64 = 0,
    elements_len: i64 = 0,
    elem_exprs_start: i64 = 0,
    elem_exprs_len: i64 = 0,
    data_start: i64 = 0,
    data_len: i64 = 0,
    bodies_start: i64 = 0,
    bodies_len: i64 = 0,
    tags_start: i64 = 0,
    tags_len: i64 = 0,
    insns_start: i64 = 0,
    insns_len: i64 = 0,
    u32_pool_start: i64 = 0,
    catches_start: i64 = 0,
    resume_start: i64 = 0,
    locals_start: i64 = 0,
    imported_funcs: u32 = 0,
    imported_tables: u32 = 0,
    imported_memories: u32 = 0,
    imported_globals: u32 = 0,
    imported_tags: u32 = 0,
}

// Copies share the immutable definitions in the originating Engine.
struct ModuleHandle {
    pool: u64 = 0,
    index: i64 = -1,
}

// Body-relative PCs. Wasm body lengths are bounded by their u32 byte size,
// which also includes at least one byte for the locals vector.
struct ControlEntry {
    end: u32 = 0xffffffff,
    other: u32 = 0xffffffff,
}

// One entry per source PC in warmed Decoded bodies. The three operands
// hold indices, a split 64-bit immediate, or the end, else and arity.
struct LoweredOp {
    opcode: u16 = 0,
    form: u8 = 0,
    span: u8 = 1,
    a: u32 = 0,
    b: u32 = 0,
    c: u32 = 0,
}

root struct Engine {
    // Workers can import memory under a shared engine ID, but each has
    // its own module pool. Keep its original identity for module handles.
    module_pool_id: u64 = 0,
    // A module worker may also use one handle from its parent. Its own
    // newly compiled modules always have a distinct pool identity.
    borrowed_module: ModuleHandle = ModuleHandle {},
    config: wtype::Config = wtype::Config {},
    modules: ModuleEntry[>..] = [],
    pool: wdec::Module&,
    pool_limits: PoolModuleLimits = PoolModuleLimits {},
    hint_offsets: u32[>..] = [],
    lowered: LoweredOp[>..] = [],
    controls: ControlEntry[>..] = [],
    plans: FunctionPlans[>..] = [],
    function_plans: FunctionPlan[>..] = [],
    label_plans: LabelPlan[>..] = [],

    // canonical_ids parallels pool.subtypes. The registry only retains
    // one key and one range of identities per distinct recursion group.
    engine_id: u64 = 0,
    canonical_ids: u32[>..] = [],
    canonical_parents: i64[>..] = [],
    canonical_groups: CanonicalGroup[>..] = [],
    canonical_keys: u8[>..] = [],
    canonical_buckets: i64[>..] = [],
    canonical_bytes: i64 = 0,

    // Fast register-bytecode tier (compiled on demand per module/body)
    block_costs: dictionary<u64,u64> = dictionary<u64,u64> {},
    fast_loops: dictionary<u64,FastLoop> = dictionary<u64,FastLoop> {},
    fast_code: u64[>..] = [],
    fast_consts: u64[>..] = [],
    fast_const_map: dictionary<u64,i64> = dictionary<u64,i64> {},
    fast_body_order: i64[>..] = [],
    fast_fns: FastFunction[>..] = [],
    fast_calls: dictionary<u64,i64> = dictionary<u64,i64> {}, // return PC to Wasm call site
    field_runs: u8[>..] = [],
}

// Keep stack/label call-tree bounds in one fixed array rather than extra
// struct fields so goosew's type checker stays linear on large Engine graphs.
const FB_MAX_STACK: i64 = 0;
const FB_MAX_LABELS: i64 = 1;
const FB_TREE_STACK: i64 = 2;
const FB_TREE_LABELS: i64 = 3;
const FB_EDGE_STACK: i64 = 4;
const FB_NODE_STACK: i64 = 5;
const FB_EDGE_LABELS: i64 = 6;
const FB_NODE_LABELS: i64 = 7;

struct FastLoop {
    entry: i64 = -1,
    uses_memory: bool = false,
    has_calls: bool = false,
    bounds: i64[8] = [0, 0, 0, 0, 0, 0, 0, 0],
}

struct FastFunction {
    field_start: i64 = -1,
    may_defer: bool = false, // this function or a callee can leave register execution
    uses_memory: bool = false,
    heat: i64 = 0,
    lower_start: i64 = -1,
    control_start: i64 = -1,
    entry: i64 = -1, // -1 uncompiled, -2 ineligible
    nregs: i64 = 0,
    nparams: i64 = 0,
    nlocals: i64 = 0,
    nresults: i64 = 0,
    bounds: i64[8] = [0, 0, 0, 0, 0, 0, 0, 0],
    res_kind: u8 = 0,
    has_v128: bool = false,
    needs_zero: bool = false,
    register_candidate: bool = false,
    has_entry_tail: bool = false,
    i32_locals: bool = false,
}

// Match the feature set of the default Rust library. The adaptive paths
// inside Decoded are implementation details, not separately selected modes.
enum ExecutionPolicy {
    Decoded,
    Reference,
    Compact,
    Register,
    Experimental,
    Native,
    Portable,
}

fn execution_policy(eng: const Engine&) -> ExecutionPolicy {
    let _ = eng;
    return ExecutionPolicy.Decoded;
}

fn policy_name(policy: ExecutionPolicy) -> const u8[:] {
    match policy {
        Decoded => "Decoded",
        Reference => "Reference",
        Compact => "Compact",
        Register => "Register",
        Experimental => "Experimental",
        Native => "Native",
        Portable => "Portable",
    }
}

fn engine_init_with_policy(eng: Engine&, cfg: wtype::Config, policy: ExecutionPolicy) -> wtype::Error {
    if policy != ExecutionPolicy.Decoded && policy != ExecutionPolicy.Portable {
        var msg: u8[>..] = "unavailable execution policy: ";
        msg.append(policy_name(policy));
        return wtype::err_new(wtype::ErrorKind.DisabledFeature,msg);
    }
    return engine_init(eng,cfg);
}

fn engine_init(eng: Engine&, cfg: wtype::Config) -> wtype::Error {
    let ef = wtype::features_validate(cfg.features);
    if !wtype::err_is_ok(ef) { return ef; }
    if eng.engine_id == 0 {
        eng.engine_id = next_runtime_id;
        eng.module_pool_id = next_runtime_id;
        next_runtime_id += 1;
    }
    eng.config = cfg;
    return wtype::err_ok();
}
