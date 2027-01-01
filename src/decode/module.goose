namespace wdec;

import std;
import types.types;

// Atomic loads through cmpxchg (0x10..0x4e) repeat seven variants:
// i32, i64, i32/8, i32/16, i64/8, i64/16, i64/32. The width of
// the access need not be the width of the stack operand.
fn atomic_align_log2(sub: u16) -> u32 {
    if sub < 16 { return if sub == 2 { 3 } else { 2 }; } // wait64 vs wait32/notify
    let sizes: u32[7] = [2,3,0,1,0,1,2];
    return sizes[(sub - 16) % 7];
}

fn atomic_value_is_i64(sub: u16) -> bool {
    let variant = (sub - 16) % 7;
    return variant == 1 || variant >= 4;
}

// Immediate kind tags for Instruction
let IMM_NONE: u8 = 0;
let IMM_INDEX: u8 = 1;
let IMM_PAIR: u8 = 2;
let IMM_BLOCK: u8 = 3;
let IMM_BLOCK_TYPE: u8 = 4;
let IMM_BR_TABLE: u8 = 5;
let IMM_MEMARG: u8 = 6;
let IMM_MEMLANE: u8 = 7;
let IMM_I32: u8 = 8;
let IMM_I64: u8 = 9;
let IMM_F32: u8 = 10;
let IMM_F64: u8 = 11;
let IMM_TYPES: u8 = 12;
let IMM_HEAP: u8 = 13;
let IMM_BYTES16: u8 = 14;
let IMM_CAST: u8 = 15;
let IMM_TRY_TABLE: u8 = 16;
let IMM_RESUME: u8 = 17;

struct Instruction {
    opcode: u16 = 0,
    imm_kind: u8 = 0,
    aux: u8 = 0,
    a: u32 = 0,
    b: u32 = 0,
    // Type immediates are mutually exclusive with memory and SIMD operands.
    // Share their index slots to keep scalar instructions compact. A cast
    // also needs a label in a and flags in aux. try_table needs both pools.
    heap_kind: wtype::HeapKind = wtype::HeapKind.Func,
    cast_kind: wtype::HeapKind = wtype::HeapKind.Func,
    nullable: bool = false,
    fine: u8 = 0,          // with an execution count in aux, more of its digits
    u64_val: u64 = 0,
    u64_val2: u64 = 0,
}

// Branch tables, typed selects, catches and resume handlers never use
// a second SIMD word or a cast target. Pack pool_start (low 32 bits)
// and pool_len (high 32 bits) into u64_val2 so Instruction stays 32 B.
fn set_pool(ins: Instruction&, start: i64, len: i64) {
    ins.u64_val2 = ((len as u64) << 32) | ((start as u64) & 0xFFFFFFFF);
}

fn set_pool_start(ins: Instruction&, start: i64) {
    ins.u64_val2 = (ins.u64_val2 & 0xFFFFFFFF00000000) | ((start as u64) & 0xFFFFFFFF);
}

fn pool_start(ins: const Instruction&) -> i64 { (ins.u64_val2 & 0xFFFFFFFF) as i64 }

fn pool_len(ins: const Instruction&) -> i64 { (ins.u64_val2 >> 32) as i64 }

fn set_heap(ins: Instruction&, h: wtype::HeapType) {
    ins.heap_kind = h.kind;
    ins.b = h.idx;
}

fn heap_immediate(ins: const Instruction&) -> wtype::HeapType {
    return wtype::HeapType { kind: ins.heap_kind, idx: ins.b };
}

fn set_cast_target(ins: Instruction&, h: wtype::HeapType) {
    ins.cast_kind = h.kind;
    ins.u64_val2 = h.idx;
}

fn cast_target(ins: const Instruction&) -> wtype::HeapType {
    return wtype::HeapType { kind: ins.cast_kind, idx: ins.u64_val2 as u32 };
}

