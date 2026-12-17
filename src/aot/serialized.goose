namespace waot;

import std;
import binary;
import runtime.digest;
import types.features;
import decode.reader;

enum PrecompiledKind { None, CoreModule, Component }

let BUNDLE_MAGIC: const u8[:] = "WTCMP01\x00";
let SOURCE_TAG: const u8[:] = "\x00WTSRC32";
let MAX_VERSION: i64 = 1064;
let MAX_BUNDLE: i64 = 536870912;
let MAX_MODULES: i64 = 4096;

// Match the Rust host's dispatch before inspecting any serialized data.
// An ELF with a stray trailer marker is insufficient. Real Wasm can carry
// arbitrary data in custom sections and must still follow the Wasm path.
fn detect_precompiled_kind(data: const u8[:]) -> PrecompiledKind {
    if starts_with(data,BUNDLE_MAGIC) { return PrecompiledKind.Component; }
    if starts_with(data,"WTMS0001") { return PrecompiledKind.CoreModule; }
    if !starts_with(data,"\x7fELF\x02\x01\x01") { return PrecompiledKind.None; }
    let trailer: i64 = if ends_with(data,"WTMS0003") { 24 } else if ends_with(data,"WTMS0002") { 20 } else { 0 };
    if trailer == 0 || data.len < 64+trailer { return PrecompiledKind.None; }
    let version = binary::u32le(data,data.len-20) as i64;
    let size = binary::u64le(data,data.len-16);
    if version <= MAX_VERSION && data.len-trailer-version >= 64 && size == ((data.len-trailer-version) as u64) {
        return PrecompiledKind.CoreModule;
    }
    return PrecompiledKind.None;
}

// Only expose proposals configurable through the native host. In particular
// shared memory and thread instructions have distinct configuration bits.
struct StoreFeatures {
    gc_support: bool = true,
    reference_types: bool = true,
    function_references: bool = true,
    gc: bool = true,
    exceptions: bool = true,
    threads: bool = true,
    shared_memory: bool = true,
    multi_memory: bool = true,
    tail_call: bool = true,
    branch_hinting: bool = true,
    simd128: bool = true,
    relaxed_simd: bool = true,
    memory64: bool = true,
    custom_page_sizes: bool = true,
    custom_descriptors: bool = true,
    stack_switching: bool = true,
}

// The two legacy spellings are accepted only as aliases for Speed.
enum OptLevel { None, Speed, SpeedAndSize, ShortRun, FastCompile }

// An empty custom version and an omitted version have different hashes.
enum ModuleVersionStrategy { Default, Custom, None }

struct ModuleVersion {
    strategy: ModuleVersionStrategy = ModuleVersionStrategy.Default,
    text: const u8[:] = "",
}

fn custom_module_version(text: const u8[:]) -> ModuleVersion, bool {
    if text.len > 255 || !wdec::is_valid_utf8(text) { return ModuleVersion {}, false; }
    return ModuleVersion { strategy: ModuleVersionStrategy.Custom, text: text }, true;
}

// The Linux x64 CLI uses the default runtime features and collector. The
// native Store version is independent of the public cdylib ABI.
struct StoreProfile {
    fuel: bool = false,
    epoch: bool = false,
    spectre: bool = false,
    isa: u32 = 0,
    features: StoreFeatures = StoreFeatures {},
    level: OptLevel = OptLevel.Speed,
    debug_info: bool = false,
    version: ModuleVersion = ModuleVersion {},
}

fn normalize_level(level: OptLevel) -> OptLevel {
    if level == OptLevel.ShortRun || level == OptLevel.FastCompile { return OptLevel.Speed; }
    return level;
}

fn get_opt_level(profile: StoreProfile) -> OptLevel { return normalize_level(profile.level); }

fn store_level_byte(profile: StoreProfile) -> u8 {
    let level = get_opt_level(profile);
    if level == OptLevel.None { return 0; }
    if level == OptLevel.SpeedAndSize { return 2; }
    return 1;
}

fn opt_level(profile: StoreProfile&, level: OptLevel) {
    profile.level = normalize_level(level);
}

