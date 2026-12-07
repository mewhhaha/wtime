//! Static WebAssembly Component Model DAG composition (`wac` / `wasm-compose` style).
//!
//! [`ComponentComposer`] wires imports of one or more validated WebAssembly components to exports
//! of other components (exact name or Component Model SemVer-compatible interface matching),
//! detects dependency cycles, deduplicates shared unresolved host imports, re-exports the root
//! component's exports, and emits a single self-contained standard Component Model binary
//! validated by [`crate::binary::decode_and_validate`].

use std::collections::{BTreeMap, BTreeSet, VecDeque};

use crate::binary::{COMPONENT_HEADER, DecodedComponent, DecodedSection, decode_and_validate};
use crate::encode::{
    encode_aliases_section, encode_core_types_section, encode_exports_section,
    encode_imports_section, encode_instances_section, encode_raw_component_section,
    encode_types_section,
};
use crate::linker::semver_interfaces_compatible;
use crate::types::{
    Alias, ComponentError, ComponentLimits, ComponentResult, CoreSort, CoreType, Export,
    ExternDesc, Import, InstanceExpr, RawComponentType, RawDefinedType, RawFuncType, RawValType,
    RawVariantCase, Sort, TypeBound,
};

/// Result of composing a component DAG, pairing the emitted Component Model binary with the
/// exact topological instantiation order of the embedded child components.
#[derive(Clone, Debug)]
pub struct ComposedComponentPlan {
    /// Emitted standard WebAssembly Component Model binary (`\0asm\x0d\x00\x01\x00`).
    pub bytes: Vec<u8>,
    /// Names of embedded child components in exact Section 4 / instantiation order.
    pub ordered_components: Vec<String>,
}

#[derive(Clone)]
struct ComponentNode {
    name: String,
    raw_bytes: Vec<u8>,
    imports: Vec<Import>,
    exports: Vec<Export>,
    type_entries: Vec<SourceTypeEntry>,
    /// Maps component-local `instance` index space entries created by top-level imports to their
    /// import name, enabling lifting `Alias::InstanceExport` types referenced by standalone
    /// function/value/type imports.
    imported_instance_names: BTreeMap<u32, String>,
}

#[derive(Clone)]
enum SourceTypeEntry {
    Raw(RawComponentType),
    ImportedSubResource {
        import_name: String,
    },
    ImportedEq(u32),
    AliasedFromInstance {
        instance_idx: u32,
        export_name: String,
    },
    Opaque,
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct WiringTarget {
    provider_idx: usize,
    provider_export: String,
    sort: Sort,
}

/// Static WebAssembly Component Model composer that builds a single composed component binary
/// from a directed acyclic graph (DAG) of component binaries.
///
/// Unwired imports across all reachable components are hoisted and deduplicated as top-level
/// imports of the composed component (for example, shared WASI host interfaces), while all exports
/// of the designated root component are re-exported at the top level.
#[derive(Clone, Default)]
pub struct ComponentComposer {
    limits: ComponentLimits,
    nodes: Vec<ComponentNode>,
    name_to_idx: BTreeMap<String, usize>,
    root: Option<usize>,
    /// `(consumer_idx, consumer_import_name) -> WiringTarget`.
    wirings: BTreeMap<(usize, String), WiringTarget>,
}

impl ComponentComposer {
    /// Creates a new composer using default [`ComponentLimits`].
    pub fn new() -> Self {
        Self::with_limits(ComponentLimits::default())
    }

    /// Creates a new composer enforcing explicit [`ComponentLimits`] on input and output binaries.
    pub fn with_limits(limits: ComponentLimits) -> Self {
        Self {
            limits,
            nodes: Vec::new(),
            name_to_idx: BTreeMap::new(),
            root: None,
            wirings: BTreeMap::new(),
        }
    }

    /// Registers a named component binary in the composition graph.
    ///
    /// The first registered component becomes the default root unless overridden with
    /// [`Self::set_root`].
    pub fn add_component(
        &mut self,
        name: impl Into<String>,
        bytes: impl Into<Vec<u8>>,
    ) -> ComponentResult<&mut Self> {
        let name = name.into();
        if self.name_to_idx.contains_key(&name) {
            return Err(ComponentError::link(format!(
                "duplicate component name '{name}' in composer"
            )));
        }
        let raw_bytes = bytes.into();
        let decoded = decode_and_validate(&raw_bytes, &self.limits)?;
        let node = inspect_node(name.clone(), raw_bytes, decoded);
        let idx = self.nodes.len();
        self.nodes.push(node);
        self.name_to_idx.insert(name, idx);
        if self.root.is_none() {
            self.root = Some(idx);
        }
        Ok(self)
    }

    /// Sets the root component whose exports become the top-level exports of the composed binary.
    pub fn set_root(&mut self, name: &str) -> ComponentResult<&mut Self> {
        let idx = self.lookup_node(name)?;
        self.root = Some(idx);
        Ok(self)
    }

    /// Explicitly satisfies `consumer`'s import `consumer_import` using `provider`'s export
    /// `provider_export`.
    ///
    /// Both `consumer_import` and `provider_export` support exact matches as well as Component
    /// Model SemVer-compatible versioned interface lookup when no exact match exists.
    pub fn wire(
        &mut self,
        consumer: &str,
        consumer_import: &str,
        provider: &str,
        provider_export: &str,
    ) -> ComponentResult<&mut Self> {
        let consumer_idx = self.lookup_node(consumer)?;
        let provider_idx = self.lookup_node(provider)?;
        if consumer_idx == provider_idx {
            return Err(ComponentError::link(format!(
                "component '{consumer}' cannot wire an import to itself"
            )));
        }

        let imp = find_matching_import(&self.nodes[consumer_idx].imports, consumer_import)
            .ok_or_else(|| {
                ComponentError::link(format!(
                    "component '{consumer}' has no import matching '{consumer_import}'"
                ))
            })?;
        let imp_name = imp.name.name.clone();
        let imp_sort = sort_of_extern_desc(imp.desc);
        if matches!(imp_sort, Sort::Core(_)) {
            return Err(ComponentError::link(format!(
                "cannot wire core-sort import '{imp_name}' across component composition boundary"
            )));
        }

        let exp = find_matching_export(
            &self.nodes[provider_idx].exports,
            provider_export,
            Some(imp_sort),
        )
        .ok_or_else(|| {
            ComponentError::link(format!(
                "component '{provider}' has no {imp_sort:?} export matching '{provider_export}'"
            ))
        })?;
        let exp_name = exp.name.name.clone();

        self.wirings.insert(
            (consumer_idx, imp_name),
            WiringTarget {
                provider_idx,
                provider_export: exp_name,
                sort: imp_sort,
            },
        );
        Ok(self)
    }

