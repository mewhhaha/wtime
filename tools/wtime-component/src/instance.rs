//! Compiled [`Component`] representation, instantiation engine, and [`ComponentInstance`].

use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};

use wtime_runtime::{
    External, Func, Global, Linker, Memory, Module, RunOutcome, Store, Table, Value,
};
use wtime_types::{FuncType as CoreFuncType, ValType as CoreValType};

use crate::async_abi::{
    AsyncEventCode, AsyncResultCode, AsyncStateTable, SubtaskState, pack_handle_pair,
};
use crate::binary::{
    DecodedComponent, DecodedSection, decode_and_validate, validate_async_builtin_options,
    validate_canon_options,
};
use crate::canon::{
    CanonRuntimeOptions, FlatCursor, MAX_FLAT_PARAMS, alignment, alloc_guest, byte_size,
    check_aligned_range, checked_elem_ptr, core_func_type_for_async_lower,
    core_func_type_for_lower, core_func_type_for_task_return, ensure_memory32, flat_types,
    invoke_lifted, lift_flat, lift_lowered_args, load_from_memory, load_string, lower_flat,
    lower_lowered_result, store_to_memory, write_bytes,
};
use crate::linker::{
    ComponentLinker, HostCallContext, HostFunc, HostInstance, func_types_compatible,
};
use crate::resource::{
    ActiveCallScope, CallBorrowScope, ResourceDestructor, ResourceTable, fresh_resource_type_id,
};
use crate::types::{
    Alias, CanonFunc, ComponentError, ComponentFuncType, ComponentLimits, ComponentResult,
    ComponentType, CoreInstanceExpr, CoreSort, CoreType, ExternDesc, InstanceExpr,
    InstanceTypeDecl, RawComponentType, RawDefinedType, RawFuncType, RawValType, ResourceTypeId,
    Sort, TypeBound, ValType, VariantCase,
};
use crate::value::{ComponentVal, ResourceHandle};

/// A decoded and statically validated WebAssembly Component ready for instantiation.
#[derive(Clone, Debug)]
pub struct Component {
    decoded: Arc<DecodedComponent>,
    limits: ComponentLimits,
}

impl Component {
    /// Decodes and validates a Component Model binary using default [`ComponentLimits`].
    pub fn from_binary(bytes: &[u8]) -> ComponentResult<Self> {
        Self::from_binary_with_limits(bytes, ComponentLimits::default())
    }

    /// Decodes and validates a Component Model binary using explicit [`ComponentLimits`].
    pub fn from_binary_with_limits(bytes: &[u8], limits: ComponentLimits) -> ComponentResult<Self> {
        let decoded = decode_and_validate(bytes, &limits)?;
        Ok(Self {
            decoded: Arc::new(decoded),
            limits,
        })
    }

    /// Returns the underlying [`DecodedComponent`] AST.
    pub fn decoded(&self) -> &DecodedComponent {
        &self.decoded
    }

    /// Returns the [`ComponentLimits`] validated for this component.
    pub fn limits(&self) -> ComponentLimits {
        self.limits
    }
}

/// A live callable Component Model function (either host-implemented or `canon lift`-ed from guest Wasm).
#[derive(Clone)]
pub enum ComponentFunc {
    /// Host function registered on a [`ComponentLinker`].
    Host(HostFunc),
    /// Guest core WebAssembly function wrapped via `canon lift`.
    Lifted {
        /// Underlying guest core WebAssembly function.
        core_func: Func,
        /// Component function signature.
        ty: Box<ComponentFuncType>,
        /// Resolved canonical options (memory, realloc, post-return, string encoding).
        opts: Box<CanonRuntimeOptions>,
        /// Shared component resource table.
        resources: Arc<Mutex<ResourceTable>>,
        /// `true` when lifted with the `async` canonical option.
        is_async: bool,
        /// Optional core callback function when lifted with `async` + `callback`.
        callback: Option<Func>,
        /// Shared Component Model Async handle table for this component instance.
        async_state: Arc<Mutex<AsyncStateTable>>,
    },
}

impl ComponentFunc {
    /// Returns this function's resolved [`ComponentFuncType`].
    pub fn ty(&self) -> &ComponentFuncType {
        match self {
            Self::Host(h) => &h.ty,
            Self::Lifted { ty, .. } => ty,
        }
    }

    /// Invokes this component function with `args` inside `store`.
    pub fn call(
        &self,
        store: &mut Store,
        resources: &Arc<Mutex<ResourceTable>>,
        args: &[ComponentVal],
    ) -> ComponentResult<Option<ComponentVal>> {
        match self {
            Self::Host(h) => {
                let mut ctx = HostCallContext::new(store, resources);
                (h.callback)(&mut ctx, args)
            }
            Self::Lifted {
                core_func,
                ty,
                opts,
                resources: res,
                is_async: false,
                ..
            } => invoke_lifted(store, *core_func, ty, opts, res, args),
            Self::Lifted {
                core_func,
                ty,
                opts,
                resources: res,
                is_async: true,
                async_state,
                ..
            } => invoke_async_lifted(store, *core_func, ty, opts, res, async_state, args),
        }
    }
}

/// Resolved type entry tracked inside an instantiating component scope.
#[derive(Clone)]
pub(crate) enum ResolvedType {
    Val(ValType),
    Func(ComponentFuncType),
    Resource(ResourceTypeId),
    Instance(Vec<InstanceTypeDecl>),
    Component,
}

/// Any exported item of an instantiated component or host interface.
#[derive(Clone)]
pub enum ComponentExport {
    /// Exported component function.
    Func(ComponentFunc),
    /// Exported nested component instance / interface.
    Instance(ComponentInstanceBag),
    /// Exported value.
    Value(ComponentVal),
    /// Exported resource type identity.
    ResourceType(ResourceTypeId),
    /// Exported value or function type.
    Type(ComponentType),
    /// Exported nested component definition.
    Component(DecodedComponent),
    /// Exported core WebAssembly module.
    CoreModule(Module),
}

/// Bag of named exports produced by an instantiated component or inline instance expression.
#[derive(Clone, Default)]
pub struct ComponentInstanceBag {
    pub(crate) exports: BTreeMap<String, ComponentExport>,
}

impl ComponentInstanceBag {
    /// Looks up a named export inside this instance bag.
    pub fn get(&self, name: &str) -> Option<&ComponentExport> {
        self.exports.get(name)
    }

    /// Looks up an exported component function by name.
    pub fn get_func(&self, name: &str) -> Option<&ComponentFunc> {
        match self.exports.get(name) {
            Some(ComponentExport::Func(f)) => Some(f),
            _ => None,
        }
    }

    /// Looks up an exported nested instance by name.
    pub fn get_instance(&self, name: &str) -> Option<&ComponentInstanceBag> {
        match self.exports.get(name) {
            Some(ComponentExport::Instance(i)) => Some(i),
            _ => None,
        }
    }

    /// Looks up an exported nominal resource type ID by name.
    pub fn get_resource_type(&self, name: &str) -> Option<ResourceTypeId> {
        match self.exports.get(name) {
            Some(ComponentExport::ResourceType(id)) => Some(*id),
            Some(ComponentExport::Type(ComponentType::Resource(id))) => Some(*id),
            _ => None,
        }
    }

    /// Lists all export names in lexicographical order.
    pub fn export_names(&self) -> Vec<&str> {
        self.exports.keys().map(String::as_str).collect()
    }
}

/// An instantiated WebAssembly Component bound to a [`Store`], [`ResourceTable`], and
/// [`AsyncStateTable`].
#[derive(Clone)]
pub struct ComponentInstance {
    exports: ComponentInstanceBag,
    resources: Arc<Mutex<ResourceTable>>,
    async_state: Arc<Mutex<AsyncStateTable>>,
}

impl std::fmt::Debug for ComponentInstance {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ComponentInstance")
            .field("exports", &self.exports.export_names())
            .finish()
    }
}

impl ComponentInstance {
    /// Returns the shared [`ResourceTable`] backing all resources in this component instance.
    pub fn resources(&self) -> &Arc<Mutex<ResourceTable>> {
        &self.resources
    }

    /// Returns the shared [`AsyncStateTable`] backing Component Model Async handles in this
    /// component instance.
    pub fn async_state(&self) -> &Arc<Mutex<AsyncStateTable>> {
        &self.async_state
    }

    /// Returns the top-level export bag of this component instance.
    pub fn exports(&self) -> &ComponentInstanceBag {
        &self.exports
    }

    /// Looks up a top-level exported component function by name.
    pub fn get_func(&self, name: &str) -> ComponentResult<&ComponentFunc> {
        self.exports
            .get_func(name)
            .ok_or_else(|| ComponentError::link(format!("unknown exported function '{name}'")))
    }

    /// Looks up a top-level exported interface/instance by name.
    pub fn get_instance(&self, name: &str) -> ComponentResult<&ComponentInstanceBag> {
        self.exports
            .get_instance(name)
            .ok_or_else(|| ComponentError::link(format!("unknown exported instance '{name}'")))
    }

    /// Looks up a top-level exported resource type by name.
    pub fn get_resource_type(&self, name: &str) -> ComponentResult<ResourceTypeId> {
        self.exports
            .get_resource_type(name)
            .ok_or_else(|| ComponentError::link(format!("unknown exported resource type '{name}'")))
    }

    /// Invokes a top-level exported component function by name.
    pub fn call(
        &self,
        store: &mut Store,
        name: &str,
        args: &[ComponentVal],
    ) -> ComponentResult<Option<ComponentVal>> {
        let func = self.get_func(name)?.clone();
        func.call(store, &self.resources, args)
    }

    /// Invokes a function exported inside a named interface instance (e.g. `wasi:cli/run@0.2.0`, `"run"`).
    pub fn call_interface(
        &self,
        store: &mut Store,
        interface: &str,
        func_name: &str,
        args: &[ComponentVal],
    ) -> ComponentResult<Option<ComponentVal>> {
        let iface = self.get_instance(interface)?;
        let func = iface
            .get_func(func_name)
            .ok_or_else(|| {
                ComponentError::link(format!(
                    "unknown function '{func_name}' on exported interface '{interface}'"
                ))
            })?
            .clone();
        func.call(store, &self.resources, args)
    }

    /// Drops a resource handle owned by the host, invoking any guest or host destructor
    /// after releasing the [`ResourceTable`] mutex.
    pub fn drop_resource(&self, store: &mut Store, handle: ResourceHandle) -> ComponentResult<()> {
        let pending = {
            let mut guard = self
                .resources
                .lock()
                .map_err(|_| ComponentError::resource("resource table lock poisoned"))?;
            guard.drop_handle(handle.type_id, handle.table_id)?
        };
        if let Some(dtor) = pending {
            dtor.invoke(store)?;
        }
        Ok(())
    }
}

