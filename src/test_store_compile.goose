import std;
import os;
import binary;
import aot.serialized;
import aot.store_compile;
import aot.store_session;
import aot.store_startup;
import aot.store_outline;
import types.types;
import runtime.digest;
import aot.store_incremental;

fn write_span(data: u8[>..]&, span: wtype::Span) {
    binary::write_u32le(data,span.start as u32);
    binary::write_u32le(data,span.end as u32);
}

fn startup_image(raw: const u8[:], order: const u32[:], options: const u8[:], receipt: const u8[:],
                 shared: bool, debug: bool, out: u8[>..]&, error: u8[>..]&) -> bool {
    var data: u8[>..] = [];
    if !read_file(options,data) { exit(2); }
    var layout = waot::NativeStartupLayout {};
    let profile = waot::StoreProfile { debug_info: debug, .. };
    if data.len == 0 {
        if !waot::store_precompile_startup(raw,profile,out,error,shared,order,layout) { return false; }
    } else {
        if data.len < 33 { exit(2); }
        var indices: u32[>..] = [];
        var functions: waot::NativeStartupFunction[>..] = [];
        var p: i64 = 33;
        while p < data.len {
            if data.len-p < 12 { exit(2); }
            let n = binary::u32le(data,p+8) as i64;
            if n > (data.len-p-12)/4 { exit(2); }
            let base = indices.len;
            for k in n { indices.push(binary::u32le(data,p+12+4*k)); }
            functions.push(waot::NativeStartupFunction { binary::u32le(data,p),binary::u32le(data,p+4),indices[base..] });
            p += 12+4*n;
        }
        let plan = waot::NativeStartupPlan { data[..32],functions,data[32] != 0 };
        if !waot::store_precompile_startup(raw,profile,out,error,shared,order,layout,&plan) { return false; }
    }
    var map: u8[>..] = [];
    write_span(map,layout.store_metadata);
    for f in layout.functions {
        binary::write_u32le(map,f.defined_ordinal);
        write_span(map,f.entry);
        write_span(map,f.cold);
        write_span(map,f.local_rodata);
        binary::write_u32le(map,(f.blocks.end-f.blocks.start) as u32);
        for b in layout.blocks[f.blocks.start..f.blocks.end] { write_span(map,b); }
    }
    if !write_file(receipt,map) { exit(2); }
    return true;
}

fn outline_image(raw: const u8[:], order: const u32[:], options: const u8[:], shared: bool, split: bool,
                 out: u8[>..]&, error: u8[>..]&) -> bool {
    var data: u8[>..] = [];
    if !read_file(options,data) { exit(2); }
    var sites: waot::NativeOutlineSite[>..] = [];
    var functions: waot::NativeOutlineFunction[>..] = [];
    var p: i64 = 0;
    while p < data.len {
        if data.len-p < 40 { exit(2); }
        let n = binary::u32le(data,p+36) as i64;
        if n > (data.len-p-40)/12 { exit(2); }
        let base = sites.len;
        for i in n {
            let at = p+40+i*12;
            sites.push(waot::NativeOutlineSite { binary::u32le(data,at),binary::u32le(data,at+4),binary::u32le(data,at+8) });
        }
        functions.push(waot::NativeOutlineFunction { binary::u32le(data,p),data[p+4..p+36],sites[base..] });
        p += 40+12*n;
    }
    let plan = waot::NativeOutlinePlan { functions };
    let profile = waot::StoreProfile {};
    if !split { return waot::store_precompile_outline(raw,profile,out,error,shared,order,plan); }
    // Derive a second profile from an unsplit receipt for this same build.
    var original = waot::NativeStartupLayout {};
    var image: u8[>..] = [];
    if !waot::store_precompile_startup(raw,profile,image,error,shared,order,original,null,&plan) { return false; }
    var digest: u8[>..] = [];
    wrt::sha256(raw,digest);
    let entry: u32[1] = [0];
    var hints: waot::NativeStartupFunction[>..] = [];
    for f in original.functions {
        let n = f.blocks.end-f.blocks.start;
        if n > 1 { hints.push(waot::NativeStartupFunction { f.defined_ordinal,n as u32,entry }); }
    }
    let startup = waot::NativeStartupPlan { digest,hints,true };
    var packed = waot::NativeStartupLayout {};
    if !waot::store_precompile_startup(raw,profile,out,error,shared,order,packed,&startup,&plan) { return false; }
    if hints.len == 0 || packed.functions[hints[0].defined_ordinal].cold.end == 0 { exit(2); }
    return true;
}

