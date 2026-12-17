namespace wcomp;

import std;
import runtime.store;
import component.linker;
import component.error;
import component.instance;
import component.native;
import component.scope;
import component.resource;
import component.reader;
import aot.serialized;

// Use a single binding arena for live guest functions, nominal resource
// types and destructors. Export groups are local to this context. Import
// definitions are private to the next member, just like cloning a linker.
fn context_imports(inst: ComponentInstance&) {
    let l = &inst.bindings;
    inst.context_imports = new_bag(l);
    let count = l.members.len;
    for i in count {
        var b = l.members[i];
        if b.group != 0 { continue; }
        b.group = inst.context_imports;
        l.members.push(b);
    }
}

fn begin_context(eng: const wrt::Engine&, store_id: u64, host: const ComponentLinker&,
    inst: ComponentInstance&, limits: ComponentLimits = ComponentLimits {}) -> ComponentError {
    if inst.context_engine != 0 || inst.store_id != 0 || inst.bindings.groups != 0 || inst.bindings.members.len != 0 {
        return link_error("component context already used");
    }
    if eng.engine_id == 0 || host.store_bound { return link_error("invalid context engine or Store-bound host"); }
    inst.context_engine = eng.engine_id;
    inst.store_id = store_id;
    inst.limits = limits;
    inst.resources.max_handles = limits.max_resource_handles;
    copy_linker(host,inst.bindings);
    inst.bindings.store_bound = true;
    for r in host.resources {
        register_type(inst.resources,r.id,host.names[r.name.start..r.name.end],false,r.destructor);
    }
    context_imports(inst);
    return ComponentError {};
}

fn define_instance_from(inst: ComponentInstance&, name: const u8[:], provider: i64,
    exported: const u8[:]) -> ComponentError {
    if inst.context_failed || provider < 0 || provider >= inst.context_exports.len { return link_error("unknown component provider"); }
    let l = &inst.bindings;
    let member = binding_index(l,inst.context_exports[provider],exported,5);
    if member < 0 { return link_error("missing guest instance export"); }
    if binding_index(l,inst.context_imports,name,0,false) >= 0 { return link_error("duplicate component import"); }
    let index = l.members[member].index;
    bind_member(l,inst.context_imports,name,5,index);
    return ComponentError {};
}

fn context_member<H>(eng: wrt::Engine&, inst: ComponentInstance&, pre: const ComponentPre&) -> ComponentError {
    if inst.context_engine == 0 || inst.context_failed || eng.engine_id != inst.context_engine ||
        pre.engine_id != inst.context_engine || !pre.compiled {
        return link_error("component was not compiled for this context");
    }
    var modules: i64[>..] = [];
    for idx in pre.modules {
        modules.push(if idx < 0 || pre.native_images.len == 0 { idx } else { inst.context_next_image+idx });
    }
    var v = CompState { retain_all: true, .. };
    let group = new_bag(inst.bindings);
    let err = eval_sections(eng,inst,v,pre.component,0,pre.component.sections.len,inst.context_imports,group,modules,H);
    if err.kind != ComponentErrorKind.None {
        // Starts may already have run. Never retry a partially linked graph.
        inst.context_failed = true;
        return err;
    }
    inst.context_exports.push(group);
    inst.context_next_image += pre.native_images.len;
    inst.exports = group;
    context_imports(inst);
    return ComponentError {};
}

// Native modules publish frame pointers at instantiation. Resolve the
// graph once without a Store to reserve all frame storage before any
// starts run. The interpreter needs no reservation.
root struct ContextImages {
    images: waot::ModuleImage[>..] = [],
    bytes: u8[>..] = [],
    order: i64[>..] = [],
}

fn plan_context_member(eng: wrt::Engine&, inst: ComponentInstance&, pre: const ComponentPre&,
    batch: ContextImages&) -> ComponentError {
    if inst.store_id != 0 || inst.context_next_image != batch.images.len || pre.native_images.len == 0 {
        return link_error("native context planning requires an unused Store and native images");
    }
    let err = context_member(eng,inst,pre) { kind,target,scope,it =>
        if kind == 2 { batch.order.push(lookup(scope,CORE_MODULE,it.index)); }
        plan_item(kind,target,scope,it)
    };
    if err.kind != ComponentErrorKind.None { return err; }
    for image in pre.native_images {
        var entry = image;
        entry.start += batch.bytes.len;
        batch.images.push(entry);
    }
    batch.bytes.append(pre.native_bytes);
    return ComponentError {};
}

fn reserve_context(eng: wrt::Engine&, inst: ComponentInstance&, batch: const ContextImages&) -> ComponentError {
    if inst.context_failed || inst.context_engine != eng.engine_id || inst.store_id == 0 || inst.context_exports.len != 0 || inst.native_modules.len != 0 {
        return link_error("native component context already used or uninitialized");
    }
    let err = native_modules(eng,inst,batch.bytes,batch.images,batch.order);
    if err.kind != ComponentErrorKind.None { inst.context_failed = true; release_native(inst); }
    return err;
}

fn instantiate_with_context<H>(eng: wrt::Engine&, s: wrt::Store&, inst: ComponentInstance&,
    pre: const ComponentPre&) -> ComponentError {
    if inst.store_id == 0 || inst.store_id != s.store_id || s.engine_id != inst.context_engine {
        return link_error("component context belongs to another Store");
    }
    if (pre.native_images.len == 0) != (inst.native_modules.len == 0) ||
        pre.native_images.len > inst.native_modules.len-inst.context_next_image {
        return link_error("missing native context reservation");
    }
    for image,i in pre.native_images {
        let start = inst.native_modules[inst.context_next_image+i].start+96;
        if inst.native_modules[inst.context_next_image+i].length != image.length ||
            inst.native_data[start..start+image.length] != pre.native_bytes[image.start..image.start+image.length] {
            return link_error("native context image differs from reservation");
        }
    }
    return context_member(eng,inst,pre) { kind,target,scope,it =>
        execute_item(eng,s,pre.component,kind,target,scope,it,H)
    };
}