fn cranelift_opt_level(profile: StoreProfile&, level: OptLevel) { opt_level(profile,level); }

// Normalize dependencies once for both the validator and the loader.
fn effective_features(requested: StoreFeatures) -> StoreFeatures {
    var f = requested;
    f.function_references = f.function_references && f.reference_types;
    f.gc = f.gc && f.gc_support && f.function_references;
    f.custom_descriptors = f.custom_descriptors && f.gc;
    f.stack_switching = f.stack_switching && f.function_references && f.exceptions;
    f.relaxed_simd = f.relaxed_simd && f.simd128;
    f.shared_memory = f.shared_memory && f.threads;
    return f;
}

fn store_validation_features(profile: StoreProfile) -> wtype::FeatureSet {
    let f = effective_features(profile.features);
    wtype::FeatureSet {
        reference_types: f.reference_types, function_references: f.function_references,
        gc: f.gc, exception_handling: f.exceptions, threads: f.threads && f.shared_memory,
        multi_memory: f.multi_memory, tail_call: f.tail_call, branch_hinting: f.branch_hinting,
        simd128: f.simd128, relaxed_simd: f.relaxed_simd, memory64: f.memory64,
        custom_page_sizes: f.custom_page_sizes, custom_descriptors: f.custom_descriptors,
        stack_switching: f.stack_switching, ..
    }
}

// The ABI 5 version hashes the first thirteen fields. Bundles also
// include the memory views bit and the three later proposal flags.
fn store_feature_flags(bytes: u8[>..]&, f: StoreFeatures, bundle: bool) {
    bytes.append([f.gc_support as u8,f.reference_types as u8,f.function_references as u8,
        f.gc as u8,f.exceptions as u8,f.threads as u8,f.shared_memory as u8]);
    if bundle { bytes.push(0); } // memory views
    bytes.append([f.multi_memory as u8,f.tail_call as u8,f.branch_hinting as u8,
        f.simd128 as u8,f.relaxed_simd as u8,f.memory64 as u8]);
    if bundle {
        bytes.append([f.custom_page_sizes as u8,f.custom_descriptors as u8,f.stack_switching as u8]);
    }
}

// Import and export indices are Wasm function indices, including imports.
// The supplied implementation is part of the module's meaning. Only an
// embedding configured with the same ordered list may load the result.
struct CrossModuleInline {
    import_idx: u32,
    export_func_idx: u32,
    wasm: const u8[:],
}

fn version_tag(bytes: u8[>..]&, tag: const u8[:]) {
    binary::write_u64le(bytes,tag.len as u64);
    bytes.append(tag);
}

// An unsupported lowering is recoverable for an in-memory source
// command. Validation errors and native resource limits are final.
enum CompileOutcome { Compiled, Unsupported, Failed }

// Choose the expected target at the embedding boundary. The artifact
// cannot select its own compatibility hash or enable foreign execution.
enum StoreTarget { LinuxX64, LinuxA64, MacX64, MacA64, WindowsX64 }

fn store_arch(target: StoreTarget) -> const u8[:] {
    if target == StoreTarget.LinuxA64 || target == StoreTarget.MacA64 { return "aarch64"; }
    return "x86_64";
}

fn store_os(target: StoreTarget) -> const u8[:] {
    match target {
        LinuxX64 => "linux",
        LinuxA64 => "linux",
        MacX64 => "macos",
        MacA64 => "macos",
        WindowsX64 => "windows",
    }
}

