namespace waot;

import std;
import aot.compile_error;
import types.error;
import types.features;
import types.types;
import aot.store_layout;
import aot.store_inline;
import aot.store_incremental;
import aot.store_startup;
import aot.store_outline;
import decode.module;
import decode.decoder;
import validate.validator;
import aot.x64_asm;
import aot.x64_vreg;
import aot.x64_codegen;
import aot.library;
import aot.pgo;
import aot.store_calls;
import aot.store_gc;
import aot.store_cont;
import aot.store_tables;
import aot.store_segments;
import aot.store_encode;
import aot.store_object;
import aot.store_dwarf;
import aot.serialized;
import runtime.digest;
import runtime.budget;
import runtime.store;

// A validated integer constant expression can use earlier immutable
// globals. Track dependencies in declaration order so a long chain of
// global.get instructions takes one pass, even with many segments.
fn store_needs_import(m: const wdec::Module&, expr: wdec::ExprSpan, dependent: const bool[:]) -> bool {
    for i in expr.start..expr.start+expr.len {
        let ins = m.insns[i];
        if ins.opcode == 0x23 && dependent[ins.a] { return true; }
    }
    return false;
}

fn store_check_offsets(m: const wdec::Module&, error: u8[>..]&) -> bool {
    if m.imported_globals == 0 || (m.elements.len == 0 && m.data.len == 0) { return true; }
    var dependent: bool[>..] = [];
    dependent.resize(m.imported_globals,true);
    for g in m.globals {
        let late = store_needs_import(m,g.init,dependent);
        dependent.push(late);
    }
    // The x64 Store compiler requires static offsets. Check in section
    // order before emitting code or choosing a fallback execution engine.
    for el in m.elements {
        if el.mode == wdec::SegmentModeKind.Active && store_needs_import(m,el.offset_expr,dependent) {
            error.append("wtime-aot x64 compile failed: x64: active element offset must be constant");
            return false;
        }
    }
    for d in m.data {
        if d.mode == wdec::SegmentModeKind.Active && store_needs_import(m,d.offset_expr,dependent) {
            error.append("wtime-aot x64 compile failed: x64: active data offset must be constant");
            return false;
        }
    }
    return true;
}

// The flat component entry buffer does not constrain calls between
// native functions. Budget declarations and their repeated use by
// imports and definitions separately, as in the Store ABI 5 compiler.
fn store_check_signatures(m: const wdec::Module&, error: u8[>..]&) -> bool {
    let limit: i64 = 16000000;
    var declared: i64 = 0;
    for ty in m.subtypes {
        if ty.comp_kind == wtype::CompositeKind.Func { declared += ty.len1+ty.len2; }
        else if ty.comp_kind == wtype::CompositeKind.Struct { declared += ty.len1; }
        else { declared += 1; }
    }
    if declared > limit {
        format(error,"wtime-aot x64 compile failed: x64: total type-section signature arity exceeds cap (",limit,")");
        return false;
    }
    var expanded: i64 = 0;
    for index in m.functions {
        let ty = m.subtypes[index];
        expanded += ty.len1+ty.len2;
    }
    for imp in m.imports {
        if imp.kind != wdec::ImportKindTag.Func { continue; }
        let ty = m.subtypes[imp.type_idx];
        expanded += ty.len1+ty.len2;
    }
    if expanded > limit {
        format(error,"wtime-aot x64 compile failed: x64: module expanded signature arity exceeds cap ",limit);
        return false;
    }
    return true;
}

fn store_supported(m: const wdec::Module&) -> bool {
    for ty,i in m.subtypes {
        if store_type_depth(m.subtypes,i) < 0 { return false; }
        if ty.comp_kind == wtype::CompositeKind.Struct {
            if ty.len1 > 4096 { return false; }
        }
    }
    for t in m.val_types {
        if store_value_type(t) == 255 { return false; }
    }
    for t in m.local_types {
        if store_value_type(t) == 255 { return false; }
    }
    for g in m.globals {
        if g.ty.value.kind == wtype::ValKind.V128 {
            let op = m.insns[g.init.start].opcode;
            if g.init.len != 2 || (op != 0xfd0c && op != 0x23) { return false; }
            continue;
        }
    }
    for ins in m.insns {
        let op = ins.opcode;
        if (op >= 2 && op <= 4) || op == 0x1f {
            let bt = ins.u64_val as! i64;
            if ins.imm_kind == wdec::IMM_BLOCK_TYPE || (op == 0x1f && ins.aux == 1) {
                if store_value_type(wdec::block_ref_type(ins)) == 255 { return false; }
            } else if (op != 0x1f && ins.imm_kind != wdec::IMM_BLOCK) ||
                (bt != -64 && bt < -5 && (bt < -23 || bt > -12)) { return false; }
        } else if op >= 0xfb14 && op <= 0xfb19 {
            let h = if op >= 0xfb18 { wdec::cast_target(ins) } else { wdec::heap_immediate(ins) };
            if store_heap_tag(h.kind) == 255 { return false; }
        } else if op > 5 && op != 8 && op != 10 && (op < 0x0b || op > 0x15) && (op < 0x1a || op > 0x1c) &&
            (op < 0x20 || op > 0x26) && (op < 0x28 || op > 0xc4) &&
            (op < 0xfa00 || op > 0xfa13) && (op < 0xfc00 || op > 0xfc11) &&
            (op < 0xfc13 || op > 0xfc16) && (op < 0xfd00 || op > 0xfdff) &&
            (op < 0xd0 || op > 0xd6) && (op < 0xe0 || op > 0xe6) && (op < 0xfb00 || op > 0xfb1e) &&
            (op < 0xfb20 || op > 0xfb26) && (op < 0xfe00 || op > 0xfe4e) { return false; }
    }
    return true;
}