    /// Automatically wires every still-unsatisfied import of `consumer` that matches an export of
    /// `provider` by exact name or SemVer-compatible interface version and matching [`Sort`].
    ///
    /// Returns the number of newly wired imports.
    pub fn plug(&mut self, consumer: &str, provider: &str) -> ComponentResult<usize> {
        let consumer_idx = self.lookup_node(consumer)?;
        let provider_idx = self.lookup_node(provider)?;
        if consumer_idx == provider_idx {
            return Err(ComponentError::link(format!(
                "component '{consumer}' cannot plug into itself"
            )));
        }

        let consumer_imports: Vec<(String, Sort)> = self.nodes[consumer_idx]
            .imports
            .iter()
            .map(|imp| (imp.name.name.clone(), sort_of_extern_desc(imp.desc)))
            .collect();

        let mut wired_count = 0usize;
        for (imp_name, imp_sort) in consumer_imports {
            if matches!(imp_sort, Sort::Core(_)) {
                continue;
            }
            if self.wirings.contains_key(&(consumer_idx, imp_name.clone())) {
                continue;
            }
            if let Some(exp) =
                find_matching_export(&self.nodes[provider_idx].exports, &imp_name, Some(imp_sort))
            {
                let exp_name = exp.name.name.clone();
                self.wirings.insert(
                    (consumer_idx, imp_name),
                    WiringTarget {
                        provider_idx,
                        provider_export: exp_name,
                        sort: imp_sort,
                    },
                );
                wired_count += 1;
            }
        }
        Ok(wired_count)
    }

    /// Wires a linear middleware chain for `interface` across `stages` (from outermost entry
    /// component `stages[0]` down to innermost backend `stages[n - 1]`).
    ///
    /// For each consecutive pair `(stages[i], stages[i + 1])`, wires `stages[i]`'s import of
    /// `interface` to `stages[i + 1]`'s export of `interface`.
    pub fn chain_interface(
        &mut self,
        interface: &str,
        stages: &[&str],
    ) -> ComponentResult<&mut Self> {
        if stages.len() < 2 {
            return Err(ComponentError::link(
                "chain_interface requires at least 2 component stages",
            ));
        }
        for pair in stages.windows(2) {
            self.wire(pair[0], interface, pair[1], interface)?;
        }
        Ok(self)
    }

