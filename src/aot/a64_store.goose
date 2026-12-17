namespace waot;

import std;
import binary;
import types.types;
import types.features;
import types.error;
import decode.module;
import runtime.engine;
import runtime.store;
import runtime.digest;
import runtime.budget;
import aot.elf;
import aot.guest_dwarf;
import aot.pgo;
import aot.serialized;
import aot.store_encode;
import aot.store_layout;
import aot.store_object;
import aot.a64_asm;
import aot.a64_store_abi;
import aot.a64_store_gc;
import aot.a64_codegen;
import aot.a64_host;

// Store ABI 5 on AArch64. At a public definition entry X28 is the
// instance, X0..7 and V0..7 hold arguments, and W16 carries trap status.
// Calls within the module use the regular Goose X22 operand stack.
// The export trampoline receives (instance, code, arguments, results)
// from the embedding. A trap leaves the result buffer untouched.
fn arm_store_export(a: A64Asm&, m: const wdec::Module&, ty: wtype::SubTypeRec) {
    let args = arm_store_layout(m,ty.start1,ty.len1).spilled;
    let results = arm_store_layout(m,ty.start2,ty.len2).spilled;
    let frame = args+results+112;
    arm_store_save(a,frame);
    a64_mov_rr(a,true,28,0);
    a64_mov_rr(a,true,9,1);
    a64_mov_rr(a,true,10,2);
    a64_mov_rr(a,true,19,3);
    arm_store_spill_begin(a,args,results);
    arm_store_transfer(a,m,ty.start1,ty.len1,10,0,31,0,true);
    a64_emit(a,0xd63f0120); // blr x9
    arm_store_spill_end(a,args,results);
    if ty.len2 > 0 {
        let skip = a64_new_label(a);
        a64_cmp(a,16,31,1,skip);
        arm_store_transfer(a,m,ty.start2,ty.len2,19,0,31,args,false);
        a64_bind(a,skip);
    }
    a64_mov_rr(a,false,0,16);
    arm_store_restore(a,frame);
}

// A HostFuncCtx stores the host id at +8 and the StoreState at +16.
// The native Wasm ABI preserves the full Q8..15 across host callbacks.
fn arm_store_host(a: A64Asm&, m: const wdec::Module&, ty: wtype::SubTypeRec) {
    let args = arm_store_layout(m,ty.start1,ty.len1).flat;
    let results = arm_store_layout(m,ty.start2,ty.len2);
    let save = args+results.flat;
    let frame = save+224;
    arm_store_save(a,frame);
    arm_store_vectors(a,save,true);
    arm_store_transfer(a,m,ty.start1,ty.len1,31,0,31,frame,false);
    a64_ldr64_uoff(a,0,28,16);
    if results.spilled != 0 { a64_ldr64_uoff(a,19,0,192); }
    a64_ldr64_uoff(a,1,28,8);
    a64_get_sp(a,2);
    a64_add_imm(a,true,3,2,args);
    a64_ldr64_uoff(a,9,0,184);
    a64_emit(a,0xd63f0120);
    a64_mov_rr(a,false,16,0);
    let done = a64_new_label(a);
    a64_cmp(a,16,31,1,done);
    arm_store_transfer(a,m,ty.start2,ty.len2,31,args,19,0,true);
    a64_bind(a,done);
    arm_store_vectors(a,save,false);
    arm_store_restore(a,frame);
}