fn store_init(a: X64Asm&, m: const wdec::Module&, labels: const i64[:], trap: i64, done: i64,
    start_debit: u64, fuel_trap: i64, spectre: bool, table_trap: i64, null_trap: i64, plan: const StorePlan&) -> bool {
    store_save(a);
    x64_mov_rr(a,true,RBX,RSP);
    x64_mov_rr(a,true,R15,RDI);
    let bytes = store_init_bytes(m);
    if bytes > STORE_INIT_LIMIT { return false; }
    if bytes > 4096 {
        x64_mov_ri32(a,R11,8);
        x64_lea_disp(a,RAX,RSP,-(bytes as i32)-512);
        x64_alu_rm(a,true,0x3b,RAX,R15,40); // cmp rax,[ctx.stack_floor]
        x64_jcc(a,CC_B,done);
    }
    store_mem_regs(a);
    x64_mov_rr(a,true,R14,R15);
    x64_add_ri(a,true,R14,256);
    let alloc_fail = x64_new_label(a);
    for g,i in m.globals {
        if g.ty.value.kind == wtype::ValKind.V128 {
            x64_init_vector_global(a,m,i,plan.vectors);
            continue;
        }
        let op = m.insns[g.init.start].opcode;
        if g.init.len != 2 || op < 0x41 || op > 0x44 {
            if !store_const_expr(a,m,g.init,plan,alloc_fail,null_trap,spectre) { return false; }
        } else { x64_mov_ri64(a,RAX,eval_simple_const_u64(m,g.init)); }
        x64_mov_mr(a,true,R14,((m.imported_globals+i)*8) as i32,RAX);
    }
    if !store_init_tables(a,m,table_trap,spectre,plan,alloc_fail,null_trap) { return false; }
    let multiple = m.imported_memories+m.memories.len > 1;
    for d,i in m.data {
        if d.mode == wdec::SegmentModeKind.Passive { continue; }
        store_segment_drop(a,m,(m.elements.len+i) as u32);
        if multiple { store_select_memory(a,d.mem_idx); }
        let b = wdec::mod_slice(m,d.bytes);
        let n = b.len as u64;
        let ins = m.insns[d.offset_expr.start];
        if d.offset_expr.len != 2 || (ins.opcode != 0x41 && ins.opcode != 0x42) {
            if !store_const_expr(a,m,d.offset_expr,plan,alloc_fail,null_trap,spectre) { return false; }
            let mt,_ = wdec::mod_memory_type(m,d.mem_idx);
            x64_mov_rr(a,mt.index_type == wtype::IndexType.I64,RDI,RAX);
            x64_mov_ri64(a,RAX,n);
            x64_add_rr(a,true,RAX,RDI);
            x64_jcc(a,CC_B,trap);
        } else {
            let pos = eval_simple_const_u64(m,d.offset_expr);
            if pos > 0xffffffffffffffff-n { x64_jmp(a,trap); continue; }
            x64_mov_ri64(a,RAX,pos+n);
            x64_mov_ri64(a,RDI,pos);
        }
        x64_cmp_rr(a,true,RAX,R13);
        x64_jcc(a,CC_A,trap);
        if n == 0 { continue; }
        if spectre { store_fence(a); }
        let at = x64_add_rodata(a,b);
        x64_add_rr(a,true,RDI,R12);
        x64_lea_rip(a,RSI,2,at);
        x64_mov_ri64(a,RCX,n);
        a.code.append("\xf3\xa4"); // rep movsb
    }
    if multiple { store_mem_regs(a); }
    if m.has_start {
        let skip = x64_new_label(a);
        x64_mov_rm(a,false,RAX,R15,224);
        x64_test_rr(a,false,RAX,RAX);
        x64_jcc(a,CC_NE,skip);
        let _ = store_debit(a,start_debit,fuel_trap);
        // Start returns through the initializer's SysV status adapter,
        // so its incoming area must end below the Store entry frame.
        x64_sub_ri(a,true,RSP,a.tail_args+16);
        // The start body has ordinary Wasm maps. Bound its stack walk
        // above the call, excluding the initializer's private scratch.
        if plan.mapped {
            x64_mov_rm(a,true,R10,R15,144);
            x64_mov_rm(a,true,RAX,R10,64);
            x64_mov_mr(a,true,RBX,-8,RAX);
            x64_lea_disp(a,RAX,RSP,-8);
            x64_mov_mr(a,true,R10,64,RAX);
        }
        x64_call(a,labels[m.start_func]);
        if plan.mapped {
            x64_mov_rm(a,true,R10,R15,144);
            x64_mov_rm(a,true,RAX,RBX,-8);
            x64_mov_mr(a,true,R10,64,RAX);
        }
        store_check_exception(a,done);
        x64_bind(a,skip);
    }
    x64_xor_rr(a,false,R11,R11);
    x64_jmp(a,done);
    x64_bind(a,alloc_fail);
    x64_mov_ri32(a,R11,12);
    x64_bind(a,done);
    x64_mov_rr(a,false,RAX,R11);
    x64_mov_rr(a,true,RSP,RBX);
    store_restore(a);
    return true;
}