    /// Validates the composition DAG and emits a self-contained composed Component Model binary
    /// along with the topological ordering of embedded components.
    pub fn compose_plan(&self) -> ComponentResult<ComposedComponentPlan> {
        let root_idx = self.root.ok_or_else(|| {
            ComponentError::link("ComponentComposer has no components registered")
        })?;

        // 1. Validate that the entire wiring graph is acyclic before pruning unreachable nodes.
        let _ = topo_sort_subset(
            self.nodes.len(),
            &(0..self.nodes.len()).collect(),
            &self.wirings,
            &self.nodes,
        )?;

        // 2. Collect all nodes reachable from `root_idx` via wired dependencies.
        let reachable = collect_reachable(root_idx, &self.wirings);
        let ordered = topo_sort_subset(self.nodes.len(), &reachable, &self.wirings, &self.nodes)?;

        // 3. Emit composed wrapper binary.
        let mut out = Vec::with_capacity(
            ordered
                .iter()
                .map(|&i| self.nodes[i].raw_bytes.len())
                .sum::<usize>()
                + 256,
        );
        out.extend_from_slice(&COMPONENT_HEADER);

        // Section 4: embed each reachable child component in topological order (0..ordered.len()).
        let mut node_to_comp_idx = BTreeMap::<usize, u32>::new();
        let mut ordered_components = Vec::with_capacity(ordered.len());
        for (pos, &node_idx) in ordered.iter().enumerate() {
            encode_raw_component_section(&mut out, &self.nodes[node_idx].raw_bytes);
            node_to_comp_idx.insert(node_idx, pos as u32);
            ordered_components.push(self.nodes[node_idx].name.clone());
        }

        // Wrapper index-space trackers.
        let mut spaces = WrapperIndexSpaces::default();
        let mut empty_inst_ty: Option<u32> = None;
        let mut empty_comp_ty: Option<u32> = None;
        let mut empty_core_mod_ty: Option<u32> = None;

        // Collect all unresolved imports across reachable nodes in topological order, deduplicated
        // by `(import.name.name, sort)`.
        struct HoistedSpec {
            node_idx: usize,
            import: Import,
            sort: Sort,
        }
        let mut hoisted_instance_specs = Vec::<HoistedSpec>::new();
        let mut hoisted_subresource_specs = Vec::<HoistedSpec>::new();
        let mut hoisted_other_specs = Vec::<HoistedSpec>::new();
        let mut seen_hoisted = BTreeSet::<(String, Sort)>::new();

        for &node_idx in &ordered {
            for imp in &self.nodes[node_idx].imports {
                if self
                    .wirings
                    .contains_key(&(node_idx, imp.name.name.clone()))
                {
                    continue;
                }
                let sort = sort_of_extern_desc(imp.desc);
                let key = (imp.name.name.clone(), sort);
                if !seen_hoisted.insert(key) {
                    continue;
                }
                let spec = HoistedSpec {
                    node_idx,
                    import: imp.clone(),
                    sort,
                };
                match imp.desc {
                    ExternDesc::Instance(_) => hoisted_instance_specs.push(spec),
                    ExternDesc::Type(TypeBound::SubResource) => {
                        hoisted_subresource_specs.push(spec)
                    }
                    _ => hoisted_other_specs.push(spec),
                }
            }
        }

        // Map `(import_name, sort) -> wrapper index`.
        let mut hoisted_indices = BTreeMap::<(String, Sort), u32>::new();
        let mut hoisted_instance_by_name = BTreeMap::<String, u32>::new();
        let mut hoisted_subresource_by_name = BTreeMap::<String, u32>::new();

        // Phase A: Hoist all unresolved Instance imports first using a single empty `(instance)`
        // descriptor; each nested child validates its full strict `InstanceTypeDecl` signature.
        if !hoisted_instance_specs.is_empty() {
            let ty_idx = *empty_inst_ty.get_or_insert_with(|| {
                encode_types_section(&mut out, &[RawComponentType::Instance(Vec::new())]);
                spaces.alloc(Sort::Type)
            });
            let mut imports_sec = Vec::with_capacity(hoisted_instance_specs.len());
            for spec in &hoisted_instance_specs {
                let idx = spaces.alloc(Sort::Instance);
                hoisted_indices.insert((spec.import.name.name.clone(), Sort::Instance), idx);
                hoisted_instance_by_name.insert(spec.import.name.name.clone(), idx);
                imports_sec.push(Import {
                    name: spec.import.name.clone(),
                    desc: ExternDesc::Instance(ty_idx),
                });
            }
            encode_imports_section(&mut out, &imports_sec);
        }

        // Phase B: Hoist all unresolved SubResource imports next so hoisted functions/values can
        // reference them via `own<R>` / `borrow<R>`.
        if !hoisted_subresource_specs.is_empty() {
            let mut imports_sec = Vec::with_capacity(hoisted_subresource_specs.len());
            for spec in &hoisted_subresource_specs {
                let idx = spaces.alloc(Sort::Type);
                hoisted_indices.insert((spec.import.name.name.clone(), Sort::Type), idx);
                hoisted_subresource_by_name.insert(spec.import.name.name.clone(), idx);
                imports_sec.push(Import {
                    name: spec.import.name.clone(),
                    desc: ExternDesc::Type(TypeBound::SubResource),
                });
            }
            encode_imports_section(&mut out, &imports_sec);
        }

        // Phase C: Hoist remaining unresolved imports (Func, Value, Type(Eq), Component, CoreModule).
        for spec in &hoisted_other_specs {
            let node = &self.nodes[spec.node_idx];
            let mut lifter = TypeLifter {
                node,
                out: &mut out,
                spaces: &mut spaces,
                hoisted_instance_by_name: &hoisted_instance_by_name,
                hoisted_subresource_by_name: &hoisted_subresource_by_name,
                remapped: BTreeMap::new(),
            };
            let new_desc = match spec.import.desc {
                ExternDesc::Func(orig_ty) => {
                    let lifted_ty = lifter.lift_type(orig_ty)?;
                    ExternDesc::Func(lifted_ty)
                }
                ExternDesc::Value(vt) => {
                    let lifted_vt = lifter.lift_valtype(vt)?;
                    ExternDesc::Value(lifted_vt)
                }
                ExternDesc::Type(TypeBound::Eq(orig_ty)) => {
                    let lifted_ty = lifter.lift_type(orig_ty)?;
                    ExternDesc::Type(TypeBound::Eq(lifted_ty))
                }
                ExternDesc::Component(_) => {
                    let ty_idx = *empty_comp_ty.get_or_insert_with(|| {
                        encode_types_section(&mut out, &[RawComponentType::Component(Vec::new())]);
                        spaces.alloc(Sort::Type)
                    });
                    ExternDesc::Component(ty_idx)
                }
                ExternDesc::CoreModule(_) => {
                    let cty_idx = *empty_core_mod_ty.get_or_insert_with(|| {
                        encode_core_types_section(&mut out, &[CoreType::Module(Vec::new())]);
                        spaces.alloc(Sort::Core(CoreSort::Type))
                    });
                    ExternDesc::CoreModule(cty_idx)
                }
                ExternDesc::Instance(_) | ExternDesc::Type(TypeBound::SubResource) => {
                    unreachable!()
                }
            };
            let idx = spaces.alloc(spec.sort);
            hoisted_indices.insert((spec.import.name.name.clone(), spec.sort), idx);
            encode_imports_section(
                &mut out,
                &[Import {
                    name: spec.import.name.clone(),
                    desc: new_desc,
                }],
            );
        }

        // Phase D: Instantiate each reachable child component in topological order.
        let mut node_inst_idx = BTreeMap::<usize, u32>::new();
        let mut aliased_exports = BTreeMap::<(usize, String, Sort), u32>::new();

        for &node_idx in &ordered {
            let node = &self.nodes[node_idx];
            let mut new_aliases = Vec::new();
            let mut inst_args = Vec::with_capacity(node.imports.len());

            for imp in &node.imports {
                let imp_sort = sort_of_extern_desc(imp.desc);
                let wrapper_idx =
                    if let Some(target) = self.wirings.get(&(node_idx, imp.name.name.clone())) {
                        let alias_key = (
                            target.provider_idx,
                            target.provider_export.clone(),
                            target.sort,
                        );
                        if let Some(&existing) = aliased_exports.get(&alias_key) {
                            existing
                        } else {
                            let provider_inst = node_inst_idx[&target.provider_idx];
                            new_aliases.push(Alias::InstanceExport {
                                sort: target.sort,
                                instance: provider_inst,
                                name: target.provider_export.clone(),
                            });
                            let idx = spaces.alloc(target.sort);
                            aliased_exports.insert(alias_key, idx);
                            idx
                        }
                    } else {
                        *hoisted_indices
                            .get(&(imp.name.name.clone(), imp_sort))
                            .ok_or_else(|| {
                                ComponentError::link(format!(
                                    "internal error: missing hoisted import '{}'",
                                    imp.name.name
                                ))
                            })?
                    };
                inst_args.push((imp.name.name.clone(), imp_sort, wrapper_idx));
            }

            if !new_aliases.is_empty() {
                encode_aliases_section(&mut out, &new_aliases);
            }
            let comp_idx = node_to_comp_idx[&node_idx];
            encode_instances_section(
                &mut out,
                &[InstanceExpr::Instantiate {
                    component: comp_idx,
                    args: inst_args,
                }],
            );
            let inst_idx = spaces.alloc(Sort::Instance);
            node_inst_idx.insert(node_idx, inst_idx);
        }

        // Phase E: Alias and re-export all top-level exports of the root component.
        let root_node = &self.nodes[root_idx];
        let root_inst = node_inst_idx[&root_idx];
        let mut root_aliases = Vec::new();
        let mut root_exports = Vec::with_capacity(root_node.exports.len());
        for exp in &root_node.exports {
            if matches!(exp.sort, Sort::Core(_)) {
                return Err(ComponentError::link(format!(
                    "cannot re-export core-sort root export '{}' from composed component",
                    exp.name.name
                )));
            }
            let alias_key = (root_idx, exp.name.name.clone(), exp.sort);
            let wrapper_idx = if let Some(&existing) = aliased_exports.get(&alias_key) {
                existing
            } else {
                root_aliases.push(Alias::InstanceExport {
                    sort: exp.sort,
                    instance: root_inst,
                    name: exp.name.name.clone(),
                });
                let idx = spaces.alloc(exp.sort);
                aliased_exports.insert(alias_key, idx);
                idx
            };
            root_exports.push(Export {
                name: exp.name.clone(),
                sort: exp.sort,
                index: wrapper_idx,
                desc: None,
            });
        }
        if !root_aliases.is_empty() {
            encode_aliases_section(&mut out, &root_aliases);
        }
        if !root_exports.is_empty() {
            encode_exports_section(&mut out, &root_exports);
        }

        // Self-verify the composed binary against ComponentLimits and static validation rules.
        let _ = decode_and_validate(&out, &self.limits)?;

        Ok(ComposedComponentPlan {
            bytes: out,
            ordered_components,
        })
    }