// -----------------------------------------------------------------------------
// Instantiation Engine
// -----------------------------------------------------------------------------

#[derive(Clone, Default)]
struct CoreInstanceBag {
    exports: BTreeMap<String, External>,
}

#[derive(Clone, Default)]
struct EvalScope {
    core_modules: Vec<Module>,
    core_instances: Vec<CoreInstanceBag>,
    core_funcs: Vec<Func>,
    core_memories: Vec<Memory>,
    core_tables: Vec<Table>,
    core_globals: Vec<Global>,
    core_types: Vec<CoreType>,

    components: Vec<DecodedComponent>,
    instances: Vec<ComponentInstanceBag>,
    types: Vec<ResolvedType>,
    funcs: Vec<ComponentFunc>,
    values: Vec<ComponentVal>,
}

#[derive(Clone)]
enum ImportBinding {
    Func(ComponentFunc),
    Instance(ComponentInstanceBag),
    Resource(ResourceTypeId),
    Type(ResolvedType),
    Value(ComponentVal),
    Component(DecodedComponent),
    CoreModule(Module),
}

pub(crate) fn instantiate_with_linker(
    linker: &ComponentLinker,
    store: &mut Store,
    component: &Component,
) -> ComponentResult<ComponentInstance> {
    let mut limits = linker.limits;
    // Respect tighter limits if component was compiled with tighter caps.
    limits.max_resource_handles = limits
        .max_resource_handles
        .min(component.limits.max_resource_handles);

    let mut table = ResourceTable::new(limits.max_resource_handles);
    for hr in linker.collect_all_resources() {
        table.register_type(hr.type_id, Some(hr.name), false, hr.dtor);
    }
    let resources = Arc::new(Mutex::new(table));
    let async_state = Arc::new(Mutex::new(AsyncStateTable::new(
        limits.max_resource_handles,
        limits.max_list_elements.min(65_536),
    )));

    let mut bindings = BTreeMap::new();
    for (name, hf) in &linker.funcs {
        bindings.insert(
            name.clone(),
            ImportBinding::Func(ComponentFunc::Host(hf.clone())),
        );
    }
    for (name, hi) in &linker.instances {
        bindings.insert(
            name.clone(),
            ImportBinding::Instance(host_instance_to_bag(hi)),
        );
    }
    for (name, hr) in &linker.resources {
        bindings.insert(name.clone(), ImportBinding::Resource(hr.type_id));
    }
    for (name, ty) in &linker.types {
        if let Some(rt) = component_type_to_resolved(ty) {
            bindings.insert(name.clone(), ImportBinding::Type(rt));
        }
    }
    for (name, m) in &linker.core_modules {
        bindings.insert(name.clone(), ImportBinding::CoreModule(m.clone()));
    }

    let mut outer = Vec::new();
    let exports = eval_component(
        linker,
        store,
        component.decoded(),
        &bindings,
        &resources,
        &async_state,
        &mut outer,
        limits,
    )?;

    Ok(ComponentInstance {
        exports,
        resources,
        async_state,
    })
}

fn host_instance_to_bag(hi: &HostInstance) -> ComponentInstanceBag {
    let mut exports = BTreeMap::new();
    for (name, hf) in &hi.funcs {
        exports.insert(
            name.clone(),
            ComponentExport::Func(ComponentFunc::Host(hf.clone())),
        );
    }
    for (name, hr) in &hi.resources {
        exports.insert(name.clone(), ComponentExport::ResourceType(hr.type_id));
    }
    for (name, ty) in &hi.types {
        exports.insert(name.clone(), ComponentExport::Type(ty.clone()));
    }
    for (name, sub) in &hi.instances {
        exports.insert(
            name.clone(),
            ComponentExport::Instance(host_instance_to_bag(sub)),
        );
    }
    ComponentInstanceBag { exports }
}

fn component_type_to_resolved(ty: &ComponentType) -> Option<ResolvedType> {
    match ty {
        ComponentType::Val(vt) => Some(ResolvedType::Val(vt.clone())),
        ComponentType::Func(ft) => Some(ResolvedType::Func(ft.clone())),
        ComponentType::Resource(id) => Some(ResolvedType::Resource(*id)),
        ComponentType::Instance(_) | ComponentType::Component { .. } => None,
    }
}

fn resolved_type_to_export(rt: &ResolvedType) -> ComponentExport {
    match rt {
        ResolvedType::Val(vt) => ComponentExport::Type(ComponentType::Val(vt.clone())),
        ResolvedType::Func(ft) => ComponentExport::Type(ComponentType::Func(ft.clone())),
        ResolvedType::Resource(id) => ComponentExport::ResourceType(*id),
        ResolvedType::Instance(_) => {
            ComponentExport::Type(ComponentType::Instance(Default::default()))
        }
        ResolvedType::Component => ComponentExport::Type(ComponentType::Component {
            imports: BTreeMap::new(),
            exports: BTreeMap::new(),
        }),
    }
}

#[allow(clippy::too_many_arguments)]
fn eval_component(
    linker: &ComponentLinker,
    store: &mut Store,
    decoded: &DecodedComponent,
    imports: &BTreeMap<String, ImportBinding>,
    resources: &Arc<Mutex<ResourceTable>>,
    async_state: &Arc<Mutex<AsyncStateTable>>,
    outer: &mut Vec<EvalScope>,
    limits: ComponentLimits,
) -> ComponentResult<ComponentInstanceBag> {
    let mut scope = EvalScope::default();
    let mut component_exports = BTreeMap::new();

    for section in &decoded.sections {
        match section {
            DecodedSection::Custom(_) => {}
            DecodedSection::CoreModule(bytes) => {
                let module = linker.engine.compile(bytes)?;
                scope.core_modules.push(module);
            }
            DecodedSection::CoreInstances(exprs) => {
                for expr in exprs {
                    let bag = match expr {
                        CoreInstanceExpr::Instantiate { module, args } => {
                            let compiled = scope
                                .core_modules
                                .get(*module as usize)
                                .ok_or_else(|| {
                                    ComponentError::link(format!(
                                        "core module index {module} out of bounds"
                                    ))
                                })?
                                .clone();
                            let mut core_linker = Linker::new(&linker.engine);
                            for (mod_name, inst_idx) in args {
                                let arg_bag = scope
                                    .core_instances
                                    .get(*inst_idx as usize)
                                    .ok_or_else(|| {
                                        ComponentError::link(format!(
                                            "core instance index {inst_idx} out of bounds"
                                        ))
                                    })?;
                                for (field_name, ext) in &arg_bag.exports {
                                    core_linker.define(mod_name, field_name, *ext)?;
                                }
                            }
                            let inst = core_linker.instantiate(store, &compiled)?;
                            let mut exports = BTreeMap::new();
                            for (name, ext) in inst.exports(store)? {
                                exports.insert(name, ext);
                            }
                            CoreInstanceBag { exports }
                        }
                        CoreInstanceExpr::FromExports(items) => {
                            let mut exports = BTreeMap::new();
                            for (name, sort, idx) in items {
                                let ext = match sort {
                                    CoreSort::Func => {
                                        External::Func(scope.core_funcs[*idx as usize])
                                    }
                                    CoreSort::Table => {
                                        External::Table(scope.core_tables[*idx as usize])
                                    }
                                    CoreSort::Memory => {
                                        External::Memory(scope.core_memories[*idx as usize])
                                    }
                                    CoreSort::Global => {
                                        External::Global(scope.core_globals[*idx as usize])
                                    }
                                    other => {
                                        return Err(ComponentError::link(format!(
                                            "unsupported inline core export sort {other:?}"
                                        )));
                                    }
                                };
                                exports.insert(name.clone(), ext);
                            }
                            CoreInstanceBag { exports }
                        }
                    };
                    scope.core_instances.push(bag);
                }
            }
            DecodedSection::CoreTypes(cts) => {
                scope.core_types.extend(cts.iter().cloned());
            }
            DecodedSection::Component(nested) => {
                scope.components.push((**nested).clone());
            }
            DecodedSection::Instances(exprs) => {
                for expr in exprs {
                    let bag = match expr {
                        InstanceExpr::Instantiate { component, args } => {
                            let nested = scope
                                .components
                                .get(*component as usize)
                                .ok_or_else(|| {
                                    ComponentError::link(format!(
                                        "component index {component} out of bounds"
                                    ))
                                })?
                                .clone();
                            let mut nested_imports = BTreeMap::new();
                            for (name, sort, idx) in args {
                                let binding = binding_from_sort(&scope, *sort, *idx)?;
                                nested_imports.insert(name.clone(), binding);
                            }
                            outer.push(scope.clone());
                            let res = eval_component(
                                linker,
                                store,
                                &nested,
                                &nested_imports,
                                resources,
                                async_state,
                                outer,
                                limits,
                            );
                            outer.pop();
                            res?
                        }
                        InstanceExpr::FromExports(items) => {
                            let mut exports = BTreeMap::new();
                            for (name, sort, idx) in items {
                                let exp = export_from_sort(&scope, *sort, *idx)?;
                                exports.insert(name.name.clone(), exp);
                            }
                            ComponentInstanceBag { exports }
                        }
                    };
                    scope.instances.push(bag);
                }
            }
            DecodedSection::Aliases(aliases) => {
                for alias in aliases {
                    eval_alias(alias, &mut scope, outer)?;
                }
            }
            DecodedSection::Types(raw_types) => {
                for raw in raw_types {
                    let resolved = resolve_raw_type(raw, &scope, resources)?;
                    scope.types.push(resolved);
                }
            }
            DecodedSection::Canonicals(canons) => {
                for canon in canons {
                    eval_canon(canon, &mut scope, store, resources, async_state, limits)?;
                }
            }
            DecodedSection::Start(start) => {
                let func = scope
                    .funcs
                    .get(start.func as usize)
                    .ok_or_else(|| {
                        ComponentError::link(format!(
                            "start func index {} out of bounds",
                            start.func
                        ))
                    })?
                    .clone();
                let mut call_args = Vec::with_capacity(start.args.len());
                for &vidx in &start.args {
                    let v = scope
                        .values
                        .get(vidx as usize)
                        .ok_or_else(|| {
                            ComponentError::link(format!("start arg value {vidx} out of bounds"))
                        })?
                        .clone();
                    call_args.push(v);
                }
                let result = func.call(store, resources, &call_args)?;
                if start.results > 0 {
                    let val = result.ok_or_else(|| {
                        ComponentError::link("start function expected result value but got none")
                    })?;
                    scope.values.push(val);
                }
            }
            DecodedSection::Imports(imp_list) => {
                for imp in imp_list {
                    let binding = imports.get(&imp.name.name).ok_or_else(|| {
                        ComponentError::link(format!(
                            "missing component import '{}'",
                            imp.name.name
                        ))
                    })?;
                    apply_import(&mut scope, outer, &imp.name.name, imp.desc, binding)?;
                }
            }
            DecodedSection::Exports(exp_list) => {
                for exp in exp_list {
                    let item = export_from_sort(&scope, exp.sort, exp.index)?;
                    component_exports.insert(exp.name.name.clone(), item.clone());
                    // Per Component Model spec, export also appends to the component's index space.
                    match item {
                        ComponentExport::Func(f) => scope.funcs.push(f),
                        ComponentExport::Instance(i) => scope.instances.push(i),
                        ComponentExport::Value(v) => scope.values.push(v),
                        ComponentExport::ResourceType(id) => {
                            scope.types.push(ResolvedType::Resource(id))
                        }
                        ComponentExport::Type(ct) => {
                            let rt = component_type_to_resolved(&ct)
                                .unwrap_or(ResolvedType::Instance(Vec::new()));
                            scope.types.push(rt);
                        }
                        ComponentExport::Component(c) => scope.components.push(c),
                        ComponentExport::CoreModule(m) => scope.core_modules.push(m),
                    }
                }
            }
        }
    }

    Ok(ComponentInstanceBag {
        exports: component_exports,
    })
}