// Use the same stack representation as guest definitions. Initializers
// have no guest return PC or root map. Like x64 they reserve from the
// initial arena and report exhaustion before entering a collecting call.
fn arm_store_const(a: A64Asm&, m: const wdec::Module&, expr: wdec::ExprSpan,
                   entry: const ArmStoreEntries&) -> bool {
    if expr.len < 2 { return false; }
    for i in expr.start..expr.start+expr.len-1 {
        let ins = m.insns[i];
        let op = ins.opcode;
        if op == 0x23 { arm_store_global(a,m,entry.vectors,ins.a,false); continue; }
        if op == 0xfb1a || op == 0xfb1b { arm_convert_ref(a,op == 0xfb1a,0); continue; }
        if op == 0xfb1c { arm_i31(a,op); continue; }
        if op == 0xfb00 || op == 0xfb01 || op == 0xfb20 || op == 0xfb21 { arm_store_struct(a,m,ins,entry,0); continue; }
        if op >= 0xfb06 && op <= 0xfb08 { arm_store_array(a,m,ins,entry,0); continue; }
        if op == 0xd0 { a64_mov_imm64(a,0,0); }
        else if op == 0xd2 {
            a64_ldr64_uoff(a,0,28,160);
            a64_ldr_slot(a,0,0,ins.a*8);
        } else if op == 0xfd0c {
            a64_mov_imm64(a,1,ins.u64_val2);
            a64_push_x22(a,1);
            a64_mov_imm64(a,0,ins.u64_val);
        } else if op == 0x41 || op == 0x43 { a64_mov_imm64(a,0,ins.a); }
        else if op == 0x42 || op == 0x44 { a64_mov_imm64(a,0,ins.u64_val); }
        else if (op >= 0x6a && op <= 0x6c) || (op >= 0x7c && op <= 0x7e) {
            let wide = op >= 0x7c;
            a64_pop_x22(a,1);
            a64_pop_x22(a,0);
            if op == 0x6a || op == 0x7c { a64_add_rr(a,wide,0,0,1); }
            else if op == 0x6b || op == 0x7d { a64_sub_rr(a,wide,0,0,1); }
            else { a64_mul(a,wide,0,0,1); }
        } else { return false; }
        a64_push_x22(a,0);
    }
    return true;
}

fn arm_store_initialize(a: A64Asm&, m: const wdec::Module&, entry: ArmStoreEntries) -> bool {
    arm_store_save(a,96);
    a64_mov_rr(a,true,28,0);
    let bounds = a64_new_label(a);
    let done = a64_new_label(a);
    let table_trap = a64_new_label(a);
    let alloc_fail = a64_new_label(a);
    let guest_oom = a.traps[9];
    a.traps[9] = alloc_fail;
    let peak = store_init_bytes(m);
    if peak > STORE_INIT_LIMIT { return false; }
    let bytes = peak as u32;
    a64_get_sp(a,22);
    if bytes > 4096 {
        let fits = a64_new_label(a);
        a64_ldr64_uoff(a,9,28,40); // ctx.stack_floor
        a64_mov_imm64(a,10,(bytes as u64)+512);
        a64_add_rr(a,true,9,9,10);
        a64_cmp(a,22,9,2,fits);
        a64_mov_imm64(a,0,8);
        arm_store_restore(a,96);
        a64_bind(a,fits);
    }
    arm_store_frame(a,bytes);
    for g,i in m.globals {
        if !arm_store_const(a,m,g.init,entry) { return false; }
        arm_store_global(a,m,entry.vectors,m.imported_globals+(i as u32),true);
    }
    for table,i in m.tables {
        if !table.has_init { continue; }
        if !arm_store_const(a,m,table.init,entry) { return false; }
        a64_pop_x22(a,10);
        if table.ty.limits.min == 0 { continue; }
        arm_store_table_descriptor(a,m.imported_tables+(i as u32),9);
        a64_ldr64_uoff(a,9,9,0);
        a64_mov_imm64(a,11,table.ty.limits.min);
        let fill = a64_new_label(a);
        a64_bind(a,fill);
        a64_emit(a,0xf800852a); // str x10,[x9],#8
        a64_sub_imm(a,true,11,11,1);
        a64_cmp(a,11,31,1,fill);
    }
    for el,i in m.elements {
        if el.mode == wdec::SegmentModeKind.Declarative { continue; }
        if el.mode == wdec::SegmentModeKind.Passive {
            let at = a.store_elements[i];
            if at < 0 { continue; }
            a64_ldr64_uoff(a,19,28,184);
            a64_mov_imm64(a,10,at as u64);
            a64_add_rr(a,true,19,19,10);
        } else {
            if !arm_store_const(a,m,el.offset_expr,entry) { return false; }
            a64_pop_x22(a,11);
            let tt,_ = wdec::mod_table_type(m,el.table_idx);
            if tt.index_type == wtype::IndexType.I32 { a64_mov_rr(a,false,11,11); }
            arm_store_table_descriptor(a,el.table_idx,9);
            a64_emit(a,0xb940092a); // ldr w10,[x9,#8]
            a64_mov_imm64(a,12,el.items_len as u64);
            a64_range(a,11,12,table_trap,10);
            a64_ldr64_uoff(a,9,9,0);
            a64_emit(a,0x8b0b0d33); // add x19,x9,x11,lsl #3
        }
        for j in el.items_len {
            if !arm_store_const(a,m,m.elem_exprs[el.items_start+j],entry) { return false; }
            a64_pop_x22(a,11);
            a64_str64_uoff(a,11,19,0);
            a64_add_imm(a,true,19,19,8);
        }
    }
    for d in m.data {
        if d.mode != wdec::SegmentModeKind.Active { continue; }
        if !arm_store_const(a,m,d.offset_expr,entry) { return false; }
        a64_pop_x22(a,0);
        let mt,_ = wdec::mod_memory_type(m,d.mem_idx);
        if mt.index_type == wtype::IndexType.I32 { a64_mov_rr(a,false,0,0); }
        let data = wdec::mod_slice(m,d.bytes);
        a64_mov_imm64(a,2,data.len as u64);
        a64_address(a,d.mem_idx,0,2,bounds);
        a64_rodata(a,1,data);
        a64_copy(a,false,false);
    }
    // Snapshot restore still initializes globals and segments. Only the
    // start call is suppressed by the Store context's skip-start word.
    a64_mov_imm64(a,0,0);
    if m.has_start {
        a64_emit(a,0xb940e389); // ldr w9,[x28,#224]
        a64_cmp(a,9,31,1,done);
        if m.start_func < m.imported_funcs {
            a64_ldr64_uoff(a,9,28,160);
            a64_ldr_slot(a,9,9,m.start_func*8);
            a64_ldr64_uoff(a,28,9,8);
            a64_ldr64_uoff(a,9,9,0);
            a64_emit(a,0xd63f0120);
        } else {
            a64_bl(a,entry.defs[m.start_func-m.imported_funcs]);
        }
        a64_mov_rr(a,false,0,16);
    }
    a64_b(a,done);
    a64_bind(a,alloc_fail);
    a64_mov_imm64(a,0,9);
    a64_b(a,done);
    a64_bind(a,table_trap);
    a64_mov_imm64(a,0,3);
    a64_b(a,done);
    a64_bind(a,bounds);
    a64_mov_imm64(a,0,2);
    a64_bind(a,done);
    a.traps[9] = guest_oom;
    a64_frame(a,bytes,false);
    arm_store_restore(a,96);
    return true;
}