    /// Validates the composition DAG and returns the emitted composed Component Model binary.
    pub fn compose_bytes(&self) -> ComponentResult<Vec<u8>> {
        Ok(self.compose_plan()?.bytes)
    }

    fn lookup_node(&self, name: &str) -> ComponentResult<usize> {
        self.name_to_idx
            .get(name)
            .copied()
            .ok_or_else(|| ComponentError::link(format!("unknown component '{name}' in composer")))
    }
}

/// Convenience helper that plugs one or more `plugs` into `socket_bytes` and returns a single
/// validated Component Model binary.
///
/// Each plug satisfies any matching unsatisfied imports of `socket_bytes` as well as any
/// unsatisfied imports of earlier plugs (enabling middleware chains like
/// `[middleware, backend]` plugged into `app`). Returns an error if any plug fails to satisfy at
/// least one import.
pub fn compose_plug(socket_bytes: &[u8], plugs: &[&[u8]]) -> ComponentResult<Vec<u8>> {
    let mut composer = ComponentComposer::new();
    composer.add_component("socket", socket_bytes.to_vec())?;
    let mut consumers = vec!["socket".to_owned()];
    for (idx, plug_bytes) in plugs.iter().enumerate() {
        let plug_name = format!("plug-{idx}");
        composer.add_component(plug_name.clone(), plug_bytes.to_vec())?;
        let mut matched = 0usize;
        for consumer in &consumers {
            matched += composer.plug(consumer, &plug_name)?;
        }
        if matched == 0 {
            return Err(ComponentError::link(format!(
                "plug #{idx} did not match any unsatisfied import"
            )));
        }
        consumers.push(plug_name);
    }
    composer.compose_bytes()
}

// -----------------------------------------------------------------------------
// Internal DAG & Type-Lifting Helpers
// -----------------------------------------------------------------------------

#[derive(Default)]
struct WrapperIndexSpaces {
    funcs: u32,
    values: u32,
    types: u32,
    components: u32,
    instances: u32,
    core_modules: u32,
    core_types: u32,
}

impl WrapperIndexSpaces {
    fn alloc(&mut self, sort: Sort) -> u32 {
        match sort {
            Sort::Func => {
                let i = self.funcs;
                self.funcs += 1;
                i
            }
            Sort::Value => {
                let i = self.values;
                self.values += 1;
                i
            }
            Sort::Type => {
                let i = self.types;
                self.types += 1;
                i
            }
            Sort::Component => {
                let i = self.components;
                self.components += 1;
                i
            }
            Sort::Instance => {
                let i = self.instances;
                self.instances += 1;
                i
            }
            Sort::Core(CoreSort::Module) => {
                let i = self.core_modules;
                self.core_modules += 1;
                i
            }
            Sort::Core(CoreSort::Type) => {
                let i = self.core_types;
                self.core_types += 1;
                i
            }
            Sort::Core(_) => 0,
        }
    }
}

struct TypeLifter<'a> {
    node: &'a ComponentNode,
    out: &'a mut Vec<u8>,
    spaces: &'a mut WrapperIndexSpaces,
    hoisted_instance_by_name: &'a BTreeMap<String, u32>,
    hoisted_subresource_by_name: &'a BTreeMap<String, u32>,
    remapped: BTreeMap<u32, u32>,
}

