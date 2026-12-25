namespace waot;

import std;
import types.error;
import types.features;
import types.types;
import decode.module;
import decode.decoder;
import validate.validator;
import aot.serialized;
import aot.pgo;
import aot.x64_asm;
import aot.x64_codegen;

fn inline_signature(m: const wdec::Module&, caller: wtype::SubTypeRec,
                    leaf: const wdec::Module&, callee: wtype::SubTypeRec) -> bool {
    if caller.len1 != callee.len1 || caller.len2 != callee.len2 { return false; }
    for i in caller.len1 {
        let k = m.val_types[caller.start1+i].kind;
        if k == wtype::ValKind.Ref || k != leaf.val_types[callee.start1+i].kind { return false; }
    }
    for i in caller.len2 {
        let k = m.val_types[caller.start2+i].kind;
        if k == wtype::ValKind.Ref || k != leaf.val_types[callee.start2+i].kind { return false; }
    }
    return true;
}

// Count decoded operations conservatively in the absence of an SSA pass.
// No references, calls, exceptions, globals, tables, memory or allocations.
// The numeric SIMD ranges exclude both regular and lane memory operations.
fn pure_inline_body(m: const wdec::Module&, bi: i64, fuel: bool) -> bool {
    let b = m.bodies[bi];
    let ty = m.subtypes[m.functions[bi]];
    if b.locals_len+ty.len1+(b.stack_peak as i64) > 96 { return false; }
    for i in b.locals_len {
        if m.local_types[b.locals_start+i].kind == wtype::ValKind.Ref { return false; }
    }
    var blocks: i64 = 1;
    var ops: i64 = 0;
    for ip in b.insns_start..b.insns_start+b.insns_len {
        let ins = m.insns[ip];
        let op = ins.opcode;
        if op == 0x03 && fuel { return false; } // no unmetered back edges
        if op >= 2 && op <= 5 || op == 0x0d { blocks += 1; }
        if op == 0x0e && wdec::pool_len(ins) > 256 { return false; }
        if op != 0x0b && op != 1 && op != 0x20 { ops += 1; }
        if blocks > 16 || ops > 48 || ip-b.insns_start > 256 { return false; }
        if op <= 5 || (op >= 0x0b && op <= 0x0f) || (op >= 0x1a && op <= 0x1c) ||
           (op >= 0x20 && op <= 0x22) || (op >= 0x41 && op <= 0xc4) ||
           (op >= 0xfc00 && op <= 0xfc07) || (op >= 0xfd0c && op <= 0xfd53) ||
           (op >= 0xfd5e && op <= 0xfdff) || (op >= 0xfa00 && op <= 0xfa13) { continue; }
        return false;
    }
    return true;
}

// Prepare one position-independent fragment per opted-in function before
// binding any caller labels. Only direct call and return_call sites expand.
fn prepare_inline(a: X64Asm&, m: const wdec::Module&, spec: CrossModuleInline, profile: StoreProfile,
                  traps: X64Traps, stack: i64, done: i64, error: u8[>..]&, library: bool = false) -> bool {
    if spec.import_idx >= m.imported_funcs {
        format(error,"x64: cross-module inline import_idx ",spec.import_idx," out of bounds (caller has ",m.imported_funcs," imports)");
        return false;
    }
    if a.leaves[spec.import_idx].end != 0 {
        format(error,"x64: duplicate cross-module inline for import_idx ",spec.import_idx);
        return false;
    }
    let features = store_validation_features(profile);
    let limits = wtype::limits_default();
    var leaf = wdec::Module {};
    var err = wdec::decode_module(spec.wasm,features,limits,leaf);
    if wtype::err_is_ok(err) { err = wval::validate_for_codegen(leaf,features,limits); }
    if !wtype::err_is_ok(err) {
        format(error,"x64: cross-module inline import_idx ",spec.import_idx," invalid callee wasm: ");
        wtype::format_error(error,err);
        return false;
    }
    if spec.export_func_idx < leaf.imported_funcs || spec.export_func_idx >= wdec::mod_total_funcs(leaf) {
        format(error,"x64: cross-module inline import_idx ",spec.import_idx," export_func_idx ",spec.export_func_idx,
            " does not reference a defined function (imports=",leaf.imported_funcs,", total=",wdec::mod_total_funcs(leaf),")");
        return false;
    }
    let bi = (spec.export_func_idx-leaf.imported_funcs) as i64;
    let id,_ = wdec::mod_func_type_idx(m,spec.import_idx);
    if !inline_signature(m,m.subtypes[id],leaf,leaf.subtypes[leaf.functions[bi]]) {
        format(error,"x64: cross-module inline import_idx ",spec.import_idx," signature mismatch or reference type");
        return false;
    }
    if !pure_inline_body(leaf,bi,profile.fuel) {
        error.append("x64: cross-module inline requires a bounded pure leaf");
        return false;
    }
    var dispatch: i64[>..] = [];
    let base = a.leaf_code.len;
    let first = a.leaf_fixups.len;
    let ce = x64_compile_func(a,leaf,bi,[],traps,false,dispatch,null,[],if library { -1 } else { stack },-1,[],profile.spectre,
                              done,[],[],0,-1,[],true,if library { stack } else { -1 });
    if !wtype::err_is_ok(ce) { wtype::format_error(error,ce); return false; }
    // Local control-flow displacements are invariant across copies.
    // Remaining relocations point to the caller's traps or constant pool.
    for fx in a.fixups {
        if fx.kind == 0 && a.labels[fx.label] >= 0 {
            let delta = (a.labels[fx.label]-fx.pos-4) as! u32;
            for k in 4 { a.code[fx.pos+k] = (delta>>(8*k)) as! u8; }
        } else { a.leaf_fixups.push(X64Fixup { base+fx.pos,fx.label,fx.kind }); }
    }
    a.leaf_code.append(a.code);
    a.leaves[spec.import_idx] = X64Leaf { base,a.leaf_code.len,first,a.leaf_fixups.len };
    a.code.clear();
    a.fixups.clear();
    return true;
}

// ABI 8 does not carry the supplied bodies at run time. Expand only direct
// calls. The original import indices and indirect callback stubs stay intact.
// A fresh assembler keeps different sets of bindings independent.
fn compile_x64_inline_library(m: const wdec::Module&, specs: const CrossModuleInline[:],
                               out: u8[>..]&, error: u8[>..]&, spectre: bool = false,
                               isa: i32 = 2) -> bool {
    var a = X64Asm { isa: isa, .. };
    let profile = StoreProfile { spectre: spectre, .. };
    var pending: i64[9] = [0; 9];
    for i in pending.len { pending[i] = x64_new_label(a); }
    let traps = X64Traps { pending[0],pending[1],pending[2],pending[3],pending[4],
                           pending[5],pending[6],pending[7] };
    a.leaves.resize(m.imported_funcs,X64Leaf {});
    for spec in specs {
        if !prepare_inline(a,m,spec,profile,traps,pending[8],-1,error,true) { return false; }
    }
    var labels: i64[>..] = [];
    for _ in wdec::mod_total_funcs(m) { labels.push(x64_new_label(a)); }
    let err = compile_x64_with_labels(a,m,true,false,"","",null,out,"","",spectre,
                                       false,false,false,true,false,labels,null,null,pending,x64_no_pieces) {
        asm, module, imp, trap, init, functions => -1 as i64
    };
    if wtype::err_is_ok(err) { return true; }
    wtype::format_error(error,err);
    return false;
}