fn arm_store_table(a: A64Asm&, labels: const i64[:]) -> i64 {
    let at = a.rodata.len;
    for label in labels { binary::write_u32le(a.rodata,(a.labels[label]*4) as u32); }
    return at;
}

fn arm_store_pointer(a: A64Asm&, slot: u32, offset: i64) {
    a.ro_refs.push(a.words.len);
    a.ro_refs.push(offset);
    a64_emit(a,0x90000001);
    a64_add_imm(a,true,1,1,0);
    a64_str_slot(a,1,0,slot);
}

fn arm_store_finish(a: A64Asm&, plan: const StorePlan&, has_start: bool, metadata: i64, end: i64, init: i64,
                    defs: const i64[:], hosts: const i64[:], exports: const i64[:], elf: u8[>..]&, resident: bool,
                    debug: GuestDebug&, debug_info: bool) -> bool {
    while (a.rodata.len&3) != 0 { a.rodata.push(0); }
    let maps = a.rodata.len;
    if a.store_mapped {
        // ABI 5 wide records with byte offsets for live stack slots.
        if a.store_map_failed { return false; }
        binary::write_u32le(a.rodata,(a.store_maps.len/16) as u32);
        binary::write_u32le(a.rodata,0);
        binary::write_u32le(a.rodata,16);
        binary::write_u32le(a.rodata,(16+a.store_maps.len) as u32);
        a.rodata.append(a.store_maps);
        for root in a.store_roots { binary::write_u32le(a.rodata,root); }
    }
    let d = arm_store_table(a,defs);
    let h = arm_store_table(a,hosts);
    let e = arm_store_table(a,exports);
    var ro_end = STORE_RO+(a.rodata.len as u64);
    if debug_info {
        guest_arm_cie(debug);
        binary::write_u32le(debug.frames,0);
        ro_end = align_up(ro_end,8)+(debug.frames.len as u64);
    }
    let code = align_up(ro_end,if resident { STORE_ARM_GAP } else { 4096 });
    if code > 0x7fffffff { return false; }
    let code_off = (if resident { code } else { code+STORE_ARM_GAP }) as i64;
    let tables: i64[4] = [d,h,e,a.rodata.len];
    for i in 3 {
        let at = tables[i];
        for j in (tables[i+1]-at)/4 {
            let pos = at+j*4;
            let delta = (binary::u32le(a.rodata,pos)+code_off-at-(STORE_RO as i64)) as u32;
            for k in 4 { a.rodata[pos+k] = (delta>>(8*k)) as! u8; }
        }
    }
    for i in a.ro_refs.len/2 { a.ro_refs[i*2+1] += STORE_RO as i64; }
    let entry = (a.words.len as u64)*4;
    // Low word is the ABI version, high word the Store feature flags.
    var descriptor: u64 = 5;
    if plan.continuations { descriptor |= 0x1010000005; }
    if plan.gc { descriptor |= (1 as u64) << 32; }
    if plan.exceptions { descriptor |= (2 as u64) << 32; }
    if plan.threads { descriptor |= (4 as u64) << 32; }
    if has_start { descriptor |= (8 as u64) << 32; }
    a64_mov_imm64(a,1,descriptor);
    a64_str64_uoff(a,1,0,0);
    a64_mov_imm64(a,1,plan.ctx_bytes);
    a64_str64_uoff(a,1,0,8);
    arm_store_pointer(a,16,code_off);
    arm_store_pointer(a,24,code_off+end);
    if a.store_mapped { arm_store_pointer(a,32,(STORE_RO as i64)+maps); }
    else { a64_str64_uoff(a,31,0,32); }
    arm_store_pointer(a,40,STORE_RO as i64);
    a64_str64_uoff(a,1,0,48);
    a64_mov_imm64(a,1,metadata as u64);
    a64_str64_uoff(a,1,0,56);
    arm_store_pointer(a,64,code_off+init);
    arm_store_pointer(a,72,(STORE_RO as i64)+d);
    arm_store_pointer(a,80,(STORE_RO as i64)+h);
    arm_store_pointer(a,88,(STORE_RO as i64)+e);
    a64_ret(a);
    if !a64_patch(a,false,code_off) { return false; }
    var text: u8[>..] = [];
    for w in a.words { binary::write_u32le(text,w); }
    return store_elf_image(EM_AARCH64,entry,text,a.rodata,code,elf,debug_info,debug.defs,debug.frames,resident);
}

