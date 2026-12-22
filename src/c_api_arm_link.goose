// Build-only linker for the Linux ARM64 C API. Native pointers are
// deliberately absent from the installed compiler's import namespace.
import std;
import os;
import aot.embedding_object;
import aot.embedding_layout;
import tool_platform;
import binary;
import types.features;
import types.types;
import types.error;
import decode.module;
import decode.decoder;
import validate.validator;
import aot.a64_asm;
import aot.a64_codegen;
import aot.a64_library;
import aot.a64_process;
import aot.a64_numbers;
import aot.a64_host;
import aot.number_imports;
import aot.elf;
import aot.pgo;
import aot.guest_dwarf;
import c_api.arm64;

let PROCESS = embed_file("process.wasm");
let NUMBERS = embed_file("numbers.wasm");

fn check(err: wtype::Error) {
    if !wtype::err_is_ok(err) {
        var msg: u8[>..] = [];
        wtype::format_error(msg,err);
        write_stderr(msg);
        exit(1);
    }
}

fn main() {
    let argv = args();
    var raw: u8[>..] = [];
    let scalar = argv.len == 4 && argv[3] == "--scalar";
    let archive = !scalar && argv.len == 4;
    var object = waot::EmbeddingObject {};
    if (!scalar && !archive && argv.len != 3) || !read_file(argv[1],raw) { exit(1); }
    var m = wdec::Module {};
    let features = wtype::features_all_phase3_core();
    let limits = wtype::limits_default();
    check(wdec::decode_module(raw,features,limits,m));
    check(wval::validate_for_codegen(m,features,limits));
    if m.has_start || m.memories.len != 1 || m.memories[0].index_type != wtype::IndexType.I64 { exit(1); }
    var a = waot::A64Asm {};
    waot::embedding_arm_prefix(a,object);
    var labels: i64[>..] = [];
    for _ in wdec::mod_total_funcs(m) { labels.push(waot::a64_new_label(a)); }
    let fault = waot::a64_new_label(a);
    let init = waot::a64_new_label(a);
    let spawn = waot::a64_new_label(a);
    var start: i64 = -1;
    var run: i64 = -1;
    for ex in m.exports {
        if ex.kind != wtype::ExternalKind.Func { continue; }
        let name = wdec::mod_slice(m,ex.name);
        if name == "_start" { start = labels[ex.index]; }
        if name == "wt_c_listener" { run = labels[ex.index]; }
    }
    if start < 0 { exit(1); }
    waot::a64_bind(a,fault);
    waot::a64_brk(a);
    for i in a.traps.len { a.traps[i] = fault; }
    a.memory_trap = fault;
    var helper = wdec::Module {};
    var host: i64[>..] = [];
    var num = wdec::Module {};
    var numbers: i64[>..] = [];
    check(waot::a64_link_helper(a,m,labels,PROCESS,false,helper,host,fault));
    check(waot::a64_link_helper(a,m,labels,NUMBERS,true,num,numbers,fault));
    for imp,i in m.imports {
        waot::a64_bind(a,labels[i]);
        let name = wdec::mod_slice(m,imp.name_span);
        let group = wdec::mod_slice(m,imp.module_span);
        if waot::arm_c_binding(a,m,imp,fault,spawn) { continue; }
        if waot::number_import(group,name) && waot::a64_number_call(a,m,imp,num,numbers,fault) { continue; }
        if group == "env" && waot::a64_process_call(a,m,imp,helper,host,fault) { continue; }
        if waot::a64_host_import(a,m,imp,true,fault) { continue; }
        print("unsupported private import ",group,".",name);
        exit(1);
    }
    var debug = waot::GuestDebug {};
    var pgo = waot::Pgo {};
    check(waot::a64_definitions(a,m,labels,debug,false,pgo));
    if !waot::arm_c_init(a,m,helper,num,init,start,fault) { exit(1); }
    waot::arm_c_listener(a,m,spawn,init,run);
    let enter = waot::a64_new_label(a);
    waot::a64_bind(a,enter);
    waot::arm_c_acquire(a,init);
    let leave = waot::a64_new_label(a);
    waot::a64_bind(a,leave);
    waot::arm_c_release(a);
    var names: u8[>..] = [];
    var syms: waot::ElfSym[>..] = [];
    if scalar {
        waot::a64_symbol(a,names,syms,"wtime_aot_abi_version");
        waot::a64_status(a,8);
    } else {
        waot::a64_symbol(a,names,syms,"wtime_engine_increment_epoch");
        waot::arm_epoch_entry(a);
    }
    for ex in m.exports {
        if ex.kind != wtype::ExternalKind.Func { continue; }
        let name = wdec::mod_slice(m,ex.name);
        if name == "_start" || name == "goose.reserve" || name == "goose.grown_bytes" || name == "wt_c_listener" ||
            (scalar && name == "wtime_instance_new") { continue; }
        let idx,_ = wdec::mod_func_type_idx(m,ex.index);
        let ty = m.subtypes[idx];
        if ty.len2 > 1 { exit(1); }
        waot::a64_symbol(a,names,syms,name);
        waot::arm_c_wrapper(a,ty.len1,ty.len2 == 1,enter,labels[ex.index],leave,fault,m.tags.len > 0);
    }
    syms[syms.len-1].size = (a.words.len as u64)*4-syms[syms.len-1].code_off;
    if !waot::a64_patch(a,false,0,waot::ELF_ARM_GAP) { print("ARM64 relocation out of range"); exit(1); }
    var code: u8[>..] = [];
    for word in a.words { binary::write_u32le(code,word); }
    var out: u8[>..] = [];
    if archive {
        object.arm = true;
        object.gap = waot::ELF_ARM_GAP as i64;
        waot::embedding_layout(object,code.len as u64,a.rodata.len as u64,names,syms);
        for i in a.ro_refs.len/2 {
            if a.ro_refs[2*i+1] == (waot::align_up(a.rodata.len as u64,4096)+waot::ELF_ARM_GAP) as i64 { object.state.push(4*a.ro_refs[2*i]); }
        }
    }
    waot::emit_cdylib_elf64(waot::EM_AARCH64,code,a.rodata,names,syms,out);
    if !write_file_atomic(argv[2],out) { exit(1); }
    if archive {
        var assembly: u8[>..] = [];
        waot::embedding_asm(object,out,assembly);
        if !write_file_atomic(argv[3],assembly) { exit(1); }
    }
}