fn store_emit(session: StoreSession&, eng: wrt::Engine&, profile: StoreProfile, elf: u8[>..]&, component: bool,
              order: const u32[:], inlines: const CrossModuleInline[:], error: u8[>..]&,
                          placement: StorePlacement = StorePlacement {}) -> bool {
    let fuel = profile.fuel;
    let m = eng.pool;
    var a = X64Asm {};
    var debug: DebugDefinition[>..] = [];
    a.debug_info = profile.debug_info;
    a.optimize_store = get_opt_level(profile) != OptLevel.None;
    a.compact_store = get_opt_level(profile) == OptLevel.SpeedAndSize;
    a.relax_store = !profile.debug_info && !session.enabled && !placement.layout && !placement.outline;
    let first_mem_unshared = m.imported_memories == 0 && m.memories.len > 0 && !m.memories[0].shared;
    if !session.enabled && m.imported_memories + m.memories.len > 0 { a.grow_helper = x64_new_label(a); }
    var all_cold_stubs = ColdStubPool {
        allow_traps: false,
        traps_unreachable: -1,
        memcpy_lbl: if !profile.spectre && !session.enabled && first_mem_unshared { x64_new_label(a) } else { -1 },
        ..
    };
    var plan = StorePlan { canon_count: eng.canonical_parents.len as u32, .. };
    plan.slots.append(eng.canonical_ids);
    let outline = placement.outline;
    var pool = OutlinePool {};
    if outline {
        if !check_outlines(outline,m.functions.len,pool,error) { return false; }
    }
    let layout = placement.layout;
    let startup = placement.startup;
    var adjacent = false;
    if layout {
        a.recording_layout = true;
        for i in m.functions.len { layout.functions.push(NativeStartupFunctionRange {}); }
        if startup {
            adjacent = startup.metadata_adjacent;
            a.splitting = startup.functions.len > 0;
        }
    }
    var metadata: u8[>..] = [];
    if !store_supported(m) { return false; }
    if adjacent {
        if !encode_store_metadata(m,plan,metadata,component) { return false; }
    } else if !encode_store_metadata(m,plan,a.rodata,component) { return false; }
    if plan.continuations { a.cont_op = x64_new_label(a); }
    if fuel && m.root_maps_complete {
        plan.mapped = true;
        a.refill = x64_new_label(a);
    }
    let n = if adjacent { metadata.len } else { a.rodata.len };
    var segments: i64[>..] = [];
    if !store_segments(a,m,segments,plan) { return false; }
    let first = x64_new_label(a);
    let end = x64_new_label(a);
    let init = x64_new_label(a);
    let done = x64_new_label(a);
    let fuel_trap = if fuel { x64_new_label(a) } else { -1 };
    var costs: u64[>..] = [];
    if fuel {
        costs.resize(m.insns.len,0);
        if m.insns.len <= 4096 { a.fixed_calls.resize(m.insns.len,-1); }
        for b,i in m.bodies {
            let start = b.insns_start;
            let limit = start+b.insns_len-1;
            let arity = m.subtypes[m.functions[i]].len2;
            costs[start] = wrt::block_fuel(eng,0,i,start,limit,true,arity);
            for j in start..limit {
                if m.insns[j].opcode == 0x11 && a.fixed_calls.len != 0 {
                    a.fixed_calls[j] = wrt::fixed_call_target(eng,0,j);
                }
                if m.insns[j].opcode == 3 {
                    wrt::ensure_controls(eng,i);
                    costs[wrt::loop_debit_ip(eng,i,j+1)] = wrt::block_fuel(eng,0,i,j+1,limit,false,arity);
                }
            }
        }
    }
    let stack = x64_new_label(a);
    let alloc_fail = x64_new_label(a);
    let init_done = x64_new_label(a);
    let traps = X64Traps { x64_new_label(a),x64_new_label(a),x64_new_label(a),x64_new_label(a),x64_new_label(a),x64_new_label(a),x64_new_label(a),x64_new_label(a) };
    var labels: i64[>..] = [];
    var defs: i64[>..] = [];
    var hosts: i64[>..] = [];
    var exports: i64[>..] = [];
    for i in plan.func_types.len { labels.push(x64_new_label(a)); }
    var start_debit: u64 = 0;
    var dispatch: i64[>..] = [];
    var pgo = Pgo {};
    if inlines.len != 0 {
        a.leaves.resize(m.imported_funcs,X64Leaf {});
        for spec in inlines {
            if !prepare_inline(a,m,spec,profile,traps,stack,done,error) { return false; }
        }
    }
    a.exceptions = plan.exceptions;
    if plan.mapped {
        a.collect = x64_new_label(a);
        a.collect_nested = x64_new_label(a);
        store_cold_functions(m,a.cold);
        // Keep the caller's return slot at a fixed offset even when a
        // tail call replaces its arguments with a wider signature.
        for ins in m.insns {
            if ins.opcode != 0x12 { continue; }
            for id in plan.func_types {
                let t = m.subtypes[id];
                let bytes = (8*x64_value_slots(m,t.start1,t.len1)) as i32;
                if bytes > a.tail_args { a.tail_args = bytes; }
            }
            break;
        }
    }
    let shared = if session.shared_restore { x64_new_label(a) } else { -1 };
    // Shared-context bridges can return the trap status to a direct
    // caller. Tail transfers and imported initializers lack a normal
    // call site, and Wasm exception handlers need the bridge unwind.
    a.caller_guards = shared >= 0 && !a.exceptions && m.imported_funcs > 0 &&
        !(m.has_start && m.start_func < m.imported_funcs);
    if a.caller_guards {
        for ins in m.insns {
            if ins.opcode == 0x12 && ins.a < m.imported_funcs { a.caller_guards = false; break; }
        }
    }
    // The return shim precedes the cached body. Give its label a
    // stable external index so a cache hit can relink the backward jump.
    let finish_base = a.labels.len;
    if session.enabled {
        a.labels.resize(finish_base+m.functions.len,-1);
        session_begin(session,a,m,dispatch);
    }
    x64_bind(a,first);
    // Text order may differ from the module's definition order. Calls,
    // exports and the ABI descriptor always use the original indices.
    // A separate body return PC shows up as a second Wasm frame to
    // both the signal walker and the precise GC stack walker. Only
    // elide it when *every* caller enters through the ABI adapter.
    // Tail transfers and exceptions also depend on a real return PC.
    var separate: bool[>..] = [];
    separate.resize(plan.func_types.len,profile.debug_info ||
        a.exceptions || plan.continuations || pool.index.len != 0);
    if m.has_start { separate[m.start_func] = true; }
    // Fuel lowering may turn a statically resolved table lookup into
    // a direct call using the operand-stack calling convention.
    for target in a.fixed_calls {
        if target >= 0 { separate[target] = true; }
    }
    for b,i in m.bodies {
        for ip in b.insns_start..b.insns_start+b.insns_len {
            let ins = m.insns[ip];
            if ins.opcode == 0x10 || ins.opcode == 0x12 { separate[ins.a] = true; }
            if ins.opcode == 0x12 || ins.opcode == 0x13 || ins.opcode == 0x15 {
                separate[m.imported_funcs+i] = true;
            }
        }
    }
    defs.resize(m.functions.len,-1);
    for pos in m.functions.len {
        let i = if order.len == 0 { pos } else { order[pos] as i64 };
        let id = m.functions[i];
        if (session.enabled || order.len != 0) && plan.mapped {
            // The validator indexes roots by instruction, independently of
            // generated code order. Seek to this body's first safepoint.
            var lo: i64 = 0;
            var hi = m.root_maps.len;
            while lo < hi {
                let mid = (lo+hi)/2;
                if m.root_maps[mid].instruction < m.bodies[i].insns_start { lo = mid+1; }
                else { hi = mid; }
            }
            a.next_map = lo;
        }
        let lbl = x64_new_label(a);
        x64_bind(a,lbl);
        let region = a.regions.len;
        let fixes = a.fixups.len;
        if layout { a.regions.push(X64Region { start: a.code.len, ordinal: i, .. }); }
        defs[i] = lbl;
        let idx = m.imported_funcs+(i as u32);
        if fuel && wrt::debit_in_caller(eng,0,idx) {
            // Direct calls to this body were already charged in the caller's block.
            // Exported calls enter via the definition and pay here instead.
            let start = m.bodies[i].insns_start;
            let go = x64_new_label(a);
            x64_mov_rm(a,true,R10,R15,144);
            x64_mov_rm(a,true,RAX,R10,232);
            x64_sub_ri(a,true,RAX,costs[start] as i32);
            x64_jcc(a,CC_AE,go);
            x64_mov_ri32(a,R11,0x7fff0004);
            x64_ret(a);
            x64_bind(a,go);
            x64_mov_mr(a,true,R10,232,RAX);
            if m.has_start && m.start_func == idx { start_debit = costs[start]; }
            costs[start] = 0;
        }
        // Keep each entry and body contiguous so the definition table
        // also identifies the owner of a return PC inside the body.
        let save = a.code.len;
        if !separate[idx] {
            a.store_finish = if session.enabled { finish_base+i } else { x64_new_label(a) };
        }
        store_definition(a,m,m.subtypes[id],labels[idx],done,stack);
        let body = a.code.len;
        if !session.enabled || !session_reuse(session,a,m,i,labels[idx],costs) {
            let base = BodyStart { a.code.len,a.fixups.len,a.safepoints.len,a.roots.len };
            let local_labels = a.labels.len;
            if pool.index.len != 0 && pool.index[i] >= 0 {
                a.leaf_instructions.clear();
                a.short_guards.clear();
                a.outlining = true;
            }
            let err = x64_compile_func(a,m,i,labels,traps,false,dispatch,&pgo,plan.vectors,stack,fuel_trap,costs,profile.spectre,done,plan.slots,segments,plan.canon_count,alloc_fail,plan.fields,false,-1,false,[],true,&all_cold_stubs);
            if !wtype::err_is_ok(err) { return false; }
            if outline {
                if a.outlining && !outline_body(a,outline.functions[pool.index[i]],pool,body,local_labels,
                                               base.fixes,base.maps,region,error) { return false; }
            }
            if session.enabled { session_save(session,a,base); }
        }
        a.store_finish = -1;
        a.store_prefix = 0;
        if layout { startup_definition(a,layout,i,region,fixes); }
        let table = store_local_tables(a,fixes);
        if layout { layout.functions[i].local_rodata = table; }
        if profile.debug_info {
            debug.push(DebugDefinition { a.labels[lbl],save,body,a.frame_push,a.frame_end,
                a.code.len,idx,m.bodies[i].body_span.start as i64 });
        }
    }
    if layout {
        if startup {
            if !startup_select(a,layout,startup,error) { return false; }
        }
        startup_place(a,layout,first);
        if a.splitting && profile.debug_info { startup_debug(a,layout,debug,m.imported_funcs); }
    }
    emit_outline_pool(a,pool);
    if all_cold_stubs.memcpy_used {
        vs_emit_fast_memcpy_helper(a, all_cold_stubs.memcpy_lbl, traps.bounds);
    }
    if a.grow_used {
        x64_bind(a,a.grow_helper);
        store_grow_body(a,0);
        x64_ret(a);
    }
    for i in m.imported_funcs {
        x64_bind(a,labels[i]);
        store_import(a,m,m.subtypes[plan.func_types[i]],i,done,shared,stack);
    }
    for lbl,i in dispatch {
        if lbl < 0 { continue; }
        x64_bind(a,lbl);
        store_import(a,m,m.subtypes[i],-1,done,shared,stack);
    }
    if shared >= 0 {
        x64_bind(a,shared);
        store_restore_context(a,R10,0);
        x64_ret(a);
    }
    let faults: i64[10] = [traps.unreachable,traps.bounds,traps.table_bounds,traps.bad_call,traps.divide,traps.overflow,traps.invalid_conversion,stack,alloc_fail,traps.unaligned];
    let codes: u32[10] = [1,2,3,4,5,6,7,8,12,13];
    // Only keep reachable trap exits. Initializers and continuation
    // stubs emitted below may also use these four fault labels.
    var used: u8[>..] = [];
    used.resize(traps.unaligned+1,0);
    for fx in a.fixups {
        if fx.kind == 0 && fx.label < used.len { used[fx.label] = 1; }
    }
    used[traps.bad_call] = 1;
    if m.data.len != 0 { used[traps.bounds] = 1; }
    if m.elements.len != 0 || m.tables.len != 0 { used[traps.table_bounds] = 1; }
    if a.cont_op >= 0 { used[traps.unreachable] = 1; }
    for lbl,i in faults {
        if used[lbl] == 0 { continue; }
        x64_bind(a,lbl);
        x64_mov_ri32(a,R11,codes[i]);
        x64_jmp(a,done);
    }
    if fuel {
        x64_bind(a,fuel_trap);
        x64_mov_ri32(a,R11,0x7fff0004);
    }
    x64_bind(a,done);
    let success = x64_new_label(a);
    x64_test_rr(a,false,R11,R11);
    x64_jcc(a,CC_E,success);
    x64_mov_rr(a,false,RAX,R11);
    x64_bind(a,success);
    x64_mov_rr(a,true,RSP,RBX);
    store_restore(a);
    let bridge = x64_new_label(a);
    if a.collect >= 0 { store_collect_stub(a,bridge); }
    if a.cont_op >= 0 { store_suspend_stub(a,a.cont_op,traps.unreachable,false); }
    if a.refill >= 0 { store_suspend_stub(a,a.refill,fuel_trap,true); }
    x64_bind(a,end);
    if a.collect >= 0 || plan.signatures.len != 0 { store_callback_bridge(a,bridge); }
    for id in plan.signatures {
        let h = x64_new_label(a);
        let ex = x64_new_label(a);
        hosts.push(h);
        exports.push(ex);
        x64_bind(a,h);
        store_host_tramp(a,m,m.subtypes[id],bridge);
        x64_bind(a,ex);
        store_export(a,m,m.subtypes[id]);
    }
    a.collect = -1; // constant expressions use a separate initializer stack
    x64_bind(a,init);
    if !store_init(a,m,labels,traps.bounds,init_done,start_debit,fuel_trap,profile.spectre,traps.table_bounds,traps.bad_call,plan) { return false; }
    var flags: u32 = if m.has_start { 8 } else { 0 };
    if plan.gc { flags = flags|1; }
    if plan.exceptions { flags = flags|2; }
    if plan.threads { flags = flags|4; }
    if plan.continuations { flags = flags|16; }
    let offset = if adjacent { a.rodata.len } else { 0 };
    if adjacent { a.rodata.append(metadata); }
    let getter,tables = store_getter(a,plan.ctx_bytes,flags,first,end,init,offset,n,defs,hosts,exports);
    var text: i64 = 0;
    if !store_object(a,getter,tables,elf,debug,text) { return false; }
    if layout { startup_file_offsets(layout,text,offset,n); }
    return true;
}

