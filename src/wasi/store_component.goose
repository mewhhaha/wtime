namespace wwasi;

import std;
import aot.serialized;
import component.precompiled;
import component.instance;
import component.reader;
import runtime.store;
import wasi.native;
import wasi.build_id;
import wasi.store_target;

// Keep the metadata arena private to this handle. Deserialization owns a
// copy of the input so callers may release the file before reconstruction.
root struct PrecompiledBundle {
    metadata: waot::ComponentBundle&,
    bytes: u8[>..] = [],
    version: u8[>..] = [],
    engine_id: u64 = 0,
}

fn inspect_trusted_bundle(raw: const u8[:], profile: waot::StoreProfile, bundle: waot::ComponentBundle&,
    version: u8[>..]&, error: u8[>..]&) -> bool {
    let mask = native_store_cpu();
    if mask < 0 { error.append("native Store requires Linux x64"); return false; }
    var fp: u8[>..] = [];
    waot::store_version(profile,version,false,[],STORE_TARGET);
    waot::store_fingerprint(profile,BUNDLE_BUILD_ID,fp,"",STORE_TARGET);
    if !SALTED_BUILD && raw.len >= 52 && raw[20..52] != fp {
        var rust = profile;
        rust.isa = mask as u32;
        fp.clear();
        waot::store_fingerprint(rust,RUST_STORE_V015,fp,"",STORE_TARGET);
        if raw[20..52] != fp {
            fp.clear();
            waot::store_fingerprint(rust,RUST_STORE_MAIN,fp,"",STORE_TARGET);
        }
    }
    if !waot::inspect_bundle(raw,version,fp,bundle,error) { return false; }
    for image in bundle.entries {
        if (image.isa & (mask as u32)) != image.isa { error.append("unsupported native CPU features"); return false; }
    }
    return true;
}

// The caller must trust the producer and the complete native image. The
// checksums and profile binding do not authenticate the producer.
fn deserialize_trusted_bundle(eng: const wrt::Engine&, raw: const u8[:], profile: waot::StoreProfile,
    out: PrecompiledBundle&, error: u8[>..]&) -> bool {
    if eng.engine_id == 0 { error.append("component plan requires an initialized engine"); return false; }
    if out.engine_id != 0 { error.append("precompiled bundle already used"); return false; }
    out.version.clear();
    if !inspect_trusted_bundle(raw,profile,out.metadata,out.version,error) { return false; }
    out.bytes.append(raw);
    out.engine_id = eng.engine_id;
    return true;
}

fn adopt_component_bundle(eng: const wrt::Engine&, raw: const u8[:], bundle: const waot::ComponentBundle&,
    version: const u8[:], plan: wcomp::ComponentPre&, error: u8[>..]&, limits: wcomp::ComponentLimits) -> bool {
    if eng.engine_id == 0 { error.append("component plan requires an initialized engine"); return false; }
    if plan.engine_id != 0 || plan.host.members.len != 0 { error.append("component plan already used"); return false; }
    if !wcomp::unpack_component(raw,bundle,plan.component,error,limits) { return false; }
    plan.limits = limits;
    plan.bundle_version.append(version);
    plan.native_images.append(bundle.entries);
    plan.native_bytes.append(raw);
    finish_native_plan(eng,plan);
    return true;
}

fn from_precompiled_bundle(eng: const wrt::Engine&, bundle: const PrecompiledBundle&, plan: wcomp::ComponentPre&,
    error: u8[>..]&, limits: wcomp::ComponentLimits = wcomp::ComponentLimits {}) -> bool {
    if bundle.engine_id == 0 || bundle.engine_id != eng.engine_id {
        error.append("PrecompiledBundle was deserialized for a different Engine");
        return false;
    }
    return adopt_component_bundle(eng,bundle.bytes,bundle.metadata,bundle.version,plan,error,limits);
}

// Keep the CLI path to one owned copy. The input stays live throughout
// inspection and reconstruction.
fn load_trusted_component(eng: const wrt::Engine&, raw: const u8[:], limits: wrt::ExecutionLimits, spectre: bool,
    plan: wcomp::ComponentPre&, error: u8[>..]&) -> bool {
    let profile = waot::StoreProfile { fuel: limits.has_fuel,epoch: limits.timeout_ns >= 0 || limits.interrupt_word != 0,spectre: spectre, .. };
    var version: u8[>..] = [];
    var bundle = waot::ComponentBundle {};
    return inspect_trusted_bundle(raw,profile,bundle,version,error) &&
        adopt_component_bundle(eng,raw,bundle,version,plan,error,plan.limits);
}

// Rebuild the module envelopes and digest from the plan, retaining the
// validated producer fingerprint. No compiler is linked into this path.
fn serialize_precompiled_component(eng: const wrt::Engine&, plan: const wcomp::ComponentPre&,
    out: u8[>..]&, error: u8[>..]&) -> bool {
    if !plan.compiled || plan.engine_id != eng.engine_id || plan.bundle_version.len == 0 {
        error.append("component was not loaded from a bundle by this engine");
        return false;
    }
    if !waot::write_bundle(out,plan.component.bytes,plan.native_bytes,plan.native_images,
        plan.bundle_version,plan.native_bytes[20..52]) {
        error.append("cannot serialize precompiled component bundle");
        return false;
    }
    return true;
}

fn finish_native_plan(eng: const wrt::Engine&, plan: wcomp::ComponentPre&) {
    plan.engine_id = eng.engine_id;
    plan.modules.resize(plan.component.sections.len,-1);
    var n: i64 = 0;
    for sec, i in plan.component.sections {
        if sec.id == 1 { plan.modules[i] = n; n += 1; }
    }
    plan.compiled = true;
}