fn binding_from_sort(scope: &EvalScope, sort: Sort, idx: u32) -> ComponentResult<ImportBinding> {
    let i = idx as usize;
    match sort {
        Sort::Func => Ok(ImportBinding::Func(scope.funcs[i].clone())),
        Sort::Instance => Ok(ImportBinding::Instance(scope.instances[i].clone())),
        Sort::Value => Ok(ImportBinding::Value(scope.values[i].clone())),
        Sort::Type => match &scope.types[i] {
            ResolvedType::Resource(id) => Ok(ImportBinding::Resource(*id)),
            other => Ok(ImportBinding::Type(other.clone())),
        },
        Sort::Component => Ok(ImportBinding::Component(scope.components[i].clone())),
        Sort::Core(CoreSort::Module) => {
            Ok(ImportBinding::CoreModule(scope.core_modules[i].clone()))
        }
        Sort::Core(other) => Err(ComponentError::link(format!(
            "unsupported component argument sort Core({other:?})"
        ))),
    }
}

fn export_from_sort(scope: &EvalScope, sort: Sort, idx: u32) -> ComponentResult<ComponentExport> {
    let i = idx as usize;
    match sort {
        Sort::Func => Ok(ComponentExport::Func(scope.funcs[i].clone())),
        Sort::Instance => Ok(ComponentExport::Instance(scope.instances[i].clone())),
        Sort::Value => Ok(ComponentExport::Value(scope.values[i].clone())),
        Sort::Type => Ok(resolved_type_to_export(&scope.types[i])),
        Sort::Component => Ok(ComponentExport::Component(scope.components[i].clone())),
        Sort::Core(CoreSort::Module) => {
            Ok(ComponentExport::CoreModule(scope.core_modules[i].clone()))
        }
        Sort::Core(other) => Err(ComponentError::link(format!(
            "unsupported component export sort Core({other:?})"
        ))),
    }
}

fn apply_import(
    scope: &mut EvalScope,
    outer: &[EvalScope],
    name: &str,
    desc: ExternDesc,
    binding: &ImportBinding,
) -> ComponentResult<()> {
    match (desc, binding) {
        (ExternDesc::Func(ty_idx), ImportBinding::Func(func)) => {
            let expected = match scope.types.get(ty_idx as usize) {
                Some(ResolvedType::Func(ft)) => ft,
                _ => {
                    return Err(ComponentError::link(format!(
                        "import '{name}' type {ty_idx} is not a function type"
                    )));
                }
            };
            if !func_types_compatible(func.ty(), expected) {
                return Err(ComponentError::link(format!(
                    "function import '{name}' type mismatch: host provides {:?}, component expects {:?}",
                    func.ty(),
                    expected
                )));
            }
            scope.funcs.push(func.clone());
            Ok(())
        }
        (ExternDesc::Instance(ty_idx), ImportBinding::Instance(bag)) => {
            if let Some(ResolvedType::Instance(decls)) = scope.types.get(ty_idx as usize).cloned() {
                validate_imported_instance(scope, outer, name, &decls, bag)?;
            }
            scope.instances.push(bag.clone());
            Ok(())
        }
        (ExternDesc::Type(TypeBound::SubResource), ImportBinding::Resource(id)) => {
            scope.types.push(ResolvedType::Resource(*id));
            Ok(())
        }
        (ExternDesc::Type(TypeBound::Eq(idx)), ImportBinding::Resource(id)) => {
            if let Some(ResolvedType::Resource(expected_id)) = scope.types.get(idx as usize)
                && expected_id != id
            {
                return Err(ComponentError::link(format!(
                    "resource type import '{name}' nominal mismatch"
                )));
            }
            scope.types.push(ResolvedType::Resource(*id));
            Ok(())
        }
        (ExternDesc::Type(TypeBound::Eq(idx)), ImportBinding::Type(rt)) => {
            let _ = idx;
            scope.types.push(rt.clone());
            Ok(())
        }
        (ExternDesc::Value(_), ImportBinding::Value(v)) => {
            scope.values.push(v.clone());
            Ok(())
        }
        (ExternDesc::Component(_), ImportBinding::Component(c)) => {
            scope.components.push(c.clone());
            Ok(())
        }
        (ExternDesc::CoreModule(_), ImportBinding::CoreModule(m)) => {
            scope.core_modules.push(m.clone());
            Ok(())
        }
        _ => Err(ComponentError::link(format!(
            "import '{name}' kind mismatch for descriptor {desc:?}"
        ))),
    }
}

fn validate_imported_instance(
    enclosing: &EvalScope,
    outer: &[EvalScope],
    instance_name: &str,
    decls: &[InstanceTypeDecl],
    bag: &ComponentInstanceBag,
) -> ComponentResult<()> {
    let mut local = EvalScope::default();
    let mut nested_outer: Vec<&EvalScope> = outer.iter().collect();
    nested_outer.push(enclosing);

    for decl in decls {
        match decl {
            InstanceTypeDecl::CoreType(ct) => local.core_types.push(ct.clone()),
            InstanceTypeDecl::Type(raw) => {
                // Instance type definitions cannot define concrete core-dtor resources.
                let dummy = Arc::new(Mutex::new(ResourceTable::default()));
                let rt = resolve_raw_type(raw, &local, &dummy)?;
                local.types.push(rt);
            }
            InstanceTypeDecl::Alias(alias) => match alias {
                Alias::Outer {
                    sort: Sort::Type,
                    count,
                    index,
                } => {
                    let target = if *count == 0 {
                        &local
                    } else {
                        let back = *count as usize;
                        if back > nested_outer.len() {
                            return Err(ComponentError::link(format!(
                                "instance '{instance_name}' outer alias count {count} out of bounds"
                            )));
                        }
                        nested_outer[nested_outer.len() - back]
                    };
                    let t = target
                        .types
                        .get(*index as usize)
                        .ok_or_else(|| {
                            ComponentError::link(format!(
                                "instance '{instance_name}' outer alias type {index} out of bounds"
                            ))
                        })?
                        .clone();
                    local.types.push(t);
                }
                Alias::InstanceExport {
                    sort: Sort::Type,
                    instance,
                    name,
                } => {
                    let Some(inst) = local.instances.get(*instance as usize) else {
                        return Err(ComponentError::link(format!(
                            "instance '{instance_name}' alias instance {instance} out of bounds"
                        )));
                    };
                    let exp = inst.get(name).ok_or_else(|| {
                        ComponentError::link(format!(
                            "instance '{instance_name}' missing aliased type '{name}'"
                        ))
                    })?;
                    let rt = match exp {
                        ComponentExport::ResourceType(id) => ResolvedType::Resource(*id),
                        ComponentExport::Type(ct) => component_type_to_resolved(ct)
                            .unwrap_or(ResolvedType::Instance(Vec::new())),
                        _ => {
                            return Err(ComponentError::link(format!(
                                "instance '{instance_name}' export '{name}' is not a type"
                            )));
                        }
                    };
                    local.types.push(rt);
                }
                _ => {}
            },
            InstanceTypeDecl::Export { name, desc } => {
                let exp_name = &name.name;
                match desc {
                    ExternDesc::Type(TypeBound::SubResource) => {
                        let id = bag.get_resource_type(exp_name).ok_or_else(|| {
                            ComponentError::link(format!(
                                "imported instance '{instance_name}' missing resource export '{exp_name}'"
                            ))
                        })?;
                        local.types.push(ResolvedType::Resource(id));
                    }
                    ExternDesc::Type(TypeBound::Eq(idx)) => {
                        let expected =
                            local.types.get(*idx as usize).cloned().ok_or_else(|| {
                                ComponentError::link(format!(
                                    "instance '{instance_name}' type index {idx} out of bounds"
                                ))
                            })?;
                        if let ResolvedType::Resource(expected_id) = expected
                            && let Some(actual_id) = bag.get_resource_type(exp_name)
                            && actual_id != expected_id
                        {
                            return Err(ComponentError::link(format!(
                                "imported instance '{instance_name}' resource '{exp_name}' nominal mismatch"
                            )));
                        }
                        local.types.push(expected);
                    }
                    ExternDesc::Func(ft_idx) => {
                        let actual_fn = bag.get_func(exp_name).ok_or_else(|| {
                            ComponentError::link(format!(
                                "imported instance '{instance_name}' missing function export '{exp_name}'"
                            ))
                        })?;
                        if let Some(ResolvedType::Func(expected_ft)) =
                            local.types.get(*ft_idx as usize)
                            && !func_types_compatible(actual_fn.ty(), expected_ft)
                        {
                            return Err(ComponentError::link(format!(
                                "imported instance '{instance_name}' function '{exp_name}' signature mismatch: host provides {:?}, component expects {:?}",
                                actual_fn.ty(),
                                expected_ft
                            )));
                        }
                    }
                    ExternDesc::Instance(sub_idx) => {
                        let sub_bag = bag.get_instance(exp_name).ok_or_else(|| {
                            ComponentError::link(format!(
                                "imported instance '{instance_name}' missing instance export '{exp_name}'"
                            ))
                        })?;
                        if let Some(ResolvedType::Instance(sub_decls)) =
                            local.types.get(*sub_idx as usize).cloned()
                        {
                            let mut sub_outer: Vec<EvalScope> = outer.to_vec();
                            sub_outer.push(enclosing.clone());
                            validate_imported_instance(
                                &local, &sub_outer, exp_name, &sub_decls, sub_bag,
                            )?;
                        }
                        local.instances.push(sub_bag.clone());
                    }
                    ExternDesc::Value(_) | ExternDesc::Component(_) | ExternDesc::CoreModule(_) => {
                        if bag.get(exp_name).is_none() {
                            return Err(ComponentError::link(format!(
                                "imported instance '{instance_name}' missing export '{exp_name}'"
                            )));
                        }
                    }
                }
            }
        }
    }
    Ok(())
}