fn store_compatibility(profile: StoreProfile, omit_version: bool = false,
                       inlines: const CrossModuleInline[:] = [], target: StoreTarget = StoreTarget.LinuxX64) -> u64 {
    var bytes: u8[>..] = [];
    // Rust preserves the original Linux key even with a custom or omitted version.
    let system = store_os(target);
    if system != "linux" { version_tag(bytes,system); }
    version_tag(bytes,store_arch(target));
    binary::write_u32le(bytes,5);
    binary::write_u64le(bytes,1); // Some(Copying)
    bytes.push(3);
    let f = effective_features(profile.features);
    let first = bytes.len;
    store_feature_flags(bytes,f,false);
    var restricted = !f.custom_page_sizes || !f.custom_descriptors || !f.stack_switching;
    for bit in bytes[first..] { if bit == 0 { restricted = true; } }
    if restricted { version_tag(bytes,"validated-feature-policy-v1"); }
    bytes.push(if profile.fuel { 1 } else { 0 });
    if profile.fuel { version_tag(bytes,"store-fuel-v2"); }
    if profile.debug_info { version_tag(bytes,"debug-info-v1"); }
    if !f.custom_page_sizes { version_tag(bytes,"no-custom-page-sizes-v1"); }
    if !f.custom_descriptors { version_tag(bytes,"no-custom-descriptors-v1"); }
    if !f.stack_switching { version_tag(bytes,"no-stack-switching-v1"); }
    if profile.spectre { version_tag(bytes,"spectre-mitigations-v1"); }
    if inlines.len != 0 {
        version_tag(bytes,"cross-module-inlines-v1");
        binary::write_u32le(bytes,inlines.len as u32);
        for spec in inlines {
            binary::write_u32le(bytes,spec.import_idx);
            binary::write_u32le(bytes,spec.export_func_idx);
            binary::write_u64le(bytes,spec.wasm.len as u64);
            binary::write_u64le(bytes,32); // Rust hashes the array length before the digest.
            wrt::sha256(spec.wasm,bytes);
        }
    }
    if omit_version || profile.version.strategy == ModuleVersionStrategy.None {
        bytes.push(2);
    } else if profile.version.strategy == ModuleVersionStrategy.Custom {
        // Rust hashes the discriminant followed by a length-prefixed byte slice.
        bytes.push(1);
        binary::write_u64le(bytes,profile.version.text.len as u64);
        bytes.append(profile.version.text);
    } else { bytes.push(0); }
    var hash: u64 = 0xcbf29ce484222325;
    for b in bytes { hash = (hash ^ (b as u64)) * 1099511628211; }
    return hash;
}

fn store_version(profile: StoreProfile, out: u8[>..]&, omit_version: bool = false,
                 inlines: const CrossModuleInline[:] = [], target: StoreTarget = StoreTarget.LinuxX64) {
    binary::write_u64le(out,store_compatibility(profile,omit_version,inlines,target));
    if omit_version || profile.version.strategy == ModuleVersionStrategy.None { return; }
    if profile.version.strategy == ModuleVersionStrategy.Custom { out.append(profile.version.text); }
    else { format(out,"wtime-store-",store_arch(target),"-v5"); }
}

// A build identity is supplied by the embedding. Never infer compatibility
// from the fingerprint made by the artifact's producer.
fn store_fingerprint(profile: StoreProfile, build_id: const u8[:], out: u8[>..]&, salt: const u8[:] = "",
                     target: StoreTarget = StoreTarget.LinuxX64, producer_version: const u8[:] = "0.15.0") {
    var b: u8[>..] = [];
    if salt.len == 0 { b.append("WTIME-AOT-BUNDLE-FP-V1\x00"); }
    else {
        b.append("WTIME-AOT-ARTIFACT-CACHE-FP-V2\x00");
        wrt::sha256(salt,b);
    }
    binary::write_u32le(b,5);
    b.append(producer_version);
    b.push(0);
    b.append(build_id);
    let arch = store_arch(target);
    let system = store_os(target);
    binary::write_u32le(b,(arch.len+1+system.len) as u32);
    b.append(arch);
    b.append("-");
    b.append(system);
    binary::write_u64le(b,store_compatibility(profile,false,[],target));
    if arch == "aarch64" {
        b.append("a64-neon-v1");
    } else {
        b.append("x64-isa-v2");
        binary::write_u32le(b,profile.isa);
    }
    b.append([store_level_byte(profile),0,0,3]); // level, backtracking, no inlining, copying collector
    store_feature_flags(b,effective_features(profile.features),true);
    b.push(profile.debug_info as u8);
    b.push(if profile.spectre { 1 } else { 0 });
    b.push(if profile.fuel { 1 } else { 0 });
    b.push(if profile.epoch { 1 } else { 0 });
    b.append([0,0]); // No incremental marking or protection keys
    binary::write_u64le(b,256);
    binary::write_u64le(b,4294967296);
    binary::write_u64le(b,33554432);
    binary::write_u64le(b,4194304);
    binary::write_u64le(b,3221225472);
    binary::write_u64le(b,33554432);
    b.append([0,0,0,0,0,0]); // Default version, no profile, no cross-module inlining
    wrt::sha256(b,out);
}