// Test bridge for options supplied by an embedding rather than the CLI.
// Additional files carry layout ordinals, a WTPGO profile and inline
// records (function indices, byte length, then a Wasm binary).
fn main() {
    let argv = args();
    if argv.len < 3 || (argv.len > 8 && argv.len != 9 && argv.len != 10) { exit(2); }
    var profile = waot::StoreProfile {};
    var raw: u8[>..] = [];
    var error: u8[>..] = [];
    if !read_file(argv[1],raw) { exit(2); }
    if argv.len == 6 && argv[3] == "--target" {
        var target = waot::StoreTarget.LinuxX64;
        if argv[4] == "x86_64-macos" { target = waot::StoreTarget.MacX64; }
        else if argv[4] == "x86_64-windows" { target = waot::StoreTarget.WindowsX64; }
        else if argv[4] == "aarch64-macos" { target = waot::StoreTarget.MacA64; }
        else if argv[4] == "aarch64-linux" { target = waot::StoreTarget.LinuxA64; }
        else if argv[4] != "x86_64-linux" { exit(2); }
        if argv[5] == "fuel" { profile.fuel = true; }
        else if argv[5] == "epoch" { profile.epoch = true; }
        else if argv[5] == "spectre" { profile.spectre = true; }
        else if argv[5] != "default" { exit(2); }
        var image: u8[>..] = [];
        var failure: u8[>..] = [];
        if !waot::store_precompile(raw,profile,image,failure,false,[],[],"",target) {
            write_stderr(failure);
            exit(1);
        }
        if !write_file(argv[2],image) { exit(2); }
        return;
    }
    if argv.len == 5 && argv[3] == "--module-version" {
        let version, valid = waot::custom_module_version(argv[4]);
        if !valid { write_stderr("invalid custom module version"); exit(2); }
        var image: u8[>..] = [];
        let custom = waot::StoreProfile { version: version, .. };
        if !waot::store_precompile(raw,custom,image,error) { write_stderr(error); exit(1); }
        if !write_file(argv[2],image) { exit(2); }
        return;
    }
    if (argv.len == 4 || argv.len == 5) && (argv[3] == "--debug-info" || argv[3] == "--fuel") {
        profile.debug_info = argv[3] == "--debug-info";
        profile.fuel = argv[3] == "--fuel";
        var image: u8[>..] = [];
        if argv.len == 5 {
            var session = waot::StoreSession {};
            var previous: u8[>..] = [];
            if !read_file(argv[4],previous) ||
                !waot::store_precompile_resident(session,previous,profile,image,error) { exit(2); }
            image.clear();
            if !waot::store_precompile_resident(session,raw,profile,image,error) { write_stderr(error); exit(1); }
            print(session.reused);
        } else if !waot::store_precompile(raw,profile,image,error) { write_stderr(error); exit(1); }
        if !write_file(argv[2],image) { exit(2); }
        return;
    }
    if argv.len == 5 && (argv[3] == "--opt-level" || argv[3] == "--cranelift-opt-level") {
        var level = waot::OptLevel.Speed;
        if argv[4] == "ShortRun" { level = waot::OptLevel.ShortRun; }
        else if argv[4] == "FastCompile" { level = waot::OptLevel.FastCompile; }
        else if argv[4] == "None" { level = waot::OptLevel.None; }
        else if argv[4] == "SpeedAndSize" { level = waot::OptLevel.SpeedAndSize; }
        else if argv[4] != "Speed" { exit(2); }
        if argv[3] == "--opt-level" { waot::opt_level(profile,level); }
        else { waot::cranelift_opt_level(profile,level); }
        if waot::get_opt_level(profile) == waot::OptLevel.Speed { print("Speed"); }
        var image: u8[>..] = [];
        if !waot::store_precompile(raw,profile,image,error) { write_stderr(error); exit(1); }
        if !write_file(argv[2],image) { exit(2); }
        return;
    }
    if argv.len == 5 && argv[3] == "--disable" {
        let name = argv[4];
        if name == "gc_support" { profile.features.gc_support = false; }
        else if name == "reference_types" { profile.features.reference_types = false; }
        else if name == "function_references" { profile.features.function_references = false; }
        else if name == "gc" { profile.features.gc = false; }
        else if name == "exceptions" { profile.features.exceptions = false; }
        else if name == "threads" { profile.features.threads = false; }
        else if name == "shared_memory" { profile.features.shared_memory = false; }
        else if name == "multi_memory" { profile.features.multi_memory = false; }
        else if name == "tail_call" { profile.features.tail_call = false; }
        else if name == "branch_hinting" { profile.features.branch_hinting = false; }
        else if name == "simd128" { profile.features.simd128 = false; }
        else if name == "relaxed_simd" { profile.features.relaxed_simd = false; }
        else if name == "memory64" { profile.features.memory64 = false; }
        else if name == "custom_page_sizes" { profile.features.custom_page_sizes = false; }
        else if name == "custom_descriptors" { profile.features.custom_descriptors = false; }
        else if name == "stack_switching" { profile.features.stack_switching = false; }
        else if name != "none" { exit(2); }
        var image: u8[>..] = [];
        if !waot::store_precompile(raw,profile,image,error) { write_stderr(error); exit(1); }
        if !write_file(argv[2],image) { exit(2); }
        return;
    }
    var order: u32[>..] = [];
    if argv.len >= 4 {
        var data: u8[>..] = [];
        if !read_file(argv[3],data) || data.len%4 != 0 { exit(2); }
        for i in data.len/4 { order.push(binary::u32le(data,i*4)); }
    }
    if argv.len == 7 && (argv[4] == "--outline" || argv[4] == "--outline-split") {
        var image: u8[>..] = [];
        if !outline_image(raw,order,argv[5],argv[6] == "shared",argv[4] == "--outline-split",image,error) { write_stderr(error); exit(1); }
        if !write_file(argv[2],image) { exit(2); }
        return;
    }
    if argv.len == 8 && (argv[4] == "--startup" || argv[4] == "--debug-startup") {
        var image: u8[>..] = [];
        if !startup_image(raw,order,argv[5],argv[6],argv[7] == "shared",argv[4] == "--debug-startup",image,error) { write_stderr(error); exit(1); }
        if !write_file(argv[2],image) { exit(2); }
        return;
    }
    var pgo: u8[>..] = [];
    if argv.len >= 5 && !read_file(argv[4],pgo) { exit(2); }
    var data: u8[>..] = [];
    var inlines: waot::CrossModuleInline[>..] = [];
    if argv.len >= 6 {
        if !read_file(argv[5],data) { exit(2); }
        var p: i64 = 0;
        while p < data.len {
            if data.len-p < 12 { exit(2); }
            let end = p+12+binary::u32le(data,p+8);
            if end > data.len { exit(2); }
            inlines.push(waot::CrossModuleInline { binary::u32le(data,p),binary::u32le(data,p+4),data[p+12..end] });
            p = end;
        }
    }
    var out: u8[>..] = [];
    if argv.len == 10 {
        var session = waot::StoreSession {};
        var previous: u8[>..] = [];
        if !read_file(argv[9],previous) { exit(2); }
        let shared = argv[8] == "shared";
        if !waot::store_precompile_resident(session,previous,profile,out,error,shared,order,inlines,pgo) || session.reused != 0 { exit(2); }
        out.clear();
        if waot::store_precompile_resident(session,raw[..7],profile,out,error,shared,order,inlines,pgo) { exit(2); }
        out.clear();
        error.clear();
        if !waot::store_precompile_resident(session,raw,profile,out,error,shared,order,inlines,pgo) { write_stderr(error); exit(1); }
        var stats: u8[>..] = [];
        format(stats,session.reused);
        write_stdout(stats);
    } else if argv.len == 9 {
        let ok,reused = waot::store_precompile_incremental(raw,profile,out,error,argv[6],argv[7],argv[8] == "shared",order,inlines,pgo);
        if !ok { write_stderr(error); exit(1); }
        var stats: u8[>..] = [];
        format(stats,reused);
        write_stdout(stats);
    } else if !waot::store_precompile(raw,profile,out,error,argv.len == 3,order,inlines,pgo) { write_stderr(error); exit(1); }
    if !write_file(argv[2],out) { exit(2); }
}