impl TypeLifter<'_> {
    fn lift_valtype(&mut self, vt: RawValType) -> ComponentResult<RawValType> {
        match vt {
            RawValType::Primitive(p) => Ok(RawValType::Primitive(p)),
            RawValType::TypeIdx(idx) => Ok(RawValType::TypeIdx(self.lift_type(idx)?)),
        }
    }

    fn lift_opt_valtype(&mut self, vt: Option<RawValType>) -> ComponentResult<Option<RawValType>> {
        match vt {
            None => Ok(None),
            Some(v) => Ok(Some(self.lift_valtype(v)?)),
        }
    }

    fn lift_type(&mut self, orig_idx: u32) -> ComponentResult<u32> {
        if let Some(&mapped) = self.remapped.get(&orig_idx) {
            return Ok(mapped);
        }
        let entry = self
            .node
            .type_entries
            .get(orig_idx as usize)
            .cloned()
            .ok_or_else(|| {
                ComponentError::link(format!(
                    "component '{}' type index {orig_idx} out of bounds while lifting import type",
                    self.node.name
                ))
            })?;

        let new_idx = match entry {
            SourceTypeEntry::ImportedSubResource { import_name } => *self
                .hoisted_subresource_by_name
                .get(&import_name)
                .ok_or_else(|| {
                    ComponentError::link(format!(
                        "hoisted import in '{}' references wired/unavailable resource '{import_name}'",
                        self.node.name
                    ))
                })?,
            SourceTypeEntry::ImportedEq(inner) => self.lift_type(inner)?,
            SourceTypeEntry::AliasedFromInstance {
                instance_idx,
                export_name,
            } => {
                let imp_name = self
                    .node
                    .imported_instance_names
                    .get(&instance_idx)
                    .ok_or_else(|| {
                        ComponentError::link(format!(
                            "hoisted import in '{}' references non-hoisted instance {instance_idx}",
                            self.node.name
                        ))
                    })?;
                let wrapper_inst = *self.hoisted_instance_by_name.get(imp_name).ok_or_else(|| {
                    ComponentError::link(format!(
                        "hoisted import in '{}' references wired instance '{imp_name}'",
                        self.node.name
                    ))
                })?;
                encode_aliases_section(
                    self.out,
                    &[Alias::InstanceExport {
                        sort: Sort::Type,
                        instance: wrapper_inst,
                        name: export_name,
                    }],
                );
                self.spaces.alloc(Sort::Type)
            }
            SourceTypeEntry::Raw(raw) => {
                let remapped_raw = self.remap_raw_type(&raw)?;
                encode_types_section(self.out, &[remapped_raw]);
                self.spaces.alloc(Sort::Type)
            }
            SourceTypeEntry::Opaque => {
                return Err(ComponentError::link(format!(
                    "cannot hoist import type {orig_idx} in '{}' because it depends on a non-hoistable type",
                    self.node.name
                )));
            }
        };
        self.remapped.insert(orig_idx, new_idx);
        Ok(new_idx)
    }

    fn remap_raw_type(&mut self, raw: &RawComponentType) -> ComponentResult<RawComponentType> {
        match raw {
            RawComponentType::Defined(def) => {
                let mapped = match def {
                    RawDefinedType::Primitive(p) => RawDefinedType::Primitive(*p),
                    RawDefinedType::ErrorContext => RawDefinedType::ErrorContext,
                    RawDefinedType::Record(fields) => {
                        let mut out = Vec::with_capacity(fields.len());
                        for (name, vt) in fields {
                            out.push((name.clone(), self.lift_valtype(*vt)?));
                        }
                        RawDefinedType::Record(out)
                    }
                    RawDefinedType::Variant(cases) => {
                        let mut out = Vec::with_capacity(cases.len());
                        for c in cases {
                            out.push(RawVariantCase {
                                name: c.name.clone(),
                                ty: self.lift_opt_valtype(c.ty)?,
                                refines: c.refines,
                            });
                        }
                        RawDefinedType::Variant(out)
                    }
                    RawDefinedType::List(elem) => RawDefinedType::List(self.lift_valtype(*elem)?),
                    RawDefinedType::Tuple(elems) => {
                        let mut out = Vec::with_capacity(elems.len());
                        for &vt in elems {
                            out.push(self.lift_valtype(vt)?);
                        }
                        RawDefinedType::Tuple(out)
                    }
                    RawDefinedType::Flags(labels) => RawDefinedType::Flags(labels.clone()),
                    RawDefinedType::Enum(cases) => RawDefinedType::Enum(cases.clone()),
                    RawDefinedType::Option(inner) => {
                        RawDefinedType::Option(self.lift_valtype(*inner)?)
                    }
                    RawDefinedType::Result { ok, err } => RawDefinedType::Result {
                        ok: self.lift_opt_valtype(*ok)?,
                        err: self.lift_opt_valtype(*err)?,
                    },
                    RawDefinedType::Own(idx) => RawDefinedType::Own(self.lift_type(*idx)?),
                    RawDefinedType::Borrow(idx) => RawDefinedType::Borrow(self.lift_type(*idx)?),
                    RawDefinedType::Stream(elem) => {
                        RawDefinedType::Stream(self.lift_opt_valtype(*elem)?)
                    }
                    RawDefinedType::Future(elem) => {
                        RawDefinedType::Future(self.lift_opt_valtype(*elem)?)
                    }
                };
                Ok(RawComponentType::Defined(mapped))
            }
            RawComponentType::Func(rf) => {
                let mut params = Vec::with_capacity(rf.params.len());
                for (name, vt) in &rf.params {
                    params.push((name.clone(), self.lift_valtype(*vt)?));
                }
                let result = self.lift_opt_valtype(rf.result)?;
                let mut named_results = Vec::with_capacity(rf.named_results.len());
                for (name, vt) in &rf.named_results {
                    named_results.push((name.clone(), self.lift_valtype(*vt)?));
                }
                Ok(RawComponentType::Func(RawFuncType {
                    params,
                    result,
                    named_results,
                    is_async: rf.is_async,
                }))
            }
            RawComponentType::Instance(_) => Ok(RawComponentType::Instance(Vec::new())),
            RawComponentType::Component(_) => Ok(RawComponentType::Component(Vec::new())),
            RawComponentType::Resource { .. } => Err(ComponentError::link(format!(
                "cannot hoist local concrete resource definition from '{}'",
                self.node.name
            ))),
        }
    }
}