// Only 0x63/0x64 use this explicit block type form. Other block types
// retain their signed type code or function type index in u64_val.
fn set_block_ref(ins: Instruction&, rt: wtype::RefType) {
    set_heap(ins, rt.heap);
    ins.nullable = rt.nullable;
}

fn block_ref_type(ins: const Instruction&) -> wtype::ValType {
    return wtype::vt_ref(wtype::RefType { nullable: ins.nullable, heap: heap_immediate(ins) });
}

struct CatchRec {
    kind: u8 = 0,      // 0=catch, 1=catch_ref, 2=catch_all, 3=catch_all_ref
    has_tag: bool = false,
    tag: u32 = 0,
    label: u32 = 0,
}

struct ResumeHandlerRec {
    tag: u32 = 0,
    is_switch: bool = false,
    label: u32 = 0,
}

struct CustomSectionRec {
    name: wtype::Span = wtype::Span {},
    data: wtype::Span = wtype::Span {},
}

enum ImportKindTag {
    Func,
    ExactFunc,
    Table,
    Memory,
    Global,
    Tag,
}

struct ImportRec {
    module_span: wtype::Span = wtype::Span {},
    name_span: wtype::Span = wtype::Span {},
    kind: ImportKindTag = ImportKindTag.Func,
    type_idx: u32 = 0,
    table_type: wtype::TableType = wtype::TableType {},
    mem_type: wtype::MemoryType = wtype::MemoryType {},
    global_type: wtype::GlobalType = wtype::GlobalType {},
    tag_type: wtype::TagType = wtype::TagType {},
}

struct ExportRec {
    name: wtype::Span = wtype::Span {},
    kind: wtype::ExternalKind = wtype::ExternalKind.Func,
    index: u32 = 0,
}

struct ExprSpan {
    start: i64 = 0,
    len: i64 = 0,
}

struct TableDefRec {
    ty: wtype::TableType = wtype::TableType {},
    has_init: bool = false,
    init: ExprSpan = ExprSpan {},
}

struct GlobalDefRec {
    ty: wtype::GlobalType = wtype::GlobalType {},
    init: ExprSpan = ExprSpan {},
}

enum SegmentModeKind {
    Passive,
    Active,
    Declarative,
}

struct DataRec {
    mode: SegmentModeKind = SegmentModeKind.Passive,
    mem_idx: u32 = 0,
    offset_expr: ExprSpan = ExprSpan {},
    bytes: wtype::Span = wtype::Span {},
}

struct ElementRec {
    function_indices: bool = false,
    mode: SegmentModeKind = SegmentModeKind.Passive,
    table_idx: u32 = 0,
    offset_expr: ExprSpan = ExprSpan {},
    ref_type: wtype::RefType = wtype::RefType {},
    // items stored in m.elem_exprs[items_start..items_start + items_len]
    items_start: i64 = 0,
    items_len: i64 = 0,
}

// Typed operand layout just before a call or allocation. Offsets count
// eight-byte words from the top. Locals are shared by all sites in a body.
struct RootMap {
    instruction: i64,
    words: u32,
    start: i64,
    end: i64,
}

struct FunctionBodyRec {
    locals_start: i64 = 0,
    locals_len: i64 = 0,
    insns_start: i64 = 0,
    insns_len: i64 = 0,
    body_span: wtype::Span = wtype::Span {},
    // Recorded by runtime and codegen validation. Counts are Wasm values and frames.
    stack_peak: i64 = 0,
    maximum_nesting: i64 = 0,
    // Codegen needs a saved block height if a taken edge discards operands.
    needs_stack_restore: bool = false,
    // Set if an explicit `return` executes with extra operands below the results.
    has_deep_return: bool = false,
}

struct BranchHintRec {
    function: u32 = 0,
    instruction_offset: u32 = 0,
    absolute_offset: i64 = 0,
    likely: bool = false,
}

root struct BranchHints {
    hints: BranchHintRec[>..] = [],
    ignored_sections: i64 = 0,
    diag_starts: i64[>..] = [],
    diag_ends: i64[>..] = [],
    diag_bytes: u8[>..] = [],
}