fn eval_alias(alias: &Alias, scope: &mut EvalScope, outer: &[EvalScope]) -> ComponentResult<()> {
    match alias {
        Alias::CoreInstanceExport {
            sort,
            instance,
            name,
        } => {
            let bag = scope
                .core_instances
                .get(*instance as usize)
                .ok_or_else(|| {
                    ComponentError::link(format!("core instance {instance} out of bounds"))
                })?;
            let ext = bag.exports.get(name).copied().ok_or_else(|| {
                ComponentError::link(format!("core instance {instance} has no export '{name}'"))
            })?;
            match (sort, ext) {
                (CoreSort::Func, External::Func(f)) => scope.core_funcs.push(f),
                (CoreSort::Memory, External::Memory(m)) => scope.core_memories.push(m),
                (CoreSort::Table, External::Table(t)) => scope.core_tables.push(t),
                (CoreSort::Global, External::Global(g)) => scope.core_globals.push(g),
                _ => {
                    return Err(ComponentError::link(format!(
                        "core instance export '{name}' sort mismatch (expected {sort:?}, got {ext:?})"
                    )));
                }
            }
            Ok(())
        }
        Alias::InstanceExport {
            sort,
            instance,
            name,
        } => {
            let bag = scope.instances.get(*instance as usize).ok_or_else(|| {
                ComponentError::link(format!("component instance {instance} out of bounds"))
            })?;
            let exp = bag.exports.get(name).ok_or_else(|| {
                ComponentError::link(format!(
                    "component instance {instance} has no export '{name}'"
                ))
            })?;
            match (sort, exp) {
                (Sort::Func, ComponentExport::Func(f)) => scope.funcs.push(f.clone()),
                (Sort::Instance, ComponentExport::Instance(i)) => scope.instances.push(i.clone()),
                (Sort::Value, ComponentExport::Value(v)) => scope.values.push(v.clone()),
                (Sort::Type, ComponentExport::ResourceType(id)) => {
                    scope.types.push(ResolvedType::Resource(*id));
                }
                (Sort::Type, ComponentExport::Type(ct)) => {
                    let rt = component_type_to_resolved(ct)
                        .unwrap_or(ResolvedType::Instance(Vec::new()));
                    scope.types.push(rt);
                }
                (Sort::Component, ComponentExport::Component(c)) => {
                    scope.components.push(c.clone());
                }
                _ => {
                    return Err(ComponentError::link(format!(
                        "instance export '{name}' sort mismatch (expected {sort:?})"
                    )));
                }
            }
            Ok(())
        }
        Alias::Outer { sort, count, index } => {
            let target = if *count == 0 {
                scope as &EvalScope
            } else {
                let back = *count as usize;
                if back > outer.len() {
                    return Err(ComponentError::link(format!(
                        "outer alias count {count} exceeds enclosing depth {}",
                        outer.len()
                    )));
                }
                &outer[outer.len() - back]
            };
            let idx = *index as usize;
            match sort {
                Sort::Type => {
                    let t = target.types[idx].clone();
                    scope.types.push(t);
                }
                Sort::Component => {
                    let c = target.components[idx].clone();
                    scope.components.push(c);
                }
                Sort::Core(CoreSort::Module) => {
                    let m = target.core_modules[idx].clone();
                    scope.core_modules.push(m);
                }
                Sort::Core(CoreSort::Type) => {
                    let ct = target.core_types[idx].clone();
                    scope.core_types.push(ct);
                }
                _ => {
                    return Err(ComponentError::link(format!(
                        "unsupported outer alias sort {sort:?}"
                    )));
                }
            }
            Ok(())
        }
    }
}

fn resolve_valtype(vt: RawValType, scope: &EvalScope) -> ComponentResult<ValType> {
    match vt {
        RawValType::Primitive(p) => Ok(ValType::from_primitive(p)),
        RawValType::TypeIdx(idx) => match scope.types.get(idx as usize) {
            Some(ResolvedType::Val(v)) => Ok(v.clone()),
            _ => Err(ComponentError::validation(format!(
                "type index {idx} is not a defined value type"
            ))),
        },
    }
}

fn resolve_raw_func_type(
    rf: &RawFuncType,
    scope: &EvalScope,
) -> ComponentResult<ComponentFuncType> {
    let mut params = Vec::with_capacity(rf.params.len());
    for (name, vt) in &rf.params {
        params.push((name.clone(), resolve_valtype(*vt, scope)?));
    }
    let result = if let Some(vt) = rf.result {
        Some(resolve_valtype(vt, scope)?)
    } else if rf.named_results.is_empty() {
        None
    } else if rf.named_results.len() == 1 {
        Some(resolve_valtype(rf.named_results[0].1, scope)?)
    } else {
        let mut fields = Vec::with_capacity(rf.named_results.len());
        for (name, vt) in &rf.named_results {
            fields.push((name.clone(), resolve_valtype(*vt, scope)?));
        }
        Some(ValType::Record(fields))
    };
    Ok(ComponentFuncType::new(params, result).with_async(rf.is_async))
}

fn resolve_raw_type(
    raw: &RawComponentType,
    scope: &EvalScope,
    resources: &Arc<Mutex<ResourceTable>>,
) -> ComponentResult<ResolvedType> {
    match raw {
        RawComponentType::Defined(def) => {
            let vt = match def {
                RawDefinedType::Primitive(p) => ValType::from_primitive(*p),
                RawDefinedType::Record(fields) => {
                    let mut out = Vec::with_capacity(fields.len());
                    for (name, fty) in fields {
                        out.push((name.clone(), resolve_valtype(*fty, scope)?));
                    }
                    ValType::Record(out)
                }
                RawDefinedType::Variant(cases) => {
                    let mut out = Vec::with_capacity(cases.len());
                    for c in cases {
                        let ty = match c.ty {
                            Some(t) => Some(resolve_valtype(t, scope)?),
                            None => None,
                        };
                        out.push(VariantCase {
                            name: c.name.clone(),
                            ty,
                        });
                    }
                    ValType::Variant(out)
                }
                RawDefinedType::List(elem) => ValType::list(resolve_valtype(*elem, scope)?),
                RawDefinedType::Tuple(elems) => {
                    let mut out = Vec::with_capacity(elems.len());
                    for e in elems {
                        out.push(resolve_valtype(*e, scope)?);
                    }
                    ValType::Tuple(out)
                }
                RawDefinedType::Flags(labels) => ValType::Flags(labels.clone()),
                RawDefinedType::Enum(cases) => ValType::Enum(cases.clone()),
                RawDefinedType::Option(inner) => ValType::option(resolve_valtype(*inner, scope)?),
                RawDefinedType::Result { ok, err } => {
                    let ok_ty = match ok {
                        Some(t) => Some(resolve_valtype(*t, scope)?),
                        None => None,
                    };
                    let err_ty = match err {
                        Some(t) => Some(resolve_valtype(*t, scope)?),
                        None => None,
                    };
                    ValType::result(ok_ty, err_ty)
                }
                RawDefinedType::Own(idx) => {
                    let res_id = expect_resource_type(scope, *idx)?;
                    ValType::Own(res_id)
                }
                RawDefinedType::Borrow(idx) => {
                    let res_id = expect_resource_type(scope, *idx)?;
                    ValType::Borrow(res_id)
                }
                RawDefinedType::Future(payload) => {
                    let inner = match payload {
                        Some(t) => Some(resolve_valtype(*t, scope)?),
                        None => None,
                    };
                    ValType::future(inner)
                }
                RawDefinedType::Stream(payload) => {
                    let inner = match payload {
                        Some(t) => Some(resolve_valtype(*t, scope)?),
                        None => None,
                    };
                    ValType::stream(inner)
                }
                RawDefinedType::ErrorContext => ValType::ErrorContext,
            };
            Ok(ResolvedType::Val(vt))
        }
        RawComponentType::Func(rf) => Ok(ResolvedType::Func(resolve_raw_func_type(rf, scope)?)),
        RawComponentType::Resource { rep: _, dtor } => {
            let id = fresh_resource_type_id();
            let destructor = match dtor {
                Some(fidx) => ResourceDestructor::Guest(scope.core_funcs[*fidx as usize]),
                None => ResourceDestructor::None,
            };
            resources
                .lock()
                .map_err(|_| ComponentError::resource("resource table lock poisoned"))?
                .register_type(id, None, true, destructor);
            Ok(ResolvedType::Resource(id))
        }
        RawComponentType::Instance(decls) => Ok(ResolvedType::Instance(decls.clone())),
        RawComponentType::Component(_) => Ok(ResolvedType::Component),
    }
}

fn expect_resource_type(scope: &EvalScope, idx: u32) -> ComponentResult<ResourceTypeId> {
    match scope.types.get(idx as usize) {
        Some(ResolvedType::Resource(id)) => Ok(*id),
        _ => Err(ComponentError::validation(format!(
            "type index {idx} is not a resource type"
        ))),
    }
}

fn expect_stream_elem_type(scope: &EvalScope, idx: u32) -> ComponentResult<Option<ValType>> {
    match scope.types.get(idx as usize) {
        Some(ResolvedType::Val(ValType::Stream(inner))) => Ok(inner.as_deref().cloned()),
        _ => Err(ComponentError::validation(format!(
            "type index {idx} is not a stream type"
        ))),
    }
}

fn expect_future_elem_type(scope: &EvalScope, idx: u32) -> ComponentResult<Option<ValType>> {
    match scope.types.get(idx as usize) {
        Some(ResolvedType::Val(ValType::Future(inner))) => Ok(inner.as_deref().cloned()),
        _ => Err(ComponentError::validation(format!(
            "type index {idx} is not a future type"
        ))),
    }
}