// Do not admit code paths that depend on the standalone process layout
// or a Store service not yet implemented for this architecture.
fn arm_store_admit(m: const wdec::Module&, callbacks: bool&) -> bool {
    if m.imported_funcs+m.imported_memories+m.imported_globals+m.imported_tables+m.imported_tags != m.imports.len ||
        m.memories.len+m.imported_memories > 4096 || m.tables.len+m.imported_tables > 4096 ||
        wdec::mod_total_tags(m) > 4096 { return false; }
    for t,i in m.subtypes {
        if store_type_depth(m.subtypes,i) < 0 { return false; }
        if store_object_type(t.comp_kind) {
            if t.len1 > 4096 { return false; }
        } else if (t.comp_kind != wtype::CompositeKind.Func &&
            t.comp_kind != wtype::CompositeKind.Cont) || t.len1 > 524288 || t.len2 > 524288 { return false; }
    }
    for ins in m.insns {
        let op = ins.opcode;
        // A table or a function reference can reach a host even when
        // this module declares no function imports of its own.
        if op == 0x11 || (op >= 0x13 && op <= 0x15) { callbacks = true; }
        if (op >= 0xfb14 && op <= 0xfb19) || (op >= 0xfb23 && op <= 0xfb26) {
            let h = if op == 0xfb18 || op == 0xfb19 || op >= 0xfb25 { wdec::cast_target(ins) } else { wdec::heap_immediate(ins) };
            if store_heap_tag(h.kind) == 255 || (store_indexed(h.kind) && store_cont_ref(m,h)) { return false; }
            continue;
        }
        if (op >= 0xfb00 && op <= 0xfb13) || (op >= 0xfb1a && op <= 0xfb1e) || (op >= 0xfb20 && op <= 0xfb22) { continue; }
        if op <= 5 || op == 8 || op == 10 || op == 0x1f || (op >= 0x0b && op <= 0x15) || (op >= 0x1a && op <= 0x1c) ||
           (op >= 0x20 && op <= 0x26) || (op >= 0x28 && op <= 0xc4) ||
           (op >= 0xd0 && op <= 0xd6) || (op >= 0xe0 && op <= 0xe6) || (op >= 0xfc00 && op <= 0xfc11) ||
           (op >= 0xfc13 && op <= 0xfc16) ||
           (op >= 0xfe00 && op <= 0xfe03) || (op >= 0xfe10 && op <= 0xfe4e) ||
           (op >= 0xfd00 && op <= 0xfdff) || (op >= 0xfa00 && op <= 0xfa13) { continue; }
        return false;
    }
    return true;
}

