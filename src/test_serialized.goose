import std;
import os;
import binary;
import aot.serialized;
import component.precompiled;
import component.sections;

// Test-only metadata reader. No native image is mapped or called.
fn main() {
    let argv = args();
    if argv.len != 6 { exit(2); }
    var target = waot::StoreTarget.LinuxX64;
    if argv[5] == "aarch64-linux" { target = waot::StoreTarget.LinuxA64; }
    else if argv[5] == "aarch64-macos" { target = waot::StoreTarget.MacA64; }
    else if argv[5] == "x86_64-macos" { target = waot::StoreTarget.MacX64; }
    else if argv[5] == "x86_64-windows" { target = waot::StoreTarget.WindowsX64; }
    else if argv[5] != "x86_64-linux" { exit(2); }
    var config: u8[>..] = [];
    var data: u8[>..] = [];
    if !read_file(argv[1],config) || config.len != 36 || !read_file(argv[3],data) { exit(2); }
    let profile = waot::StoreProfile { fuel: argv[2] == "fuel", epoch: argv[2] == "epoch",
        spectre: argv[2] == "spectre", isa: binary::u32le(config,32), .. };
    var version: u8[>..] = [];
    waot::store_version(profile,version,false,[],target);
    var out: u8[>..] = [];
    let kind = waot::detect_precompiled_kind(data);
    if kind == waot::PrecompiledKind.CoreModule {
        var image = waot::ModuleImage {};
        let msg = waot::module_envelope(data,version,image);
        if msg.len != 0 { write_stderr(msg); exit(1); }
        let id = image.identity;
        let hash = if id < 0 { "" } else { data[id..id+32] };
        if !waot::write_module_image(out,data[image.start..image.start+image.length],version,hash,image.isa) { exit(2); }
        print("core");
    } else if kind == waot::PrecompiledKind.Component {
        var fingerprint: u8[>..] = [];
        waot::store_fingerprint(profile,config[..32],fingerprint,"",target);
        var bundle = waot::ComponentBundle {};
        var error: u8[>..] = [];
        var component = wcomp::Component {};
        if !waot::inspect_bundle(data,version,fingerprint,bundle,error) ||
            !wcomp::unpack_component(data,bundle,component,error) {
            write_stderr(error);
            exit(1);
        }
        if !waot::write_bundle(out,data[96..bundle.component_end],data,bundle.entries,version,fingerprint) { exit(2); }
        print("component ",bundle.entries.len);
    } else { print("unrecognized"); return; }
    if !write_file(argv[4],out) { exit(2); }
}