fn resolve_runtime_opts(
    store: &Store,
    scope: &EvalScope,
    validated: crate::types::CanonOptions,
    limits: ComponentLimits,
) -> ComponentResult<CanonRuntimeOptions> {
    let memory = match validated.memory {
        Some(m) => {
            let mem = scope.core_memories[m as usize];
            ensure_memory32(store, mem).map_err(|e| ComponentError::validation(e.message))?;
            Some(mem)
        }
        None => None,
    };
    Ok(CanonRuntimeOptions {
        encoding: validated.encoding,
        memory,
        realloc: validated.realloc.map(|f| scope.core_funcs[f as usize]),
        post_return: validated.post_return.map(|f| scope.core_funcs[f as usize]),
        limits,
    })
}

fn invoke_async_lifted(
    store: &mut Store,
    core_func: Func,
    func_ty: &ComponentFuncType,
    opts: &CanonRuntimeOptions,
    resources: &Arc<Mutex<ResourceTable>>,
    async_state: &Arc<Mutex<AsyncStateTable>>,
    args: &[ComponentVal],
) -> ComponentResult<Option<ComponentVal>> {
    if args.len() != func_ty.params.len() {
        return Err(ComponentError::canon(format!(
            "argument count mismatch: expected {}, got {}",
            func_ty.params.len(),
            args.len()
        )));
    }

    if let Ok(mut guard) = async_state.lock() {
        let _ = guard.take_task_return();
    }

    let mut borrow_guard = ActiveCallScope::new(Arc::clone(resources));
    let flat_param_types: Vec<CoreValType> = func_ty
        .params
        .iter()
        .flat_map(|(_, t)| flat_types(t))
        .collect();

    let core_args = if flat_param_types.len() > MAX_FLAT_PARAMS {
        let param_tys: Vec<ValType> = func_ty.params.iter().map(|(_, t)| t.clone()).collect();
        let tuple_ty = ValType::Tuple(param_tys);
        let tuple_val = ComponentVal::Tuple(args.to_vec());
        let size = byte_size(&tuple_ty)?;
        let align = alignment(&tuple_ty);
        let ptr = alloc_guest(store, opts, align, size)?;
        store_to_memory(
            store,
            opts,
            resources,
            borrow_guard.scope_mut(),
            ptr,
            &tuple_ty,
            &tuple_val,
        )?;
        vec![Value::I32(ptr as i32)]
    } else {
        let mut out = Vec::with_capacity(flat_param_types.len());
        for ((_, ty), val) in func_ty.params.iter().zip(args.iter()) {
            lower_flat(
                store,
                opts,
                resources,
                borrow_guard.scope_mut(),
                ty,
                val,
                &mut out,
            )?;
        }
        out
    };

    match store.invoke(core_func, &core_args)? {
        RunOutcome::Returned(_) => {}
        RunOutcome::Exception(exn) => {
            return Err(ComponentError::canon(format!(
                "uncaught WebAssembly exception in async lift: {exn:?}"
            )));
        }
        RunOutcome::Suspended { tag, .. } => {
            return Err(ComponentError::canon(format!(
                "async component call suspended on unhandled tag {tag:?}"
            )));
        }
    }

    borrow_guard.release();

    let returned = async_state
        .lock()
        .map_err(|_| ComponentError::resource("async state lock poisoned"))?
        .take_task_return();

    match (returned, &func_ty.result) {
        (Some(val), _) => Ok(val),
        (None, None) => Ok(None),
        (None, Some(_)) => Err(ComponentError::canon(
            "async lifted function returned without invoking task.return",
        )),
    }
}

fn expect_i32_arg(args: &[Value], idx: usize, context: &str) -> Result<i32, wtime_runtime::Error> {
    match args.get(idx) {
        Some(Value::I32(v)) => Ok(*v),
        _ => Err(ComponentError::canon(format!(
            "{context} expected i32 argument at position {idx}"
        ))
        .into_runtime_error()),
    }
}

