namespace wwasi;

import std;
import binary;
import runtime.digest;
import aot.serialized;
import wasi.command_compile;
import wasi.store_target;
import aot.store_elf;
import wasi.native;
import wasi.build_id;

// The local disk cache uses a build salt in addition to the portable
// component fingerprint. Never derive either identity from a cache file.
fn cache_identity(profile: waot::StoreProfile, src: const u8[:], fp: u8[>..]&, key: u8[>..]&, component: bool) {
    waot::store_fingerprint(profile,BUNDLE_BUILD_ID,fp,CACHE_BUILD_ID,STORE_TARGET);
    var b: u8[>..] = [];
    b.append("WTIME-AOT-ARTIFACT-KEY-V1\x00");
    b.append(fp);
    if component { b.append("component-gc-v1"); }
    binary::write_u32le(b,5);
    let arch = waot::store_arch(STORE_TARGET);
    let system = waot::store_os(STORE_TARGET);
    binary::write_u32le(b,(arch.len+1+system.len) as u32);
    b.append(arch);
    b.push('-');
    b.append(system);
    b.push(0); // inline context restore
    binary::write_u32le(b,0); // default order
    binary::write_u64le(b,src.len as u64);
    b.append(src);
    wrt::sha256(b,key);
}

fn read_cache_entry(fd: i64, data: u8[>..]&) -> bool {
    var stat: u8[144] = [0;144];
    if native_read(stat,fd,0,3) != 144 { return false; }
    let size = binary::u64le(stat,48) as! i64;
    if size < 120 || size > waot::MAX_BUNDLE { return false; }
    var buf: u8[4096] = [0;4096];
    while data.len <= size {
        let n = native_read(buf,fd,data.len,0);
        if n == -4 { continue; }
        if n <= 0 { return n == 0 && data.len == size; }
        if n > size-data.len { return false; }
        data.append(buf[..n]);
    }
    return false;
}

fn cached_elf(dir: i64, name: const u8[:], fp: const u8[:], key: const u8[:], version: const u8[:],
    identity: const u8[:], elf: u8[>..]&) -> bool {
    let fd = native_cache_entry(dir,name,"");
    if fd < 0 { return false; }
    var data: u8[>..] = [];
    let ok = read_cache_entry(fd,data);
    let _ = native_ctl(fd,0,0);
    if !ok || data[..8] != "WTAOTC01" || binary::u32le(data,8) != 1 || binary::u32le(data,12) != 5 ||
        data[16..48] != fp || data[48..80] != key || binary::u64le(data,112) != ((data.len-120) as u64) { return false; }
    let payload = data[120..];
    var digest: u8[>..] = [];
    wrt::sha256(payload,digest);
    if data[80..112] != digest || !ends_with(payload,"WTMS0003") { return false; }
    var image = waot::ModuleImage {};
    if waot::module_envelope(payload,version,image).len != 0 || image.isa != 0 || image.identity < 0 ||
        payload[image.identity..image.identity+32] != identity { return false; }
    var layout = waot::StoreElf {};
    let raw = payload[image.start..image.start+image.length];
    if !waot::store_elf(raw,layout,waot::store_arch(STORE_TARGET) == "aarch64") { return false; }
    elf.append(raw);
    return true;
}

fn compile_cached(src: const u8[:], profile: waot::StoreProfile, elf: u8[>..]&, msg: u8[>..]&,
    dir: i64, component: bool = false) -> bool {
    if dir < 0 { return compile_cache_image(src,profile,elf,msg,component); }
    var fp: u8[>..] = [];
    var key: u8[>..] = [];
    var name: u8[>..] = [];
    var version: u8[>..] = [];
    var identity: u8[>..] = [];
    cache_identity(profile,src,fp,key,component);
    wrt::digest_hex(key,name);
    waot::store_version(profile,version,false,[],STORE_TARGET);
    wrt::sha256(src,identity);
    if cached_elf(dir,name,fp,key,version,identity,elf) { return true; }
    if !compile_cache_image(src,profile,elf,msg,component) { return false; }
    // A failed cache publication never invalidates a successful compile.
    if elf.len > waot::MAX_BUNDLE-120-64-version.len { return true; }
    var payload: u8[>..] = [];
    if !waot::write_module_image(payload,elf,version,identity,0) { return true; }
    var data: u8[>..] = [];
    data.append("WTAOTC01");
    binary::write_u32le(data,1);
    binary::write_u32le(data,5);
    data.append(fp);
    data.append(key);
    wrt::sha256(payload,data);
    binary::write_u64le(data,payload.len as u64);
    data.append(payload);
    let _ = native_cache_entry(dir,name,data);
    return true;
}

fn cache_open(path: const u8[:], embedding: bool, msg: u8[>..]&) -> i64 {
    if path.len == 0 { return -1; }
    let dir = native_cache_dir(path,if embedding { 1 } else { 0 });
    if dir >= 0 { return dir; }
    if dir == -20 { msg.append("artifact cache path is not a directory"); }
    else if dir == -40 { msg.append("artifact cache directory must not be a symlink"); }
    else if dir == -13 { msg.append("artifact cache directory is not owned by the current user"); }
    else if dir == -100 { msg.append("artifact cache directory path must not contain '..' components"); }
    else if dir == -101 { msg.append("artifact cache directory path traverses a symlink or reparse point"); }
    else if dir == -102 { msg.append("artifact cache directory must not be a symlink or reparse point"); }
    else if dir == -103 { msg.append("private artifact cache subdirectory does not enforce an owner-only protected DACL"); }
    else if dir == -104 { msg.append("artifact cache ancestor path is not a directory"); }
    else if dir == -105 { msg.append("artifact cache directory path must have a valid Windows root directory"); }
    else if dir == -106 { msg.append("artifact cache directory path contains an invalid component"); }
    else { format(msg,"failed to open artifact cache directory '",path,"'"); }
    return -2;
}