fn arm_store_emit(eng: wrt::Engine&, profile: StoreProfile, elf: u8[>..]&, resident: bool) -> bool {
    var callbacks = eng.pool.imported_funcs > 0;
    if !arm_store_admit(eng.pool,callbacks) { return false; }
    var wide = false;
    if arm_store_pass(eng,profile,elf,resident,callbacks,wide) { return true; }
    // A forward target may only become known after a megabyte of code.
    // Retry once with inverted conditions over full-range branches. Rebuild
    // stack maps and debug ranges with the final PCs before writing the ELF.
    return wide && elf.len == 0 && arm_store_pass(eng,profile,elf,resident,callbacks,wide);
}

fn arm_store_pass(eng: wrt::Engine&, profile: StoreProfile, elf: u8[>..]&, resident: bool, callbacks: bool, wide: bool&) -> bool {
    let m = eng.pool;
    var a = A64Asm { spectre: profile.spectre, store_memory: true, long_forward: wide, store_drop_base: store_drop_base(m), .. };
    var plan = StorePlan { canon_count: eng.canonical_parents.len as u32, .. };
    plan.slots.append(eng.canonical_ids);
    if !encode_store_metadata(m,plan,a.rodata,false) { return false; }
    if plan.gc && !plan.mapped { return false; }
    // A failed callback still needs the return PCs and exact frame
    // strides, even when there are no live GC roots to describe.
    a.store_trace_only = !plan.mapped && callbacks;
    a.store_mapped = plan.mapped || a.store_trace_only;
    a.store_elements.append(plan.elem_offsets);
    let metadata = a.rodata.len;
    for i in a.traps.len { a.traps[i] = a64_new_label(a); }
    a.memory_trap = a.traps[2];
    let done = a64_new_label(a);
    var bodies: i64[>..] = [];
    var defs: i64[>..] = [];
    var hosts: i64[>..] = [];
    var exports: i64[>..] = [];
    for _ in plan.func_types { bodies.push(a64_new_label(a)); }
    for i in m.imported_funcs {
        a64_bind(a,bodies[i]);
        arm_store_invoke(a,m,m.subtypes[plan.func_types[i]],i as i64,done,plan.exceptions);
    }
    var costs: u64[>..] = [];
    var external: u64[>..] = [];
    let refill = a64_new_label(a);
    external.resize(m.functions.len,0);
    if profile.fuel {
        costs.resize(m.insns.len,0);
        for b,i in m.bodies {
            let start = b.insns_start;
            let limit = start+b.insns_len-1;
            let arity = m.subtypes[m.functions[i]].len2;
            let cost = wrt::block_fuel(eng,0,i,start,limit,true,arity);
            if wrt::debit_in_caller(eng,0,m.imported_funcs+(i as u32)) { external[i] = cost; }
            else { costs[start] = cost; }
            for j in start..limit {
                if m.insns[j].opcode == 3 {
                    wrt::ensure_controls(eng,i);
                    costs[wrt::loop_debit_ip(eng,i,j+1)] = wrt::block_fuel(eng,0,i,j+1,limit,false,arity);
                }
            }
        }
    }
    var debug = GuestDebug {};
    var pgo = Pgo {};
    for _ in m.functions { defs.push(a64_new_label(a)); }
    // Every definition returns through one trap epilogue. Its scratch
    // area must hold the widest incoming or outgoing flat signature.
    var scratch: u32 = 0;
    for t in m.subtypes {
        if t.comp_kind != wtype::CompositeKind.Func { continue; }
        let args = arm_store_layout(m,t.start1,t.len1).flat;
        let results = arm_store_layout(m,t.start2,t.len2).flat;
        if args > scratch { scratch = args; }
        if results > scratch { scratch = results; }
    }
    if a.store_mapped { scratch += 16; }
    let entry = ArmStoreEntries { defs, external, costs, plan.slots, plan.fields, plan.canon_count, plan.vectors, refill, done, scratch+96, plan.exceptions };
    let emitted = a64_definitions(a,m,bodies,debug,profile.debug_info,pgo,&entry);
    if !wtype::err_is_ok(emitted) { return false; }
    for trap,i in a.traps {
        a64_bind(a,trap);
        a64_mov_imm64(a,16,i as u64);
        a64_b(a,done);
    }
    a64_bind(a,refill);
    if profile.fuel { arm_store_refill(a); }
    a64_bind(a,done);
    a64_add_imm(a,true,31,25,0);
    if a.store_mapped {
        a64_ldr64_uoff(a,9,28,144);
        a64_ldr_slot(a,10,31,entry.frame-112);
        a64_str64_uoff(a,10,9,64);
    }
    arm_store_restore(a,entry.frame);
    let end = a.words.len*4;
    for id in plan.signatures {
        let host = a64_new_label(a);
        let ex = a64_new_label(a);
        hosts.push(host);
        exports.push(ex);
        a64_bind(a,host);
        arm_store_host(a,m,m.subtypes[id]);
        a64_bind(a,ex);
        arm_store_export(a,m,m.subtypes[id]);
    }
    let init = a.words.len*4;
    if !arm_store_initialize(a,m,entry) { return false; }
    let ok = arm_store_finish(a,plan,m.has_start,metadata,end,init,defs,hosts,exports,elf,resident,debug,profile.debug_info);
    wide = a.long_forward;
    return ok;
}