struct ModuleImage {
    start: i64 = 0,
    length: i64 = 0,
    identity: i64 = -1,
    isa: u32 = 0,
}

fn module_envelope(data: const u8[:], version: const u8[:], image: ModuleImage&) -> const u8[:] {
    let bad = "invalid serialized wtime-aot-host module magic";
    if data.len < 20 { return bad; }
    let v3 = data.len >= 24 && ends_with(data,"WTMS0003");
    let trailer: i64 = if v3 { 24 } else if ends_with(data,"WTMS0002") { 20 } else { 0 };
    if trailer == 0 && !starts_with(data,"WTMS0001") { return bad; }
    let n = binary::u32le(data,if trailer == 0 { 8 } else { data.len-20 }) as i64;
    if n > MAX_VERSION { return "corrupt serialized module version length"; }
    var start: i64 = 0;
    var at: i64 = 12;
    if trailer == 0 {
        start = 20+n;
        if data.len < start { return "truncated serialized module header"; }
    } else {
        let size = binary::u64le(data,data.len-16);
        if size > 0xffffffffffffffff-((n+trailer) as u64) { return "corrupt serialized module trailer"; }
        if n+trailer > data.len || size != ((data.len-n-trailer) as u64) { return "serialized module payload length mismatch"; }
        at = size as i64;
    }
    let ver = data[at..at+n];
    let mismatch = "serialized module version mismatch with Engine";
    if !starts_with(ver,version) { return mismatch; }
    var identity: i64 = -1;
    if ver.len != version.len {
        if ver.len != version.len+40 || ver[version.len..version.len+8] != SOURCE_TAG { return mismatch; }
        identity = at+version.len+8;
    }
    if trailer == 0 && binary::u64le(data,12+n) != ((data.len-start) as u64) {
        return "serialized module payload length mismatch";
    }
    image = ModuleImage { start: start, length: if trailer == 0 { data.len-start } else { at },
        identity: identity, isa: if v3 { binary::u32le(data,data.len-24) } else { 0 } };
    return "";
}

root struct ComponentBundle {
    component_end: i64 = 0,
    entries: ModuleImage[>..] = [],
}