fn store_quoted_name(out: u8[>..]&, name: const u8[:]) {
    let hex = "0123456789abcdef";
    out.push('"');
    for b in name {
        if b == '"' || b == '\\' { out.push('\\'); out.push(b); }
        else if b == 0 { out.append("\\0"); }
        else if b == 9 { out.append("\\t"); }
        else if b == 10 { out.append("\\n"); }
        else if b == 13 { out.append("\\r"); }
        else if b < 32 || b == 127 {
            out.append("\\u{");
            if b >= 16 { out.push(hex[b>>4]); }
            out.push(hex[b&15]);
            out.push('}');
        } else { out.push(b); }
    }
    out.push('"');
}

// A layout prefix names zero-based defined functions, excluding imports.
// Unlisted functions follow in declaration order. An empty prefix keeps
// the default order without allocating a permutation.
fn store_compile(raw: const u8[:], profile: StoreProfile, elf: u8[>..]&, error: u8[>..]&,
                 component: bool = false, defined_order: const u32[:] = [],
                 inlines: const CrossModuleInline[:] = [], pgo_data: const u8[:] = "") -> bool {
    var session = StoreSession {};
    return store_compile_session(session,raw,profile,elf,error,component,defined_order,inlines,pgo_data);
}

fn store_compile_session(session: StoreSession&, raw: const u8[:], profile: StoreProfile,
                          elf: u8[>..]&, error: u8[>..]&, component: bool, defined_order: const u32[:],
                          inlines: const CrossModuleInline[:], pgo_data: const u8[:],
                          placement: StorePlacement = StorePlacement {}) -> bool {
    return try_store_compile(session,raw,profile,elf,error,component,defined_order,inlines,pgo_data,placement) == CompileOutcome.Compiled;
}