// Retained while streaming bodies so that section and body costs add up.
// Budget failures are reported after checking the entire binary syntax.
struct DecodeBudget {
    instructions: i64 = 0,
    immediates: i64 = 0,
    element_items: u64 = 0,
    over_instructions: bool = false,
    over_locals: bool = false,
    over_total_locals: bool = false,
    over_declarations: bool = false,
    over_group: bool = false,
}

root struct Module {
    budget: DecodeBudget = DecodeBudget {},
    bytes: u8[>..] = [],
    customs: CustomSectionRec[>..] = [],
    subtypes: wtype::SubTypeRec[>..] = [],
    type_groups: wtype::TypeGroupRec[>..] = [],
    val_types: wtype::ValType[>..] = [],
    fields: wtype::FieldType[>..] = [],
    imports: ImportRec[>..] = [],
    functions: u32[>..] = [],
    tables: TableDefRec[>..] = [],
    memories: wtype::MemoryType[>..] = [],
    globals: GlobalDefRec[>..] = [],
    exports: ExportRec[>..] = [],
    has_start: bool = false,
    start_func: u32 = 0,
    elements: ElementRec[>..] = [],
    elem_exprs: ExprSpan[>..] = [],
    data: DataRec[>..] = [],
    bodies: FunctionBodyRec[>..] = [],
    tags: wtype::TagType[>..] = [],
    has_data_count: bool = false,
    data_count: u32 = 0,
    saw_data_count_op: bool = false,
    saw_cont_op: bool = false,
    saw_gc_op: bool = false,
    saw_host_tail: bool = false,
    // Native programs only: decode `return_call import` as `call import; return`.
    // An import has no Wasm frame to replace, and one such tail call would
    // otherwise force every function to give up callee-saved registers.
    split_host_tail: bool = false,

    // Flat instruction & auxiliary pools
    insns: Instruction[>..] = [],
    insn_offsets: u32[>..] = [],
    u32_pool: u32[>..] = [],
    catches: CatchRec[>..] = [],
    resume_handlers: ResumeHandlerRec[>..] = [],
    local_types: wtype::ValType[>..] = [],
    // Whether drop and select carry the width of their operands in `aux`.
    // validate_for_codegen sets it, and native code is wrong without it.
    widths_known: bool = false,
    root_maps_complete: bool = false,
    root_maps: RootMap[>..] = [],
    root_words: u32[>..] = [],

    // Declaration positions grouped by Wasm index space. Empty for identity order.
    import_order: u32[>..] = [],
    imported_funcs: u32 = 0,
    imported_tables: u32 = 0,
    imported_memories: u32 = 0,
    imported_globals: u32 = 0,
    imported_tags: u32 = 0,
}

fn mod_slice(m: const Module&, sp: wtype::Span) -> const u8[:] {
    m.bytes[sp.start..sp.end]
}

// Keep imports in declaration order for linking. A single directory maps each
// kind's local index back to the original record, including compact imports.
fn index_imports(m: Module&) {
    if m.imported_funcs == m.imports.len { return; }
    var func: u32 = 0;
    var table = m.imported_funcs;
    var memory = table + m.imported_tables;
    var global = memory + m.imported_memories;
    var tag = global + m.imported_globals;
    m.import_order.resize(m.imports.len, 0);
    for imp,i in m.imports {
        match imp.kind {
            Func => { m.import_order[func] = i as u32; func += 1; },
            ExactFunc => { m.import_order[func] = i as u32; func += 1; },
            Table => { m.import_order[table] = i as u32; table += 1; },
            Memory => { m.import_order[memory] = i as u32; memory += 1; },
            Global => { m.import_order[global] = i as u32; global += 1; },
            Tag => { m.import_order[tag] = i as u32; tag += 1; },
        }
    }
}

fn func_import(m: const Module&, index: u32) -> u32 {
    if m.import_order.len == 0 { return index; }
    return m.import_order[index];
}