// Validate every range before examining the module envelopes. All offsets
// in the result are relative to the original bundle. This is a read-only
// format check, and makes no decision about trusting native code.
fn inspect_bundle(data: const u8[:], version: const u8[:], fingerprint: const u8[:],
    out: ComponentBundle&, error: u8[>..]&) -> bool {
    if data.len > MAX_BUNDLE { format(error,"precompiled bundle size ",data.len," exceeds limit ",MAX_BUNDLE); return false; }
    if data.len < 96 { error.append("truncated or invalid precompiled component bundle header"); return false; }
    if !starts_with(data,BUNDLE_MAGIC) { error.append("invalid precompiled component bundle magic (expected WTCMP01)"); return false; }
    let format_version = binary::u32le(data,8);
    if format_version != 1 {
        format(error,"unsupported precompiled component bundle version ",format_version," (expected 1)");
        return false;
    }
    if version.len < 8 || data[12..20] != version[..8] {
        error.append("precompiled component bundle compatibility hash mismatch with Engine");
        return false;
    }
    if data[20..52] != fingerprint {
        error.append("precompiled component bundle configuration fingerprint mismatch with Engine");
        return false;
    }
    var digest: u8[>..] = [];
    wrt::sha256(data[84..],digest);
    if data[52..84] != digest {
        error.append("precompiled component bundle SHA-256 integrity check failed");
        return false;
    }
    let n = binary::u64le(data,84);
    let count = binary::u32le(data,92) as i64;
    if count > MAX_MODULES {
        format(error,"precompiled component bundle module count ",count," exceeds limit ",MAX_MODULES);
        return false;
    }
    if n > 0xffffffffffffffff-96 { error.append("precompiled component byte range overflow"); return false; }
    if n > ((data.len-96) as u64) {
        error.append("precompiled component bundle truncated in component payload");
        return false;
    }
    let end = 96+(n as i64);
    var pos = end;
    var entries: ModuleImage[>..] = [];
    for i in count {
        if data.len-pos < 40 { error.append("precompiled component bundle truncated in module entry header"); return false; }
        let length = binary::u64le(data,pos+32);
        pos += 40;
        if length > 0xffffffffffffffff-(pos as u64) {
            error.append("precompiled bundle module artifact offset overflow");
            return false;
        }
        if length > ((data.len-pos) as u64) {
            error.append("precompiled component bundle truncated in module artifact payload");
            return false;
        }
        entries.push(ModuleImage { start: pos, length: length as i64, .. });
        pos += length as i64;
    }
    if pos != data.len {
        error.append("precompiled component bundle contains trailing bytes after last module entry");
        return false;
    }
    for i in entries.len {
        let start = entries[i].start;
        var image = ModuleImage {};
        let msg = module_envelope(data[start..start+entries[i].length],version,image);
        if msg.len != 0 { error.append(msg); return false; }
        if image.identity < 0 {
            error.append("precompiled component bundle core Module artifact lacks source Wasm SHA-256 identity");
            return false;
        }
        image.identity += start;
        image.start += start;
        if data[image.identity..image.identity+32] != data[start-40..start-8] {
            error.append("precompiled component bundle core Module artifact source Wasm SHA-256 mismatch with entry digest");
            return false;
        }
        entries[i] = image;
    }
    out.component_end = end;
    out.entries.clear();
    out.entries.append(entries);
    return true;
}

fn write_module_image(out: u8[>..]&, data: const u8[:], version: const u8[:], identity: const u8[:], isa: u32) -> bool {
    if identity.len != 0 && identity.len != 32 { return false; }
    let n = if identity.len == 0 { version.len } else { version.len+40 };
    if n > MAX_VERSION { return false; }
    out.append(data);
    out.append(version);
    if identity.len != 0 {
        out.append(SOURCE_TAG);
        out.append(identity);
    }
    binary::write_u32le(out,isa);
    binary::write_u32le(out,n as u32);
    binary::write_u64le(out,data.len as u64);
    out.append("WTMS0003");
    return true;
}

// Write a v1 component bundle around v3 module images. Image offsets
// refer to the supplied backing store. Pass an empty output buffer.
fn write_bundle(out: u8[>..]&, component: const u8[:], data: const u8[:], entries: const ModuleImage[:],
    version: const u8[:], fingerprint: const u8[:]) -> bool {
    if out.len != 0 || version.len < 8 || version.len > MAX_VERSION-40 || fingerprint.len != 32 ||
        component.len > MAX_BUNDLE-96 || entries.len > MAX_MODULES { return false; }
    var size = 96+component.len;
    for entry in entries {
        if entry.start < 0 || entry.length < 0 || entry.start > data.len-entry.length ||
            entry.identity < 0 || entry.identity > data.len-32 { return false; }
        size += 40+version.len+40+24;
        if entry.length > MAX_BUNDLE-size { return false; }
        size += entry.length;
    }
    out.append(BUNDLE_MAGIC);
    binary::write_u32le(out,1);
    out.append(version[..8]);
    out.append(fingerprint);
    out.resize(84,0);
    binary::write_u64le(out,component.len as u64);
    binary::write_u32le(out,entries.len as u32);
    out.append(component);
    for entry in entries {
        let hash = data[entry.identity..entry.identity+32];
        out.append(hash);
        binary::write_u64le(out,(entry.length+version.len+40+24) as u64);
        if !write_module_image(out,data[entry.start..entry.start+entry.length],version,hash,entry.isa) { return false; }
    }
    var digest: u8[>..] = [];
    wrt::sha256(out[84..],digest);
    out[52..84].move_from(digest);
    return true;
}