fn inspect_node(name: String, raw_bytes: Vec<u8>, decoded: DecodedComponent) -> ComponentNode {
    let mut imports = Vec::new();
    let mut exports = Vec::new();
    let mut type_entries = Vec::new();
    let mut imported_instance_names = BTreeMap::new();
    let mut instance_count = 0u32;

    for section in &decoded.sections {
        match section {
            DecodedSection::Types(tys) => {
                for ty in tys {
                    type_entries.push(SourceTypeEntry::Raw(ty.clone()));
                }
            }
            DecodedSection::Imports(imps) => {
                for imp in imps {
                    imports.push(imp.clone());
                    match imp.desc {
                        ExternDesc::Instance(_) => {
                            imported_instance_names.insert(instance_count, imp.name.name.clone());
                            instance_count += 1;
                        }
                        ExternDesc::Type(TypeBound::SubResource) => {
                            type_entries.push(SourceTypeEntry::ImportedSubResource {
                                import_name: imp.name.name.clone(),
                            });
                        }
                        ExternDesc::Type(TypeBound::Eq(idx)) => {
                            type_entries.push(SourceTypeEntry::ImportedEq(idx));
                        }
                        _ => {}
                    }
                }
            }
            DecodedSection::Instances(exprs) => {
                instance_count += exprs.len() as u32;
            }
            DecodedSection::Aliases(aliases) => {
                for alias in aliases {
                    match alias {
                        Alias::InstanceExport {
                            sort: Sort::Type,
                            instance,
                            name: exp_name,
                        } => {
                            type_entries.push(SourceTypeEntry::AliasedFromInstance {
                                instance_idx: *instance,
                                export_name: exp_name.clone(),
                            });
                        }
                        Alias::InstanceExport {
                            sort: Sort::Instance,
                            ..
                        } => {
                            instance_count += 1;
                        }
                        Alias::Outer {
                            sort: Sort::Type,
                            count: 0,
                            index,
                        } => {
                            let cloned = type_entries
                                .get(*index as usize)
                                .cloned()
                                .unwrap_or(SourceTypeEntry::Opaque);
                            type_entries.push(cloned);
                        }
                        Alias::Outer {
                            sort: Sort::Type, ..
                        } => {
                            type_entries.push(SourceTypeEntry::Opaque);
                        }
                        Alias::Outer {
                            sort: Sort::Instance,
                            ..
                        } => {
                            instance_count += 1;
                        }
                        _ => {}
                    }
                }
            }
            DecodedSection::Exports(exps) => {
                for exp in exps {
                    exports.push(exp.clone());
                    match exp.sort {
                        Sort::Type => {
                            let cloned = type_entries
                                .get(exp.index as usize)
                                .cloned()
                                .unwrap_or(SourceTypeEntry::Opaque);
                            type_entries.push(cloned);
                        }
                        Sort::Instance => {
                            instance_count += 1;
                        }
                        _ => {}
                    }
                }
            }
            _ => {}
        }
    }

    ComponentNode {
        name,
        raw_bytes,
        imports,
        exports,
        type_entries,
        imported_instance_names,
    }
}

fn sort_of_extern_desc(desc: ExternDesc) -> Sort {
    match desc {
        ExternDesc::CoreModule(_) => Sort::Core(CoreSort::Module),
        ExternDesc::Func(_) => Sort::Func,
        ExternDesc::Value(_) => Sort::Value,
        ExternDesc::Type(_) => Sort::Type,
        ExternDesc::Component(_) => Sort::Component,
        ExternDesc::Instance(_) => Sort::Instance,
    }
}

fn names_match_exact_or_semver(requested: &str, candidate: &str) -> bool {
    requested == candidate || semver_interfaces_compatible(requested, candidate)
}

fn find_matching_import<'a>(imports: &'a [Import], name: &str) -> Option<&'a Import> {
    if let Some(exact) = imports.iter().find(|imp| imp.name.name == name) {
        return Some(exact);
    }
    imports
        .iter()
        .find(|imp| semver_interfaces_compatible(name, &imp.name.name))
}

fn find_matching_export<'a>(
    exports: &'a [Export],
    name: &str,
    expected_sort: Option<Sort>,
) -> Option<&'a Export> {
    let sort_ok = |exp: &Export| expected_sort.is_none_or(|s| exp.sort == s);
    if let Some(exact) = exports
        .iter()
        .find(|exp| sort_ok(exp) && exp.name.name == name)
    {
        return Some(exact);
    }
    exports
        .iter()
        .find(|exp| sort_ok(exp) && names_match_exact_or_semver(name, &exp.name.name))
}

fn collect_reachable(
    root: usize,
    wirings: &BTreeMap<(usize, String), WiringTarget>,
) -> BTreeSet<usize> {
    let mut visited = BTreeSet::new();
    let mut queue = VecDeque::new();
    visited.insert(root);
    queue.push_back(root);
    while let Some(cur) = queue.pop_front() {
        for ((consumer, _), target) in wirings {
            if *consumer == cur && visited.insert(target.provider_idx) {
                queue.push_back(target.provider_idx);
            }
        }
    }
    visited
}