fn mod_func_type_idx(m: const Module&, func_idx: u32) -> u32, bool {
    if func_idx < m.imported_funcs {
        let pos = func_import(m, func_idx);
        return m.imports[pos].type_idx, true;
    }
    let local: i64 = func_idx - m.imported_funcs;
    if local < 0 || local >= m.functions.len {
        return 0, false;
    }
    return m.functions[local], true;
}

fn mod_table_type(m: const Module&, table_idx: u32) -> wtype::TableType, bool {
    if table_idx < m.imported_tables {
        let pos = m.import_order[m.imported_funcs + table_idx];
        return m.imports[pos].table_type, true;
    }
    let local: i64 = table_idx - m.imported_tables;
    if local < 0 || local >= m.tables.len {
        return wtype::TableType {}, false;
    }
    return m.tables[local].ty, true;
}

fn mod_memory_type(m: const Module&, mem_idx: u32) -> wtype::MemoryType, bool {
    if mem_idx < m.imported_memories {
        let pos = m.import_order[m.imported_funcs + m.imported_tables + mem_idx];
        return m.imports[pos].mem_type, true;
    }
    let local: i64 = mem_idx - m.imported_memories;
    if local < 0 || local >= m.memories.len {
        return wtype::MemoryType {}, false;
    }
    return m.memories[local], true;
}

fn mod_global_type(m: const Module&, glob_idx: u32) -> wtype::GlobalType, bool {
    if glob_idx < m.imported_globals {
        let pos = m.import_order[m.import_order.len - m.imported_tags - m.imported_globals + glob_idx];
        return m.imports[pos].global_type, true;
    }
    let local: i64 = glob_idx - m.imported_globals;
    if local < 0 || local >= m.globals.len {
        return wtype::GlobalType {}, false;
    }
    return m.globals[local].ty, true;
}

fn mod_tag_type(m: const Module&, tag_idx: u32) -> wtype::TagType, bool {
    if tag_idx < m.imported_tags {
        let pos = m.import_order[m.import_order.len - m.imported_tags + tag_idx];
        return m.imports[pos].tag_type, true;
    }
    let local: i64 = tag_idx - m.imported_tags;
    if local < 0 || local >= m.tags.len {
        return wtype::TagType {}, false;
    }
    return m.tags[local], true;
}

fn mod_total_funcs(m: const Module&) -> u32 {
    m.imported_funcs + (m.functions.len as u32)
}

fn mod_total_tables(m: const Module&) -> u32 {
    m.imported_tables + (m.tables.len as u32)
}

fn mod_total_memories(m: const Module&) -> u32 {
    m.imported_memories + (m.memories.len as u32)
}

fn mod_total_globals(m: const Module&) -> u32 {
    m.imported_globals + (m.globals.len as u32)
}

fn mod_total_tags(m: const Module&) -> u32 {
    m.imported_tags + (m.tags.len as u32)
}

// Classify operations with only vector inputs and a vector output. The
// decoder maps the relaxed subopcodes 256..275 to 0xFA00..0xFA13.
fn simd_unary(op: u16) -> bool {
    if op < 0xFD00 { return op >= 0xFA01 && op <= 0xFA04; }
    let sub = op & 0xFF;
    return sub == 77 || (sub >= 94 && sub <= 98) || (sub >= 103 && sub <= 106)
        || sub == 116 || sub == 117 || sub == 122 || (sub >= 124 && sub <= 129)
        || (sub >= 135 && sub <= 138) || sub == 148 || sub == 160 || sub == 161
        || (sub >= 167 && sub <= 170) || sub == 192 || sub == 193 || (sub >= 199 && sub <= 202)
        || sub == 224 || sub == 225 || sub == 227 || sub == 236 || sub == 237 || sub == 239
        || sub >= 248;
}

fn simd_ternary(op: u16) -> bool {
    op == 0xFD52 || (op >= 0xFA05 && op <= 0xFA0C) || op == 0xFA13
}