fn try_store_compile(session: StoreSession&, raw: const u8[:], profile: StoreProfile,
                          elf: u8[>..]&, error: u8[>..]&, component: bool, defined_order: const u32[:],
                          inlines: const CrossModuleInline[:], pgo_data: const u8[:],
                          placement: StorePlacement = StorePlacement {}) -> CompileOutcome {
    var pool = wdec::Module {};
    var eng = wrt::Engine { pool: pool, .. };
    var cfg = wtype::config_all_phase3();
    cfg.features = store_validation_features(profile);
    let ready = wrt::engine_init(eng,cfg);
    if !wtype::err_is_ok(ready) { wtype::format_error(error,ready); return CompileOutcome.Failed; }
    let _, err, stage = wrt::engine_compile_single_stage(eng,raw,true,profile.fuel);
    if !wtype::err_is_ok(err) {
        if component { wtype::format_error(error,err); }
        else { format_compile_error(error,err,stage); }
        return CompileOutcome.Failed;
    }
    return compile_validated_store(session,eng,raw,profile,elf,error,component,defined_order,inlines,pgo_data,placement);
}

// Source commands validate a fresh module once. The Store compiler needs
// the module's own type directory before any host signatures are interned.
fn compile_validated_store(session: StoreSession&, eng: wrt::Engine&, raw: const u8[:], profile: StoreProfile,
                          elf: u8[>..]&, error: u8[>..]&, component: bool, defined_order: const u32[:],
                          inlines: const CrossModuleInline[:], pgo_data: const u8[:],
                          placement: StorePlacement = StorePlacement {}) -> CompileOutcome {
    // The core decoder treats hints as optional metadata. Store policy
    // rejects the section itself, even with no hints in its payload.
    if !profile.features.branch_hinting {
        for section in eng.pool.customs {
            if wdec::mod_slice(eng.pool,section.name) == "metadata.code.branch_hint" {
                error.append("branch hinting is disabled");
                return CompileOutcome.Failed;
            }
        }
    }
    // ABI 5 has no exactness bit on function imports. Never weaken the
    // link requirement by serializing such a declaration as a plain import.
    for imp in eng.pool.imports {
        if imp.kind == wdec::ImportKindTag.ExactFunc {
            error.append("wtime-aot x64 compile failed: x64: only plain function imports are supported (got ");
            store_quoted_name(error,wdec::mod_slice(eng.pool,imp.module_span));
            error.append("::");
            store_quoted_name(error,wdec::mod_slice(eng.pool,imp.name_span));
            error.push(')');
            return CompileOutcome.Failed;
        }
    }
    for ex in eng.pool.exports {
        if ex.kind == wtype::ExternalKind.Memory && library_role(wdec::mod_slice(eng.pool,ex.name)) == VIEW_RW {
            error.append("wtime-aot x64 compile failed: squid:host_rw requires a cdylib");
            return CompileOutcome.Failed;
        }
    }
    let memories = eng.pool.imported_memories+eng.pool.memories.len;
    if memories > 65 {
        format(error,"wtime-aot x64 compile failed: x64: memory count (",memories,") exceeds cap 65");
        return CompileOutcome.Failed;
    }
    if !store_check_signatures(eng.pool,error) { return CompileOutcome.Failed; }
    // Components follow wtime-run's static linking policy. Standalone
    // Store embedders resolve imported globals during initialization.
    if component && !store_check_offsets(eng.pool,error) { return CompileOutcome.Failed; }
    var order: u32[>..] = [];
    if pgo_data.len != 0 {
        var hints = Pgo {};
        if !pgo_prepare(hints,eng.pool,raw,pgo_data) {
            error.append("invalid or mismatched Store PGO profile");
            return CompileOutcome.Failed;
        }
        if defined_order.len == 0 { pgo_text_order(pgo_data,order); }
    }
    if defined_order.len != 0 {
        let n = eng.pool.functions.len;
        var seen: u8[>..] = [];
        seen.resize(n,0);
        for ordinal in defined_order {
            if (ordinal as i64) >= n {
                format(error,"layout ordinal ",ordinal," exceeds defined function count ",n);
                return CompileOutcome.Failed;
            }
            if seen[ordinal] != 0 {
                format(error,"duplicate layout ordinal ",ordinal);
                return CompileOutcome.Failed;
            }
            seen[ordinal] = 1;
            order.push(ordinal);
        }
        for i in n { if seen[i] == 0 { order.push(i as u32); } }
    }
    let startup = placement.startup;
    if startup {
        let n = eng.pool.functions.len;
        if !check_startup(startup,raw,n,error) { return CompileOutcome.Failed; }
        if startup.functions.len != 0 {
            var hinted: u8[>..] = [];
            hinted.resize(n,0);
            for f in startup.functions { hinted[f.defined_ordinal] = 1; }
            var packed: u32[>..] = [];
            for pass in 2 {
                for j in n {
                    let i = if order.len == 0 { j as u32 } else { order[j] };
                    if hinted[i] == 1-pass { packed.push(i); }
                }
            }
            order.clear();
            order.append(packed);
        }
    }
    if profile.isa != 0 || !store_emit(session,eng,profile,elf,component,order,inlines,error,placement) {
        if error.len == 0 {
            error.append("unsupported x64 Store module");
            return CompileOutcome.Unsupported;
        }
        return CompileOutcome.Failed;
    }
    return CompileOutcome.Compiled;
}