fn topo_sort_subset(
    total_nodes: usize,
    subset: &BTreeSet<usize>,
    wirings: &BTreeMap<(usize, String), WiringTarget>,
    nodes: &[ComponentNode],
) -> ComponentResult<Vec<usize>> {
    // Edge `provider -> consumer` means `provider` must be instantiated before `consumer`.
    let mut adj: Vec<BTreeSet<usize>> = vec![BTreeSet::new(); total_nodes];
    let mut indegree: BTreeMap<usize, usize> = subset.iter().map(|&i| (i, 0)).collect();

    for ((consumer, _), target) in wirings {
        let provider = target.provider_idx;
        if subset.contains(consumer)
            && subset.contains(&provider)
            && adj[provider].insert(*consumer)
        {
            *indegree.entry(*consumer).or_default() += 1;
        }
    }

    let mut ready = BTreeSet::new();
    for (&node, &deg) in &indegree {
        if deg == 0 {
            ready.insert(node);
        }
    }

    let mut ordered = Vec::with_capacity(subset.len());
    while let Some(u) = ready.pop_first() {
        ordered.push(u);
        for &v in &adj[u] {
            if let Some(deg) = indegree.get_mut(&v) {
                *deg -= 1;
                if *deg == 0 {
                    ready.insert(v);
                }
            }
        }
    }

    if ordered.len() != subset.len() {
        let cycle_nodes: Vec<&str> = indegree
            .iter()
            .filter_map(|(&idx, &deg)| (deg > 0).then_some(nodes[idx].name.as_str()))
            .collect();
        return Err(ComponentError::link(format!(
            "dependency cycle detected among composed components: {}",
            cycle_nodes.join(" -> ")
        )));
    }
    Ok(ordered)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::binary::decode_component;
    use crate::encode::encode_component;
    use crate::types::{CanonFunc, CoreInstanceExpr, ExternName, PrimitiveType};

    /// Builds a minimal core module exporting `(func (export "f") (param i32) (result i32) ...)`
    /// that optionally imports `("env", "g")` `(param i32) (result i32)` and returns `g(x) + add`.
    fn minimal_core_module(import_g: bool, add_const: i32) -> Vec<u8> {
        let mut out = vec![0x00, 0x61, 0x73, 0x6d, 0x01, 0x00, 0x00, 0x00];
        // Type section: (i32) -> (i32)
        out.extend_from_slice(&[1, 6, 1, 0x60, 1, 0x7f, 1, 0x7f]);
        if import_g {
            // Import section: ("env", "g") func type 0
            out.extend_from_slice(&[2, 9, 1, 3, b'e', b'n', b'v', 1, b'g', 0x00, 0]);
        }
        // Function section: 1 func of type 0
        out.extend_from_slice(&[3, 2, 1, 0]);
        // Export section: "f" -> func (1 if import_g else 0)
        let f_idx = u8::from(import_g);
        out.extend_from_slice(&[7, 5, 1, 1, b'f', 0x00, f_idx]);
        // Code section
        let mut body = vec![0x00]; // 0 locals
        body.extend_from_slice(&[0x20, 0x00]); // local.get 0
        if import_g {
            body.extend_from_slice(&[0x10, 0x00]); // call 0 (g)
        }
        body.push(0x41); // i32.const
        // small signed LEB128 for add_const (0..63)
        body.push((add_const & 0x7f) as u8);
        body.push(0x6a); // i32.add
        body.push(0x0b); // end
        let mut code_sec = vec![1, body.len() as u8];
        code_sec.extend_from_slice(&body);
        out.push(10);
        out.push(code_sec.len() as u8);
        out.extend_from_slice(&code_sec);
        out
    }

    /// Builds a valid component importing optional `import_iface` (with func `op(u32) -> u32`)
    /// and exporting `export_iface` (with func `op(u32) -> u32`) backed by `minimal_core_module`.
    fn make_iface_component(
        import_iface: Option<&str>,
        export_iface: &str,
        add_const: i32,
    ) -> Vec<u8> {
        let mut sections = Vec::new();
        let mut next_type = 0u32;
        let mut next_inst = 0u32;
        let mut next_func = 0u32;

        // Type 0: func(x: u32) -> u32
        let op_func_ty = RawComponentType::Func(RawFuncType {
            params: vec![("x".into(), RawValType::Primitive(PrimitiveType::U32))],
            result: Some(RawValType::Primitive(PrimitiveType::U32)),
            named_results: Vec::new(),
            is_async: false,
        });
        sections.push(DecodedSection::Types(vec![op_func_ty.clone()]));
        let fty_idx = next_type;
        next_type += 1;

        let mut core_args = Vec::new();
        if let Some(imp_name) = import_iface {
            // Instance type exporting `op: func(x: u32) -> u32`
            let inst_ty = RawComponentType::Instance(vec![
                crate::types::InstanceTypeDecl::Type(op_func_ty.clone()),
                crate::types::InstanceTypeDecl::Export {
                    name: ExternName::plain("op"),
                    desc: ExternDesc::Func(0),
                },
            ]);
            sections.push(DecodedSection::Types(vec![inst_ty]));
            let ity_idx = next_type;
            next_type += 1;
            sections.push(DecodedSection::Imports(vec![Import {
                name: ExternName::interface(imp_name),
                desc: ExternDesc::Instance(ity_idx),
            }]));
            let imp_inst_idx = next_inst;
            next_inst += 1;
            sections.push(DecodedSection::Aliases(vec![Alias::InstanceExport {
                sort: Sort::Func,
                instance: imp_inst_idx,
                name: "op".into(),
            }]));
            let imp_fn_idx = next_func;
            next_func += 1;
            sections.push(DecodedSection::Canonicals(vec![CanonFunc::Lower {
                func: imp_fn_idx,
                options: Vec::new(),
            }]));
            sections.push(DecodedSection::CoreInstances(vec![
                CoreInstanceExpr::FromExports(vec![("g".into(), CoreSort::Func, 0)]),
            ]));
            core_args.push(("env".into(), 0));
        }

        let core_mod = minimal_core_module(import_iface.is_some(), add_const);
        sections.push(DecodedSection::CoreModule(core_mod));
        sections.push(DecodedSection::CoreInstances(vec![
            CoreInstanceExpr::Instantiate {
                module: 0,
                args: core_args,
            },
        ]));
        let core_inst_idx = u32::from(import_iface.is_some());
        sections.push(DecodedSection::Aliases(vec![Alias::CoreInstanceExport {
            sort: CoreSort::Func,
            instance: core_inst_idx,
            name: "f".into(),
        }]));
        let lifted_core_func = u32::from(import_iface.is_some());
        sections.push(DecodedSection::Canonicals(vec![CanonFunc::Lift {
            core_func: lifted_core_func,
            options: Vec::new(),
            func_type: fty_idx,
        }]));
        let lifted_fn_idx = next_func;
        let _ = next_type;
        sections.push(DecodedSection::Instances(vec![InstanceExpr::FromExports(
            vec![(ExternName::plain("op"), Sort::Func, lifted_fn_idx)],
        )]));
        let export_inst_idx = next_inst;
        sections.push(DecodedSection::Exports(vec![Export {
            name: ExternName::interface(export_iface),
            sort: Sort::Instance,
            index: export_inst_idx,
            desc: None,
        }]));

        let bytes = encode_component(&DecodedComponent { sections });
        decode_and_validate(&bytes, &ComponentLimits::default()).expect("valid fixture component");
        bytes
    }

    #[test]
    fn encoder_roundtrip_and_three_stage_chain_composition() {
        let backend = make_iface_component(None, "demo:pipe/step@0.1.2", 10);
        let middle = make_iface_component(Some("demo:pipe/step@0.1.0"), "demo:pipe/step@0.1.1", 5);
        let frontend = make_iface_component(Some("demo:pipe/step@0.1.0"), "demo:pipe/api@0.1.0", 2);

        // Verify exact encode/decode round-trip.
        let decoded = decode_component(&frontend, &ComponentLimits::default()).unwrap();
        let reencoded = encode_component(&decoded);
        assert_eq!(
            decode_component(&reencoded, &ComponentLimits::default()).unwrap(),
            decoded
        );

        let mut composer = ComponentComposer::new();
        composer
            .add_component("frontend", frontend)
            .unwrap()
            .add_component("middle", middle)
            .unwrap()
            .add_component("backend", backend)
            .unwrap()
            .chain_interface("demo:pipe/step@0.1.0", &["frontend", "middle", "backend"])
            .unwrap();

        let plan = composer.compose_plan().unwrap();
        assert_eq!(
            plan.ordered_components,
            vec!["backend", "middle", "frontend"]
        );

        let composed_decoded =
            decode_and_validate(&plan.bytes, &ComponentLimits::default()).unwrap();
        let top_imports: Vec<_> = composed_decoded
            .sections
            .iter()
            .filter_map(|s| match s {
                DecodedSection::Imports(i) => Some(i),
                _ => None,
            })
            .flatten()
            .collect();
        assert!(top_imports.is_empty(), "all internal imports were wired");

        let top_exports: Vec<&str> = composed_decoded
            .sections
            .iter()
            .filter_map(|s| match s {
                DecodedSection::Exports(e) => Some(e),
                _ => None,
            })
            .flatten()
            .map(|e| e.name.name.as_str())
            .collect();
        assert_eq!(top_exports, vec!["demo:pipe/api@0.1.0"]);
    }

    #[test]
    fn composer_deduplicates_diamond_host_imports_and_rejects_cycles() {
        let backend = make_iface_component(Some("demo:host/base@0.1.0"), "demo:mid/svc@0.1.0", 3);
        let frontend = make_iface_component(Some("demo:host/base@0.1.0"), "demo:app/out@0.1.0", 4);
        // Plug backend into a third component that ALSO imports `demo:host/base@0.1.0` AND `demo:mid/svc@0.1.0`.
        let mut diamond_sections = decode_component(&frontend, &ComponentLimits::default())
            .unwrap()
            .sections;
        // Just compose a cycle test first and a shared-import test via standalone imports.
        let mut cyc = ComponentComposer::new();
        let a = make_iface_component(Some("demo:cyc/b@0.1.0"), "demo:cyc/a@0.1.0", 1);
        let b = make_iface_component(Some("demo:cyc/a@0.1.0"), "demo:cyc/b@0.1.0", 1);
        cyc.add_component("a", a).unwrap();
        cyc.add_component("b", b).unwrap();
        cyc.wire("a", "demo:cyc/b@0.1.0", "b", "demo:cyc/b@0.1.0")
            .unwrap();
        cyc.wire("b", "demo:cyc/a@0.1.0", "a", "demo:cyc/a@0.1.0")
            .unwrap();
        let err = cyc.compose_bytes().unwrap_err();
        assert!(
            err.message.contains("dependency cycle"),
            "expected cycle error, got: {err}"
        );

        // Build a consumer importing BOTH `demo:host/base@0.1.0` AND `demo:mid/svc@0.1.0`.
        let _ = diamond_sections.drain(..);
        let fty = RawComponentType::Func(RawFuncType {
            params: vec![("x".into(), RawValType::Primitive(PrimitiveType::U32))],
            result: Some(RawValType::Primitive(PrimitiveType::U32)),
            named_results: Vec::new(),
            is_async: false,
        });
        let inst_ty = RawComponentType::Instance(vec![
            crate::types::InstanceTypeDecl::Type(fty.clone()),
            crate::types::InstanceTypeDecl::Export {
                name: ExternName::plain("op"),
                desc: ExternDesc::Func(0),
            },
        ]);
        let consumer_bytes = encode_component(&DecodedComponent {
            sections: vec![
                DecodedSection::Types(vec![fty, inst_ty]),
                DecodedSection::Imports(vec![
                    Import {
                        name: ExternName::interface("demo:host/base@0.1.0"),
                        desc: ExternDesc::Instance(1),
                    },
                    Import {
                        name: ExternName::interface("demo:mid/svc@0.1.0"),
                        desc: ExternDesc::Instance(1),
                    },
                ]),
                DecodedSection::Exports(vec![Export {
                    name: ExternName::interface("demo:app/out@0.1.0"),
                    sort: Sort::Instance,
                    index: 1,
                    desc: None,
                }]),
            ],
        });

        let composed = compose_plug(&consumer_bytes, &[&backend]).unwrap();
        let decoded = decode_and_validate(&composed, &ComponentLimits::default()).unwrap();
        let hoisted_imports: Vec<&str> = decoded
            .sections
            .iter()
            .filter_map(|s| match s {
                DecodedSection::Imports(imps) => Some(imps),
                _ => None,
            })
            .flatten()
            .map(|imp| imp.name.name.as_str())
            .collect();
        assert_eq!(hoisted_imports, vec!["demo:host/base@0.1.0"]);
    }
}