#[allow(clippy::too_many_lines)]
fn eval_canon(
    canon: &CanonFunc,
    scope: &mut EvalScope,
    store: &mut Store,
    resources: &Arc<Mutex<ResourceTable>>,
    async_state: &Arc<Mutex<AsyncStateTable>>,
    limits: ComponentLimits,
) -> ComponentResult<()> {
    match canon {
        CanonFunc::Lift {
            core_func,
            options,
            func_type,
        } => {
            let validated = validate_canon_options(
                options,
                true,
                scope.core_memories.len(),
                scope.core_funcs.len(),
            )?;
            let ty = match scope.types.get(*func_type as usize) {
                Some(ResolvedType::Func(ft)) => ft.clone(),
                _ => {
                    return Err(ComponentError::validation(format!(
                        "canon lift type {func_type} is not a function type"
                    )));
                }
            };
            let runtime_opts = resolve_runtime_opts(store, scope, validated, limits)?;
            let func = ComponentFunc::Lifted {
                core_func: scope.core_funcs[*core_func as usize],
                ty: Box::new(ty),
                opts: Box::new(runtime_opts),
                resources: Arc::clone(resources),
                is_async: validated.is_async,
                callback: validated.callback.map(|f| scope.core_funcs[f as usize]),
                async_state: Arc::clone(async_state),
            };
            scope.funcs.push(func);
        }
        CanonFunc::Lower { func, options } => {
            let validated = validate_canon_options(
                options,
                false,
                scope.core_memories.len(),
                scope.core_funcs.len(),
            )?;
            let target = scope.funcs[*func as usize].clone();
            let func_ty = target.ty().clone();
            let runtime_opts = resolve_runtime_opts(store, scope, validated, limits)?;
            let res_handle = Arc::clone(resources);
            if validated.is_async {
                let core_sig = core_func_type_for_async_lower(&func_ty);
                let core_fn =
                    store.create_host_func_with_caller(core_sig, move |caller, core_args| {
                        let mut borrow_guard = ActiveCallScope::new(Arc::clone(&res_handle));
                        let has_result = func_ty.result.is_some();
                        let (param_slice, retptr) = if has_result {
                            let split = core_args.len().checked_sub(1).ok_or_else(|| {
                                ComponentError::canon(
                                    "async canon lower missing return pointer argument",
                                )
                                .into_runtime_error()
                            })?;
                            let rp = expect_i32_arg(core_args, split, "async canon lower")? as u32;
                            (&core_args[..split], Some(rp))
                        } else {
                            (core_args, None)
                        };

                        let flat_param_types: Vec<CoreValType> = func_ty
                            .params
                            .iter()
                            .flat_map(|(_, t)| flat_types(t))
                            .collect();
                        let lifted_args = if flat_param_types.len() > MAX_FLAT_PARAMS {
                            let ptr = expect_i32_arg(param_slice, 0, "async canon lower")? as u32;
                            let param_tys: Vec<ValType> =
                                func_ty.params.iter().map(|(_, t)| t.clone()).collect();
                            let tuple_ty = ValType::Tuple(param_tys);
                            let ComponentVal::Tuple(elems) = load_from_memory(
                                caller.store(),
                                &runtime_opts,
                                &res_handle,
                                borrow_guard.scope_mut(),
                                ptr,
                                &tuple_ty,
                            )
                            .map_err(ComponentError::into_runtime_error)?
                            else {
                                unreachable!()
                            };
                            elems
                        } else {
                            let mut cursor = FlatCursor::new(param_slice);
                            let mut out = Vec::with_capacity(func_ty.params.len());
                            for (_, ty) in &func_ty.params {
                                out.push(
                                    lift_flat(
                                        caller.store(),
                                        &runtime_opts,
                                        &res_handle,
                                        borrow_guard.scope_mut(),
                                        ty,
                                        &mut cursor,
                                    )
                                    .map_err(ComponentError::into_runtime_error)?,
                                );
                            }
                            cursor
                                .ensure_empty()
                                .map_err(ComponentError::into_runtime_error)?;
                            out
                        };

                        let result = target
                            .call(caller.store(), &res_handle, &lifted_args)
                            .map_err(ComponentError::into_runtime_error)?;
                        borrow_guard.release();

                        if let (Some(res_ty), Some(ptr), Some(val)) =
                            (&func_ty.result, retptr, result)
                        {
                            let mut temp_scope = CallBorrowScope::new();
                            store_to_memory(
                                caller.store(),
                                &runtime_opts,
                                &res_handle,
                                &mut temp_scope,
                                ptr,
                                res_ty,
                                &val,
                            )
                            .map_err(ComponentError::into_runtime_error)?;
                            let pending_dtors = if let Ok(mut guard) = res_handle.lock() {
                                temp_scope.release_all(&mut guard)
                            } else {
                                Vec::new()
                            };
                            for dtor in pending_dtors {
                                let _ = dtor.invoke(caller.store());
                            }
                        }

                        Ok(vec![Value::I32(SubtaskState::Returned as i32)])
                    })?;
                scope.core_funcs.push(core_fn);
            } else {
                let core_sig = core_func_type_for_lower(&func_ty);
                let core_fn =
                    store.create_host_func_with_caller(core_sig, move |caller, core_args| {
                        let mut borrow_guard = ActiveCallScope::new(Arc::clone(&res_handle));
                        let (lifted_args, retptr) = lift_lowered_args(
                            caller.store(),
                            &func_ty,
                            &runtime_opts,
                            &res_handle,
                            borrow_guard.scope_mut(),
                            core_args,
                        )
                        .map_err(ComponentError::into_runtime_error)?;
                        let result = target
                            .call(caller.store(), &res_handle, &lifted_args)
                            .map_err(ComponentError::into_runtime_error)?;
                        borrow_guard.release();
                        lower_lowered_result(
                            caller.store(),
                            &func_ty,
                            &runtime_opts,
                            &res_handle,
                            retptr,
                            result,
                        )
                        .map_err(ComponentError::into_runtime_error)
                    })?;
                scope.core_funcs.push(core_fn);
            }
        }
        CanonFunc::ResourceNew { resource_type } => {
            let res_id = expect_resource_type(scope, *resource_type)?;
            let res_handle = Arc::clone(resources);
            let core_fn = store.create_host_func_with_caller(
                CoreFuncType::new(vec![CoreValType::I32], vec![CoreValType::I32]),
                move |_caller, args| {
                    let rep = expect_i32_arg(args, 0, "canon resource.new")?;
                    let handle = res_handle
                        .lock()
                        .map_err(|_| {
                            ComponentError::resource("resource table lock poisoned")
                                .into_runtime_error()
                        })?
                        .new_own(res_id, rep as u32)
                        .map_err(ComponentError::into_runtime_error)?;
                    Ok(vec![Value::I32(handle as i32)])
                },
            )?;
            scope.core_funcs.push(core_fn);
        }
        CanonFunc::ResourceRep { resource_type } => {
            let res_id = expect_resource_type(scope, *resource_type)?;
            let res_handle = Arc::clone(resources);
            let core_fn = store.create_host_func_with_caller(
                CoreFuncType::new(vec![CoreValType::I32], vec![CoreValType::I32]),
                move |_caller, args| {
                    let handle = expect_i32_arg(args, 0, "canon resource.rep")?;
                    let rep = res_handle
                        .lock()
                        .map_err(|_| {
                            ComponentError::resource("resource table lock poisoned")
                                .into_runtime_error()
                        })?
                        .rep(res_id, handle as u32)
                        .map_err(ComponentError::into_runtime_error)?;
                    Ok(vec![Value::I32(rep as i32)])
                },
            )?;
            scope.core_funcs.push(core_fn);
        }
        CanonFunc::ResourceDrop { resource_type } => {
            let res_id = expect_resource_type(scope, *resource_type)?;
            let res_handle = Arc::clone(resources);
            let core_fn = store.create_host_func_with_caller(
                CoreFuncType::new(vec![CoreValType::I32], vec![]),
                move |caller, args| {
                    let handle = expect_i32_arg(args, 0, "canon resource.drop")?;
                    let pending = {
                        let mut guard = res_handle.lock().map_err(|_| {
                            ComponentError::resource("resource table lock poisoned")
                                .into_runtime_error()
                        })?;
                        guard
                            .drop_handle(res_id, handle as u32)
                            .map_err(ComponentError::into_runtime_error)?
                    };
                    if let Some(dtor) = pending {
                        dtor.invoke(caller.store())
                            .map_err(ComponentError::into_runtime_error)?;
                    }
                    Ok(Vec::new())
                },
            )?;
            scope.core_funcs.push(core_fn);
        }
        CanonFunc::TaskReturn {
            result,
            named_results,
            options,
        } => {
            let res_ty = if let Some(vt) = result {
                Some(resolve_valtype(*vt, scope)?)
            } else if named_results.is_empty() {
                None
            } else if named_results.len() == 1 {
                Some(resolve_valtype(named_results[0].1, scope)?)
            } else {
                let mut fields = Vec::with_capacity(named_results.len());
                for (name, vt) in named_results {
                    fields.push((name.clone(), resolve_valtype(*vt, scope)?));
                }
                Some(ValType::Record(fields))
            };
            let validated = validate_async_builtin_options(
                "canon task.return",
                options,
                false,
                false,
                scope.core_memories.len(),
                scope.core_funcs.len(),
            )?;
            let runtime_opts = resolve_runtime_opts(store, scope, validated, limits)?;
            let core_sig = core_func_type_for_task_return(res_ty.as_ref());
            let res_handle = Arc::clone(resources);
            let async_handle = Arc::clone(async_state);
            let core_fn = store.create_host_func_with_caller(core_sig, move |caller, args| {
                let mut borrow_scope = CallBorrowScope::new();
                let lifted = match &res_ty {
                    None => None,
                    Some(ty) => {
                        let flat = flat_types(ty);
                        let val = if flat.len() > MAX_FLAT_PARAMS {
                            let ptr = expect_i32_arg(args, 0, "canon task.return")? as u32;
                            load_from_memory(
                                caller.store(),
                                &runtime_opts,
                                &res_handle,
                                &mut borrow_scope,
                                ptr,
                                ty,
                            )
                            .map_err(ComponentError::into_runtime_error)?
                        } else {
                            let mut cursor = FlatCursor::new(args);
                            let v = lift_flat(
                                caller.store(),
                                &runtime_opts,
                                &res_handle,
                                &mut borrow_scope,
                                ty,
                                &mut cursor,
                            )
                            .map_err(ComponentError::into_runtime_error)?;
                            cursor
                                .ensure_empty()
                                .map_err(ComponentError::into_runtime_error)?;
                            v
                        };
                        Some(val)
                    }
                };
                let pending_dtors = if let Ok(mut guard) = res_handle.lock() {
                    borrow_scope.release_all(&mut guard)
                } else {
                    Vec::new()
                };
                for dtor in pending_dtors {
                    dtor.invoke(caller.store())
                        .map_err(ComponentError::into_runtime_error)?;
                }
                async_handle
                    .lock()
                    .map_err(|_| {
                        ComponentError::resource("async state lock poisoned").into_runtime_error()
                    })?
                    .set_task_return(lifted);
                Ok(Vec::new())
            })?;
            scope.core_funcs.push(core_fn);
        }
        CanonFunc::TaskBackpressure => {
            let async_handle = Arc::clone(async_state);
            let core_fn = store.create_host_func_with_caller(
                CoreFuncType::new(vec![CoreValType::I32], Vec::new()),
                move |_caller, args| {
                    let flag = expect_i32_arg(args, 0, "canon task.backpressure")?;
                    async_handle
                        .lock()
                        .map_err(|_| {
                            ComponentError::resource("async state lock poisoned")
                                .into_runtime_error()
                        })?
                        .set_backpressure(flag != 0);
                    Ok(Vec::new())
                },
            )?;
            scope.core_funcs.push(core_fn);
        }
        CanonFunc::WaitableSetNew => {
            let async_handle = Arc::clone(async_state);
            let core_fn = store.create_host_func_with_caller(
                CoreFuncType::new(Vec::new(), vec![CoreValType::I32]),
                move |_caller, _args| {
                    let handle = async_handle
                        .lock()
                        .map_err(|_| {
                            ComponentError::resource("async state lock poisoned")
                                .into_runtime_error()
                        })?
                        .waitable_set_new()
                        .map_err(ComponentError::into_runtime_error)?;
                    Ok(vec![Value::I32(handle as i32)])
                },
            )?;
            scope.core_funcs.push(core_fn);
        }
        CanonFunc::WaitableSetWait { memory, .. } | CanonFunc::WaitableSetPoll { memory, .. } => {
            let is_wait = matches!(canon, CanonFunc::WaitableSetWait { .. });
            let mem = scope.core_memories[*memory as usize];
            ensure_memory32(store, mem).map_err(|e| ComponentError::validation(e.message))?;
            let async_handle = Arc::clone(async_state);
            let core_fn = store.create_host_func_with_caller(
                CoreFuncType::new(vec![CoreValType::I32, CoreValType::I32], vec![CoreValType::I32]),
                move |caller, args| {
                    let set = expect_i32_arg(args, 0, "canon waitable-set")? as u32;
                    let payload_ptr = expect_i32_arg(args, 1, "canon waitable-set")? as u32;
                    let ev = async_handle
                        .lock()
                        .map_err(|_| {
                            ComponentError::resource("async state lock poisoned")
                                .into_runtime_error()
                        })?
                        .waitable_set_poll(set)
                        .map_err(ComponentError::into_runtime_error)?;
                    match ev {
                        Some(event) => {
                            check_aligned_range(caller.store(), mem, payload_ptr, 4, 8)
                                .map_err(ComponentError::into_runtime_error)?;
                            let mut buf = [0u8; 8];
                            buf[0..4].copy_from_slice(&event.waitable.to_le_bytes());
                            buf[4..8].copy_from_slice(&event.payload.to_le_bytes());
                            write_bytes(caller.store(), mem, payload_ptr, &buf)
                                .map_err(ComponentError::into_runtime_error)?;
                            Ok(vec![Value::I32(event.code.as_u32() as i32)])
                        }
                        None if !is_wait => {
                            Ok(vec![Value::I32(AsyncEventCode::None.as_u32() as i32)])
                        }
                        None => Err(ComponentError::canon(
                            "waitable-set.wait blocked with no ready events in synchronous interpreter",
                        )
                        .into_runtime_error()),
                    }
                },
            )?;
            scope.core_funcs.push(core_fn);
        }
        CanonFunc::WaitableSetDrop => {
            let async_handle = Arc::clone(async_state);
            let core_fn = store.create_host_func_with_caller(
                CoreFuncType::new(vec![CoreValType::I32], Vec::new()),
                move |_caller, args| {
                    let set = expect_i32_arg(args, 0, "canon waitable-set.drop")? as u32;
                    async_handle
                        .lock()
                        .map_err(|_| {
                            ComponentError::resource("async state lock poisoned")
                                .into_runtime_error()
                        })?
                        .waitable_set_drop(set)
                        .map_err(ComponentError::into_runtime_error)?;
                    Ok(Vec::new())
                },
            )?;
            scope.core_funcs.push(core_fn);
        }
        CanonFunc::WaitableJoin => {
            let async_handle = Arc::clone(async_state);
            let core_fn = store.create_host_func_with_caller(
                CoreFuncType::new(vec![CoreValType::I32, CoreValType::I32], Vec::new()),
                move |_caller, args| {
                    let waitable = expect_i32_arg(args, 0, "canon waitable.join")? as u32;
                    let set = expect_i32_arg(args, 1, "canon waitable.join")? as u32;
                    async_handle
                        .lock()
                        .map_err(|_| {
                            ComponentError::resource("async state lock poisoned")
                                .into_runtime_error()
                        })?
                        .waitable_join(waitable, set)
                        .map_err(ComponentError::into_runtime_error)?;
                    Ok(Vec::new())
                },
            )?;
            scope.core_funcs.push(core_fn);
        }
        CanonFunc::SubtaskDrop => {
            let async_handle = Arc::clone(async_state);
            let core_fn = store.create_host_func_with_caller(
                CoreFuncType::new(vec![CoreValType::I32], Vec::new()),
                move |_caller, args| {
                    let subtask = expect_i32_arg(args, 0, "canon subtask.drop")? as u32;
                    async_handle
                        .lock()
                        .map_err(|_| {
                            ComponentError::resource("async state lock poisoned")
                                .into_runtime_error()
                        })?
                        .subtask_drop(subtask)
                        .map_err(ComponentError::into_runtime_error)?;
                    Ok(Vec::new())
                },
            )?;
            scope.core_funcs.push(core_fn);
        }
        CanonFunc::SubtaskCancel { .. } => {
            let async_handle = Arc::clone(async_state);
            let core_fn = store.create_host_func_with_caller(
                CoreFuncType::new(vec![CoreValType::I32], vec![CoreValType::I32]),
                move |_caller, args| {
                    let subtask = expect_i32_arg(args, 0, "canon subtask.cancel")? as u32;
                    let code = async_handle
                        .lock()
                        .map_err(|_| {
                            ComponentError::resource("async state lock poisoned")
                                .into_runtime_error()
                        })?
                        .subtask_cancel(subtask)
                        .map_err(ComponentError::into_runtime_error)?;
                    Ok(vec![Value::I32(code as i32)])
                },
            )?;
            scope.core_funcs.push(core_fn);
        }
        CanonFunc::StreamNew { ty } => {
            let elem_ty = expect_stream_elem_type(scope, *ty)?;
            let async_handle = Arc::clone(async_state);
            let core_fn = store.create_host_func_with_caller(
                CoreFuncType::new(Vec::new(), vec![CoreValType::I64]),
                move |_caller, _args| {
                    let (r, w) = async_handle
                        .lock()
                        .map_err(|_| {
                            ComponentError::resource("async state lock poisoned")
                                .into_runtime_error()
                        })?
                        .stream_new(elem_ty.clone())
                        .map_err(ComponentError::into_runtime_error)?;
                    Ok(vec![Value::I64(pack_handle_pair(r, w) as i64)])
                },
            )?;
            scope.core_funcs.push(core_fn);
        }
        CanonFunc::StreamRead { ty, options } => {
            let elem_ty = expect_stream_elem_type(scope, *ty)?;
            let validated = validate_async_builtin_options(
                "canon stream.read",
                options,
                true,
                true,
                scope.core_memories.len(),
                scope.core_funcs.len(),
            )?;
            let runtime_opts = resolve_runtime_opts(store, scope, validated, limits)?;
            let res_handle = Arc::clone(resources);
            let async_handle = Arc::clone(async_state);
            let core_fn = store.create_host_func_with_caller(
                CoreFuncType::new(
                    vec![CoreValType::I32, CoreValType::I32, CoreValType::I32],
                    vec![CoreValType::I32],
                ),
                move |caller, args| {
                    let handle = expect_i32_arg(args, 0, "canon stream.read")? as u32;
                    let ptr = expect_i32_arg(args, 1, "canon stream.read")? as u32;
                    let count = expect_i32_arg(args, 2, "canon stream.read")? as u32;
                    if (count as usize) > runtime_opts.limits.max_list_elements {
                        return Err(ComponentError::limit(format!(
                            "stream.read count {count} exceeds limit {}",
                            runtime_opts.limits.max_list_elements
                        ))
                        .into_runtime_error());
                    }
                    let (code, items) = {
                        let mut guard = async_handle.lock().map_err(|_| {
                            ComponentError::resource("async state lock poisoned")
                                .into_runtime_error()
                        })?;
                        guard
                            .stream_read(handle, count as usize)
                            .map_err(ComponentError::into_runtime_error)?
                    };
                    if let Some(ety) = &elem_ty
                        && !items.is_empty()
                    {
                        let elem_size =
                            byte_size(ety).map_err(ComponentError::into_runtime_error)?;
                        let mut temp_scope = CallBorrowScope::new();
                        for (i, item) in items.iter().enumerate() {
                            let elem_ptr = checked_elem_ptr(ptr, i as u32, elem_size)
                                .map_err(ComponentError::into_runtime_error)?;
                            store_to_memory(
                                caller.store(),
                                &runtime_opts,
                                &res_handle,
                                &mut temp_scope,
                                elem_ptr,
                                ety,
                                item,
                            )
                            .map_err(ComponentError::into_runtime_error)?;
                        }
                        let pending_dtors = if let Ok(mut guard) = res_handle.lock() {
                            temp_scope.release_all(&mut guard)
                        } else {
                            Vec::new()
                        };
                        for dtor in pending_dtors {
                            let _ = dtor.invoke(caller.store());
                        }
                    }
                    Ok(vec![Value::I32(code as i32)])
                },
            )?;
            scope.core_funcs.push(core_fn);
        }
        CanonFunc::StreamWrite { ty, options } => {
            let elem_ty = expect_stream_elem_type(scope, *ty)?;
            let validated = validate_async_builtin_options(
                "canon stream.write",
                options,
                false,
                true,
                scope.core_memories.len(),
                scope.core_funcs.len(),
            )?;
            let runtime_opts = resolve_runtime_opts(store, scope, validated, limits)?;
            let res_handle = Arc::clone(resources);
            let async_handle = Arc::clone(async_state);
            let core_fn = store.create_host_func_with_caller(
                CoreFuncType::new(
                    vec![CoreValType::I32, CoreValType::I32, CoreValType::I32],
                    vec![CoreValType::I32],
                ),
                move |caller, args| {
                    let handle = expect_i32_arg(args, 0, "canon stream.write")? as u32;
                    let ptr = expect_i32_arg(args, 1, "canon stream.write")? as u32;
                    let count = expect_i32_arg(args, 2, "canon stream.write")? as u32;
                    if (count as usize) > runtime_opts.limits.max_list_elements {
                        return Err(ComponentError::limit(format!(
                            "stream.write count {count} exceeds limit {}",
                            runtime_opts.limits.max_list_elements
                        ))
                        .into_runtime_error());
                    }
                    let items = match &elem_ty {
                        Some(ety) => {
                            let elem_size =
                                byte_size(ety).map_err(ComponentError::into_runtime_error)?;
                            let mut temp_scope = CallBorrowScope::new();
                            let mut out = Vec::with_capacity(count as usize);
                            for i in 0..count {
                                let elem_ptr = checked_elem_ptr(ptr, i, elem_size)
                                    .map_err(ComponentError::into_runtime_error)?;
                                out.push(
                                    load_from_memory(
                                        caller.store(),
                                        &runtime_opts,
                                        &res_handle,
                                        &mut temp_scope,
                                        elem_ptr,
                                        ety,
                                    )
                                    .map_err(ComponentError::into_runtime_error)?,
                                );
                            }
                            let pending_dtors = if let Ok(mut guard) = res_handle.lock() {
                                temp_scope.release_all(&mut guard)
                            } else {
                                Vec::new()
                            };
                            for dtor in pending_dtors {
                                let _ = dtor.invoke(caller.store());
                            }
                            out
                        }
                        None => vec![ComponentVal::Bool(false); count as usize],
                    };
                    let code = async_handle
                        .lock()
                        .map_err(|_| {
                            ComponentError::resource("async state lock poisoned")
                                .into_runtime_error()
                        })?
                        .stream_write(handle, items)
                        .map_err(ComponentError::into_runtime_error)?;
                    Ok(vec![Value::I32(code as i32)])
                },
            )?;
            scope.core_funcs.push(core_fn);
        }
        CanonFunc::StreamCancelRead { ty, .. } => {
            let _ = expect_stream_elem_type(scope, *ty)?;
            let async_handle = Arc::clone(async_state);
            let core_fn = store.create_host_func_with_caller(
                CoreFuncType::new(vec![CoreValType::I32], vec![CoreValType::I32]),
                move |_caller, args| {
                    let handle = expect_i32_arg(args, 0, "canon stream.cancel-read")? as u32;
                    let code = async_handle
                        .lock()
                        .map_err(|_| {
                            ComponentError::resource("async state lock poisoned")
                                .into_runtime_error()
                        })?
                        .stream_cancel_read(handle)
                        .map_err(ComponentError::into_runtime_error)?;
                    Ok(vec![Value::I32(code as i32)])
                },
            )?;
            scope.core_funcs.push(core_fn);
        }
        CanonFunc::StreamCancelWrite { ty, .. } => {
            let _ = expect_stream_elem_type(scope, *ty)?;
            let async_handle = Arc::clone(async_state);
            let core_fn = store.create_host_func_with_caller(
                CoreFuncType::new(vec![CoreValType::I32], vec![CoreValType::I32]),
                move |_caller, args| {
                    let handle = expect_i32_arg(args, 0, "canon stream.cancel-write")? as u32;
                    let code = async_handle
                        .lock()
                        .map_err(|_| {
                            ComponentError::resource("async state lock poisoned")
                                .into_runtime_error()
                        })?
                        .stream_cancel_write(handle)
                        .map_err(ComponentError::into_runtime_error)?;
                    Ok(vec![Value::I32(code as i32)])
                },
            )?;
            scope.core_funcs.push(core_fn);
        }
        CanonFunc::StreamDropReadable { ty } => {
            let _ = expect_stream_elem_type(scope, *ty)?;
            let async_handle = Arc::clone(async_state);
            let core_fn = store.create_host_func_with_caller(
                CoreFuncType::new(vec![CoreValType::I32], Vec::new()),
                move |_caller, args| {
                    let handle = expect_i32_arg(args, 0, "canon stream.drop-readable")? as u32;
                    async_handle
                        .lock()
                        .map_err(|_| {
                            ComponentError::resource("async state lock poisoned")
                                .into_runtime_error()
                        })?
                        .stream_drop_readable(handle)
                        .map_err(ComponentError::into_runtime_error)?;
                    Ok(Vec::new())
                },
            )?;
            scope.core_funcs.push(core_fn);
        }
        CanonFunc::StreamDropWritable { ty } => {
            let _ = expect_stream_elem_type(scope, *ty)?;
            let async_handle = Arc::clone(async_state);
            let core_fn = store.create_host_func_with_caller(
                CoreFuncType::new(vec![CoreValType::I32], Vec::new()),
                move |_caller, args| {
                    let handle = expect_i32_arg(args, 0, "canon stream.drop-writable")? as u32;
                    async_handle
                        .lock()
                        .map_err(|_| {
                            ComponentError::resource("async state lock poisoned")
                                .into_runtime_error()
                        })?
                        .stream_drop_writable(handle)
                        .map_err(ComponentError::into_runtime_error)?;
                    Ok(Vec::new())
                },
            )?;
            scope.core_funcs.push(core_fn);
        }
        CanonFunc::FutureNew { ty } => {
            let elem_ty = expect_future_elem_type(scope, *ty)?;
            let async_handle = Arc::clone(async_state);
            let core_fn = store.create_host_func_with_caller(
                CoreFuncType::new(Vec::new(), vec![CoreValType::I64]),
                move |_caller, _args| {
                    let (r, w) = async_handle
                        .lock()
                        .map_err(|_| {
                            ComponentError::resource("async state lock poisoned")
                                .into_runtime_error()
                        })?
                        .future_new(elem_ty.clone())
                        .map_err(ComponentError::into_runtime_error)?;
                    Ok(vec![Value::I64(pack_handle_pair(r, w) as i64)])
                },
            )?;
            scope.core_funcs.push(core_fn);
        }
        CanonFunc::FutureRead { ty, options } => {
            let elem_ty = expect_future_elem_type(scope, *ty)?;
            let validated = validate_async_builtin_options(
                "canon future.read",
                options,
                true,
                true,
                scope.core_memories.len(),
                scope.core_funcs.len(),
            )?;
            let runtime_opts = resolve_runtime_opts(store, scope, validated, limits)?;
            let res_handle = Arc::clone(resources);
            let async_handle = Arc::clone(async_state);
            let core_fn = store.create_host_func_with_caller(
                CoreFuncType::new(
                    vec![CoreValType::I32, CoreValType::I32],
                    vec![CoreValType::I32],
                ),
                move |caller, args| {
                    let handle = expect_i32_arg(args, 0, "canon future.read")? as u32;
                    let ptr = expect_i32_arg(args, 1, "canon future.read")? as u32;
                    let (code, value) = {
                        let mut guard = async_handle.lock().map_err(|_| {
                            ComponentError::resource("async state lock poisoned")
                                .into_runtime_error()
                        })?;
                        guard
                            .future_read(handle)
                            .map_err(ComponentError::into_runtime_error)?
                    };
                    if code == AsyncResultCode::COMPLETED
                        && let (Some(ety), Some(val)) = (&elem_ty, value)
                    {
                        let mut temp_scope = CallBorrowScope::new();
                        store_to_memory(
                            caller.store(),
                            &runtime_opts,
                            &res_handle,
                            &mut temp_scope,
                            ptr,
                            ety,
                            &val,
                        )
                        .map_err(ComponentError::into_runtime_error)?;
                        let pending_dtors = if let Ok(mut guard) = res_handle.lock() {
                            temp_scope.release_all(&mut guard)
                        } else {
                            Vec::new()
                        };
                        for dtor in pending_dtors {
                            let _ = dtor.invoke(caller.store());
                        }
                    }
                    Ok(vec![Value::I32(code as i32)])
                },
            )?;
            scope.core_funcs.push(core_fn);
        }
        CanonFunc::FutureWrite { ty, options } => {
            let elem_ty = expect_future_elem_type(scope, *ty)?;
            let validated = validate_async_builtin_options(
                "canon future.write",
                options,
                false,
                true,
                scope.core_memories.len(),
                scope.core_funcs.len(),
            )?;
            let runtime_opts = resolve_runtime_opts(store, scope, validated, limits)?;
            let res_handle = Arc::clone(resources);
            let async_handle = Arc::clone(async_state);
            let core_fn = store.create_host_func_with_caller(
                CoreFuncType::new(
                    vec![CoreValType::I32, CoreValType::I32],
                    vec![CoreValType::I32],
                ),
                move |caller, args| {
                    let handle = expect_i32_arg(args, 0, "canon future.write")? as u32;
                    let ptr = expect_i32_arg(args, 1, "canon future.write")? as u32;
                    let val = match &elem_ty {
                        Some(ety) => {
                            let mut temp_scope = CallBorrowScope::new();
                            let v = load_from_memory(
                                caller.store(),
                                &runtime_opts,
                                &res_handle,
                                &mut temp_scope,
                                ptr,
                                ety,
                            )
                            .map_err(ComponentError::into_runtime_error)?;
                            let pending_dtors = if let Ok(mut guard) = res_handle.lock() {
                                temp_scope.release_all(&mut guard)
                            } else {
                                Vec::new()
                            };
                            for dtor in pending_dtors {
                                let _ = dtor.invoke(caller.store());
                            }
                            Some(v)
                        }
                        None => None,
                    };
                    let code = async_handle
                        .lock()
                        .map_err(|_| {
                            ComponentError::resource("async state lock poisoned")
                                .into_runtime_error()
                        })?
                        .future_write(handle, val)
                        .map_err(ComponentError::into_runtime_error)?;
                    Ok(vec![Value::I32(code as i32)])
                },
            )?;
            scope.core_funcs.push(core_fn);
        }
        CanonFunc::FutureCancelRead { ty, .. } => {
            let _ = expect_future_elem_type(scope, *ty)?;
            let async_handle = Arc::clone(async_state);
            let core_fn = store.create_host_func_with_caller(
                CoreFuncType::new(vec![CoreValType::I32], vec![CoreValType::I32]),
                move |_caller, args| {
                    let handle = expect_i32_arg(args, 0, "canon future.cancel-read")? as u32;
                    let code = async_handle
                        .lock()
                        .map_err(|_| {
                            ComponentError::resource("async state lock poisoned")
                                .into_runtime_error()
                        })?
                        .future_cancel_read(handle)
                        .map_err(ComponentError::into_runtime_error)?;
                    Ok(vec![Value::I32(code as i32)])
                },
            )?;
            scope.core_funcs.push(core_fn);
        }
        CanonFunc::FutureCancelWrite { ty, .. } => {
            let _ = expect_future_elem_type(scope, *ty)?;
            let async_handle = Arc::clone(async_state);
            let core_fn = store.create_host_func_with_caller(
                CoreFuncType::new(vec![CoreValType::I32], vec![CoreValType::I32]),
                move |_caller, args| {
                    let handle = expect_i32_arg(args, 0, "canon future.cancel-write")? as u32;
                    let code = async_handle
                        .lock()
                        .map_err(|_| {
                            ComponentError::resource("async state lock poisoned")
                                .into_runtime_error()
                        })?
                        .future_cancel_write(handle)
                        .map_err(ComponentError::into_runtime_error)?;
                    Ok(vec![Value::I32(code as i32)])
                },
            )?;
            scope.core_funcs.push(core_fn);
        }
        CanonFunc::FutureDropReadable { ty } => {
            let _ = expect_future_elem_type(scope, *ty)?;
            let async_handle = Arc::clone(async_state);
            let core_fn = store.create_host_func_with_caller(
                CoreFuncType::new(vec![CoreValType::I32], Vec::new()),
                move |_caller, args| {
                    let handle = expect_i32_arg(args, 0, "canon future.drop-readable")? as u32;
                    async_handle
                        .lock()
                        .map_err(|_| {
                            ComponentError::resource("async state lock poisoned")
                                .into_runtime_error()
                        })?
                        .future_drop_readable(handle)
                        .map_err(ComponentError::into_runtime_error)?;
                    Ok(Vec::new())
                },
            )?;
            scope.core_funcs.push(core_fn);
        }
        CanonFunc::FutureDropWritable { ty } => {
            let _ = expect_future_elem_type(scope, *ty)?;
            let async_handle = Arc::clone(async_state);
            let core_fn = store.create_host_func_with_caller(
                CoreFuncType::new(vec![CoreValType::I32], Vec::new()),
                move |_caller, args| {
                    let handle = expect_i32_arg(args, 0, "canon future.drop-writable")? as u32;
                    async_handle
                        .lock()
                        .map_err(|_| {
                            ComponentError::resource("async state lock poisoned")
                                .into_runtime_error()
                        })?
                        .future_drop_writable(handle)
                        .map_err(ComponentError::into_runtime_error)?;
                    Ok(Vec::new())
                },
            )?;
            scope.core_funcs.push(core_fn);
        }
        CanonFunc::ErrorContextNew { options } => {
            let validated = validate_async_builtin_options(
                "canon error-context.new",
                options,
                false,
                false,
                scope.core_memories.len(),
                scope.core_funcs.len(),
            )?;
            let runtime_opts = resolve_runtime_opts(store, scope, validated, limits)?;
            let async_handle = Arc::clone(async_state);
            let core_fn = store.create_host_func_with_caller(
                CoreFuncType::new(
                    vec![CoreValType::I32, CoreValType::I32],
                    vec![CoreValType::I32],
                ),
                move |caller, args| {
                    let ptr = expect_i32_arg(args, 0, "canon error-context.new")? as u32;
                    let len = expect_i32_arg(args, 1, "canon error-context.new")? as u32;
                    let msg = load_string(caller.store(), &runtime_opts, ptr, len)
                        .map_err(ComponentError::into_runtime_error)?;
                    let handle = async_handle
                        .lock()
                        .map_err(|_| {
                            ComponentError::resource("async state lock poisoned")
                                .into_runtime_error()
                        })?
                        .error_context_new(msg)
                        .map_err(ComponentError::into_runtime_error)?;
                    Ok(vec![Value::I32(handle as i32)])
                },
            )?;
            scope.core_funcs.push(core_fn);
        }
        CanonFunc::ErrorContextDebugMessage { options } => {
            let validated = validate_async_builtin_options(
                "canon error-context.debug-message",
                options,
                true,
                false,
                scope.core_memories.len(),
                scope.core_funcs.len(),
            )?;
            let runtime_opts = resolve_runtime_opts(store, scope, validated, limits)?;
            let res_handle = Arc::clone(resources);
            let async_handle = Arc::clone(async_state);
            let core_fn = store.create_host_func_with_caller(
                CoreFuncType::new(vec![CoreValType::I32, CoreValType::I32], Vec::new()),
                move |caller, args| {
                    let handle =
                        expect_i32_arg(args, 0, "canon error-context.debug-message")? as u32;
                    let retptr =
                        expect_i32_arg(args, 1, "canon error-context.debug-message")? as u32;
                    let msg = {
                        let guard = async_handle.lock().map_err(|_| {
                            ComponentError::resource("async state lock poisoned")
                                .into_runtime_error()
                        })?;
                        guard
                            .error_context_debug_message(handle)
                            .map(ToOwned::to_owned)
                            .map_err(ComponentError::into_runtime_error)?
                    };
                    let mut temp_scope = CallBorrowScope::new();
                    store_to_memory(
                        caller.store(),
                        &runtime_opts,
                        &res_handle,
                        &mut temp_scope,
                        retptr,
                        &ValType::String,
                        &ComponentVal::String(msg),
                    )
                    .map_err(ComponentError::into_runtime_error)?;
                    Ok(Vec::new())
                },
            )?;
            scope.core_funcs.push(core_fn);
        }
        CanonFunc::ErrorContextDrop => {
            let async_handle = Arc::clone(async_state);
            let core_fn = store.create_host_func_with_caller(
                CoreFuncType::new(vec![CoreValType::I32], Vec::new()),
                move |_caller, args| {
                    let handle = expect_i32_arg(args, 0, "canon error-context.drop")? as u32;
                    async_handle
                        .lock()
                        .map_err(|_| {
                            ComponentError::resource("async state lock poisoned")
                                .into_runtime_error()
                        })?
                        .error_context_drop(handle)
                        .map_err(ComponentError::into_runtime_error)?;
                    Ok(Vec::new())
                },
            )?;
            scope.core_funcs.push(core_fn);
        }
    }
    Ok(())
}