// Bind the image to the same implementations that were expanded into its
// code. Profile counts and layout only change code placement.
fn store_precompile(raw: const u8[:], profile: StoreProfile, out: u8[>..]&, error: u8[>..]&,
                     omit_version: bool = false, defined_order: const u32[:] = [],
                     inlines: const CrossModuleInline[:] = [], pgo_data: const u8[:] = "",
                     target: StoreTarget = StoreTarget.LinuxX64) -> bool {
    var session = StoreSession {};
    return store_precompile_session(session,raw,profile,out,error,omit_version,defined_order,inlines,pgo_data,StorePlacement {},target);
}

fn store_precompile_outline(raw: const u8[:], profile: StoreProfile, out: u8[>..]&, error: u8[>..]&,
                            shared: bool, order: const u32[:], plan: const NativeOutlinePlan&) -> bool {
    var session = StoreSession { shared_restore: shared, .. };
    return store_precompile_session(session,raw,profile,out,error,false,order,[],"",StorePlacement { outline: plan, .. });
}

// Record the actual linked ELF placement. A null plan observes ordinary
// compilation and must produce the same bytes as that compilation.
fn store_precompile_startup(raw: const u8[:], profile: StoreProfile, out: u8[>..]&, error: u8[>..]&,
                            shared: bool, order: const u32[:], layout: NativeStartupLayout&,
                            plan: const NativeStartupPlan&? = null, outline: const NativeOutlinePlan&? = null) -> bool {
    layout.functions.clear();
    layout.blocks.clear();
    var session = StoreSession { shared_restore: shared, .. };
    return store_precompile_session(session,raw,profile,out,error,false,order,[],"",StorePlacement { layout,plan,outline });
}