fn arm_store_precompile(raw: const u8[:], profile: StoreProfile, out: u8[>..]&, error: u8[>..]&,
                         target: StoreTarget = StoreTarget.LinuxA64) -> bool {
    if store_arch(target) != "aarch64" || profile.isa != 0 || out.len != 0 { error.append("unsupported ARM64 Store profile"); return false; }
    var elf: u8[>..] = [];
    if arm_store_compile_image(raw,profile,elf,error,false) != CompileOutcome.Compiled { return false; }
    var version: u8[>..] = [];
    store_version(profile,version,false,[],target);
    var digest: u8[>..] = [];
    wrt::sha256(raw,digest);
    return write_module_image(out,elf,version,digest,0);
}

// In-process loads use equal file and virtual addresses. Serialized
// images keep the compact layout with unmapped virtual gaps.
fn arm_store_compile_image(raw: const u8[:], profile: StoreProfile, elf: u8[>..]&, error: u8[>..]&, resident: bool) -> CompileOutcome {
    var pool = wdec::Module {};
    var eng = wrt::Engine { pool: pool, .. };
    var cfg = wtype::config_all_phase3();
    cfg.features = store_validation_features(profile);
    let ready = wrt::engine_init(eng,cfg);
    if !wtype::err_is_ok(ready) { wtype::format_error(error,ready); return CompileOutcome.Failed; }
    let _, err, _ = wrt::engine_compile_single_stage(eng,raw,true,profile.fuel,true);
    if !wtype::err_is_ok(err) { wtype::format_error(error,err); return CompileOutcome.Failed; }
    if !arm_store_emit(eng,profile,elf,resident) { error.append("unsupported ARM64 Store module"); return CompileOutcome.Unsupported; }
    return CompileOutcome.Compiled;
}