fn store_precompile_session(session: StoreSession&, raw: const u8[:], profile: StoreProfile,
                             out: u8[>..]&, error: u8[>..]&, omit_version: bool, defined_order: const u32[:],
                             inlines: const CrossModuleInline[:], pgo_data: const u8[:],
                             placement: StorePlacement = StorePlacement {},
                             target: StoreTarget = StoreTarget.LinuxX64) -> bool {
    // All three x64 loaders consume the same position-independent ELF with
    // SysV callbacks. Never stamp an x64 text segment with an ARM64 identity.
    if store_arch(target) != "x86_64" {
        error.append("x64 Store compiler requires an x86_64 target");
        return false;
    }
    var elf: u8[>..] = [];
    if !store_compile_session(session,raw,profile,elf,error,false,defined_order,inlines,pgo_data,placement) { return false; }
    var version: u8[>..] = [];
    store_version(profile,version,omit_version,inlines,target);
    var hash: u8[>..] = [];
    wrt::sha256(raw,hash);
    return write_module_image(out,elf,version,hash,profile.isa);
}

fn store_precompile_snapshot(s: StoreSession&, raw: const u8[:], profile: StoreProfile,
                              out: u8[>..]&, error: u8[>..]&, order: const u32[:],
                              inlines: const CrossModuleInline[:], pgo: const u8[:]) -> bool {
    if !store_precompile_session(s,raw,profile,out,error,false,order,inlines,pgo) { return false; }
    if s.enabled {
        var sum: u8[>..] = [];
        wrt::sha256(s.next,sum);
        s.next.append(sum);
    }
    return true;
}

// Keep one generation in memory per embedding-owned session. An invalid
// edit leaves the previous successful snapshot available for the next call.
fn store_precompile_resident(s: StoreSession&, raw: const u8[:], profile: StoreProfile,
                              out: u8[>..]&, error: u8[>..]&, shared: bool = false,
                              order: const u32[:] = [], inlines: const CrossModuleInline[:] = [],
                              pgo: const u8[:] = "") -> bool {
    s.next.clear();
    s.reused = 0;
    s.shared_restore = shared;
    s.enabled = session_key(raw,"resident",profile,shared,order,inlines,pgo,s.next);
    if !store_precompile_snapshot(s,raw,profile,out,error,order,inlines,pgo) { return false; }
    if s.enabled {
        s.previous.clear();
        s.previous.append(s.next);
    }
    return true;
}
