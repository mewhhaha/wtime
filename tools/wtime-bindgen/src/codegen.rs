//! Deterministic WIT-to-Rust source code generator targeting `wtime-component-host`.

use std::collections::{BTreeMap, BTreeSet};
use std::fmt::Write as _;

use wtime_component::canon;
use wtime_component::types::{
    ComponentFuncType, ComponentType, InstanceType, ResourceTypeId, ValType, VariantCase,
};
use wtime_component::wit::WitDocument;

use crate::ident::{
    strip_raw_prefix, to_module_ident, to_screaming_snake_ident, to_snake_ident,
    to_upper_camel_ident, wit_func_to_rust_method,
};
use crate::{BindgenError, BindgenOptions};

/// Origin metadata for a named Rust type emitted in the generated crate/module.
#[derive(Clone, Debug)]
struct TypeOrigin {
    /// Module name if emitted inside `pub mod <module>`, or `None` if emitted at the root.
    module: Option<String>,
    /// Rust `UpperCamelCase` type name.
    rust_name: String,
    /// Deterministic document-local resource ID (`1..`) for resources, or `0` for value types.
    deterministic_resource_id: u32,
}

type WorldEntry<'a> = (
    &'a str,
    &'a BTreeMap<String, ComponentType>,
    &'a BTreeMap<String, ComponentType>,
);

/// Global registry resolving structural [`ValType`]s and nominal [`ResourceTypeId`]s back to
/// their canonical generated Rust type paths.
#[derive(Default)]
struct TypeRegistry {
    resources: BTreeMap<ResourceTypeId, TypeOrigin>,
    /// Canonical primary definition for each nominal structural type (`Record`/`Variant`/`Enum`/`Flags`).
    named_vals: Vec<(ValType, TypeOrigin)>,
    /// Synthesized root definitions for any anonymous inline compound types not named in WIT.
    anon_vals: Vec<(ValType, String)>,
    /// Tracks whether async handle wrappers (`FutureHandle`, `StreamHandle`, `ErrorContextHandle`)
    /// are needed anywhere in the document.
    needs_future_handle: bool,
    needs_stream_handle: bool,
    needs_error_context_handle: bool,
}

impl TypeRegistry {
    fn lookup_val(&self, vt: &ValType) -> Option<&TypeOrigin> {
        self.named_vals
            .iter()
            .find(|(candidate, _)| candidate == vt)
            .map(|(_, origin)| origin)
    }

    fn lookup_anon(&self, vt: &ValType) -> Option<&str> {
        self.anon_vals
            .iter()
            .find(|(candidate, _)| candidate == vt)
            .map(|(_, name)| name.as_str())
    }

    fn register_resource(&mut self, id: ResourceTypeId, mut origin: TypeOrigin) {
        if !self.resources.contains_key(&id) {
            let det_id = (self.resources.len() as u32) + 1;
            origin.deterministic_resource_id = det_id;
            self.resources.insert(id, origin);
        }
    }

    fn deterministic_resource_id(&self, id: ResourceTypeId) -> u32 {
        self.resources
            .get(&id)
            .map_or(id.0, |origin| origin.deterministic_resource_id)
    }

    fn register_val(&mut self, vt: ValType, origin: TypeOrigin) {
        if !matches!(
            vt,
            ValType::Record(_) | ValType::Variant(_) | ValType::Enum(_) | ValType::Flags(_)
        ) {
            return;
        }
        if self.lookup_val(&vt).is_none() {
            self.named_vals.push((vt, origin));
        }
    }

    fn scan_async_handles_in_val(&mut self, vt: &ValType) {
        match vt {
            ValType::Future(inner) => {
                self.needs_future_handle = true;
                if let Some(t) = inner {
                    self.scan_async_handles_in_val(t);
                }
            }
            ValType::Stream(inner) => {
                self.needs_stream_handle = true;
                if let Some(t) = inner {
                    self.scan_async_handles_in_val(t);
                }
            }
            ValType::ErrorContext => {
                self.needs_error_context_handle = true;
            }
            ValType::List(inner) | ValType::Option(inner) => self.scan_async_handles_in_val(inner),
            ValType::Result { ok, err } => {
                if let Some(t) = ok {
                    self.scan_async_handles_in_val(t);
                }
                if let Some(t) = err {
                    self.scan_async_handles_in_val(t);
                }
            }
            ValType::Record(fields) => {
                for (_, t) in fields {
                    self.scan_async_handles_in_val(t);
                }
            }
            ValType::Tuple(elems) => {
                for t in elems {
                    self.scan_async_handles_in_val(t);
                }
            }
            ValType::Variant(cases) => {
                for c in cases {
                    if let Some(t) = &c.ty {
                        self.scan_async_handles_in_val(t);
                    }
                }
            }
            _ => {}
        }
    }

    fn scan_async_handles_in_func(&mut self, f: &ComponentFuncType) {
        for (_, t) in &f.params {
            self.scan_async_handles_in_val(t);
        }
        if let Some(r) = &f.result {
            self.scan_async_handles_in_val(r);
        }
    }

    fn scan_async_handles_in_iface(&mut self, iface: &InstanceType) {
        for ty in iface.types.values() {
            if let ComponentType::Val(vt) = ty {
                self.scan_async_handles_in_val(vt);
            }
        }
        for f in iface.funcs.values() {
            self.scan_async_handles_in_func(f);
        }
        for sub in iface.instances.values() {
            self.scan_async_handles_in_iface(sub);
        }
    }

    fn ensure_anon_compounds_in_val(&mut self, vt: &ValType) {
        match vt {
            ValType::Record(fields) => {
                for (_, t) in fields {
                    self.ensure_anon_compounds_in_val(t);
                }
                if self.lookup_val(vt).is_none() && self.lookup_anon(vt).is_none() {
                    let idx = self.anon_vals.len() + 1;
                    self.anon_vals
                        .push((vt.clone(), format!("AnonRecord{idx}")));
                }
            }
            ValType::Variant(cases) => {
                for c in cases {
                    if let Some(t) = &c.ty {
                        self.ensure_anon_compounds_in_val(t);
                    }
                }
                if self.lookup_val(vt).is_none() && self.lookup_anon(vt).is_none() {
                    let idx = self.anon_vals.len() + 1;
                    self.anon_vals
                        .push((vt.clone(), format!("AnonVariant{idx}")));
                }
            }
            ValType::Enum(_) => {
                if self.lookup_val(vt).is_none() && self.lookup_anon(vt).is_none() {
                    let idx = self.anon_vals.len() + 1;
                    self.anon_vals.push((vt.clone(), format!("AnonEnum{idx}")));
                }
            }
            ValType::Flags(_) => {
                if self.lookup_val(vt).is_none() && self.lookup_anon(vt).is_none() {
                    let idx = self.anon_vals.len() + 1;
                    self.anon_vals.push((vt.clone(), format!("AnonFlags{idx}")));
                }
            }
            ValType::List(inner) | ValType::Option(inner) => {
                self.ensure_anon_compounds_in_val(inner);
            }
            ValType::Result { ok, err } => {
                if let Some(t) = ok {
                    self.ensure_anon_compounds_in_val(t);
                }
                if let Some(t) = err {
                    self.ensure_anon_compounds_in_val(t);
                }
            }
            ValType::Tuple(elems) => {
                for t in elems {
                    self.ensure_anon_compounds_in_val(t);
                }
            }
            ValType::Future(inner) | ValType::Stream(inner) => {
                if let Some(t) = inner {
                    self.ensure_anon_compounds_in_val(t);
                }
            }
            _ => {}
        }
    }

    fn ensure_anon_compounds_in_func(&mut self, f: &ComponentFuncType) {
        for (_, t) in &f.params {
            self.ensure_anon_compounds_in_val(t);
        }
        if let Some(r) = &f.result {
            self.ensure_anon_compounds_in_val(r);
        }
    }

    fn ensure_anon_compounds_in_iface(&mut self, iface: &InstanceType) {
        for ty in iface.types.values() {
            if let ComponentType::Val(vt) = ty {
                self.ensure_anon_compounds_in_val(vt);
            }
        }
        for f in iface.funcs.values() {
            self.ensure_anon_compounds_in_func(f);
        }
    }

    fn path_for_origin(&self, origin: &TypeOrigin, current_mod: Option<&str>) -> String {
        match (&origin.module, current_mod) {
            (None, None) => origin.rust_name.clone(),
            (None, Some(_)) => format!("super::{}", origin.rust_name),
            (Some(m), None) => format!("{m}::{}", origin.rust_name),
            (Some(m), Some(cur)) if m == cur => origin.rust_name.clone(),
            (Some(m), Some(_)) => format!("super::{m}::{}", origin.rust_name),
        }
    }

    fn path_for_root_item(&self, name: &str, current_mod: Option<&str>) -> String {
        match current_mod {
            None => name.to_owned(),
            Some(_) => format!("super::{name}"),
        }
    }
}

/// Generates complete Rust host bindings source code from a parsed [`WitDocument`].
pub fn emit_bindings(doc: &WitDocument, opts: &BindgenOptions) -> Result<String, BindgenError> {
    if opts.module_prefix.trim().is_empty() {
        return Err(BindgenError::InvalidOption(
            "module_prefix must not be empty".to_owned(),
        ));
    }

    // Select worlds to generate.
    let selected_worlds: Vec<WorldEntry<'_>> = if let Some(wanted) = &opts.world {
        let Some(ComponentType::Component { imports, exports }) = doc.worlds.get(wanted) else {
            return Err(BindgenError::UnknownWorld {
                requested: wanted.clone(),
                available: doc.worlds.keys().cloned().collect(),
            });
        };
        vec![(wanted.as_str(), imports, exports)]
    } else {
        doc.worlds
            .iter()
            .filter_map(|(name, ct)| match ct {
                ComponentType::Component { imports, exports } => {
                    Some((name.as_str(), imports, exports))
                }
                _ => None,
            })
            .collect()
    };

    // Collect all interfaces to emit as modules (top-level interfaces + any inline world interfaces).
    let mut iface_modules: BTreeMap<String, (String, InstanceType, bool)> = BTreeMap::new();
    // Key: rust module name -> (wit_link_name, InstanceType, is_imported_by_world)

    let mut world_imported_ifaces: BTreeSet<String> = BTreeSet::new();
    for &(_, imports, _) in &selected_worlds {
        for (imp_name, imp_ct) in imports {
            if matches!(imp_ct, ComponentType::Instance(_)) {
                world_imported_ifaces.insert(imp_name.clone());
                let local = to_module_ident(imp_name);
                world_imported_ifaces.insert(local);
            }
        }
    }

    for (local_name, iface) in &doc.interfaces {
        let mod_name = to_module_ident(local_name);
        let link_name = match &doc.package {
            Some(pkg) => pkg.interface_id(local_name),
            None => local_name.clone(),
        };
        let is_imp = world_imported_ifaces.contains(&link_name)
            || world_imported_ifaces.contains(local_name)
            || world_imported_ifaces.contains(&mod_name);
        iface_modules.insert(mod_name, (link_name, iface.clone(), is_imp));
    }

    // Also include inline world import/export interfaces not declared at top-level.
    for &(world_name, imports, exports) in &selected_worlds {
        for (imp_name, imp_ct) in imports {
            if let ComponentType::Instance(iface) = imp_ct {
                let candidate_mod = to_module_ident(imp_name);
                if let Some(existing) = iface_modules.get_mut(&candidate_mod) {
                    existing.2 = true;
                    // Prefer the exact import key used in the world when registering on linker.
                    existing.0 = imp_name.clone();
                } else {
                    let mod_name = if iface_modules.contains_key(&candidate_mod) {
                        to_snake_ident(&format!("{world_name}-{imp_name}"))
                    } else {
                        candidate_mod
                    };
                    iface_modules.insert(mod_name, (imp_name.clone(), iface.clone(), true));
                }
            }
        }
        for (exp_name, exp_ct) in exports {
            if let ComponentType::Instance(iface) = exp_ct {
                let candidate_mod = to_module_ident(exp_name);
                iface_modules
                    .entry(candidate_mod)
                    .or_insert_with(|| (exp_name.clone(), iface.clone(), false));
            }
        }
    }

    // Build global type registry deterministically.
    let mut reg = TypeRegistry::default();

    // First register types owned by interfaces, preferring type-definition interfaces (fewer
    // functions) as primary owners so `use types.{foo}` interfaces re-export from `types`.
    let mut iface_owner_order: Vec<(&String, &InstanceType)> = iface_modules
        .iter()
        .map(|(mod_name, (_, iface, _))| (mod_name, iface))
        .collect();
    iface_owner_order.sort_by(|(name_a, iface_a), (name_b, iface_b)| {
        iface_a
            .funcs
            .len()
            .cmp(&iface_b.funcs.len())
            .then_with(|| name_a.cmp(name_b))
    });
    for (mod_name, iface) in iface_owner_order {
        for (wit_name, ct) in &iface.types {
            let rust_name = to_upper_camel_ident(wit_name);
            let origin = TypeOrigin {
                module: Some(mod_name.clone()),
                rust_name,
                deterministic_resource_id: 0,
            };
            match ct {
                ComponentType::Resource(id) => reg.register_resource(*id, origin),
                ComponentType::Val(vt) => reg.register_val(vt.clone(), origin),
                _ => {}
            }
        }
        reg.scan_async_handles_in_iface(iface);
    }

    // Next register world-level types at root scope.
    let mut root_world_types: BTreeMap<String, ComponentType> = BTreeMap::new();
    for &(world_name, imports, exports) in &selected_worlds {
        if let Some(wtypes) = doc.world_types.get(world_name) {
            for (wit_name, ct) in wtypes {
                let rust_name = to_upper_camel_ident(wit_name);
                let origin = TypeOrigin {
                    module: None,
                    rust_name,
                    deterministic_resource_id: 0,
                };
                match ct {
                    ComponentType::Resource(id) => reg.register_resource(*id, origin),
                    ComponentType::Val(vt) => {
                        reg.scan_async_handles_in_val(vt);
                        reg.register_val(vt.clone(), origin);
                    }
                    _ => {}
                }
                root_world_types
                    .entry(wit_name.clone())
                    .or_insert_with(|| ct.clone());
            }
        }
        for ct in imports.values().chain(exports.values()) {
            match ct {
                ComponentType::Func(f) => reg.scan_async_handles_in_func(f),
                ComponentType::Instance(i) => reg.scan_async_handles_in_iface(i),
                ComponentType::Val(vt) => reg.scan_async_handles_in_val(vt),
                _ => {}
            }
        }
    }

    // Synthesize any unnamed compound types referenced in function signatures.
    for (_, iface, _) in iface_modules.values() {
        reg.ensure_anon_compounds_in_iface(iface);
    }
    for &(_, imports, exports) in &selected_worlds {
        for ct in imports.values().chain(exports.values()) {
            match ct {
                ComponentType::Func(f) => reg.ensure_anon_compounds_in_func(f),
                ComponentType::Instance(i) => reg.ensure_anon_compounds_in_iface(i),
                ComponentType::Val(vt) => reg.ensure_anon_compounds_in_val(vt),
                _ => {}
            }
        }
    }

    let mut out = String::with_capacity(8192);
    let prefix = opts.module_prefix.trim();

    writeln!(
        out,
        "// @generated by wtime-bindgen v{}",
        env!("CARGO_PKG_VERSION")
    )
    .unwrap();
    if let Some(pkg) = &doc.package {
        writeln!(out, "// WIT package: {}", pkg.display_name()).unwrap();
    }
    writeln!(out, "// Do not edit by hand.").unwrap();
    writeln!(out).unwrap();

    // Emit Component Model Async handle wrappers if used.
    emit_async_handle_wrappers(&mut out, &reg, prefix);

    // Emit any synthesized anonymous compound types at root.
    let anon_snapshot = reg.anon_vals.clone();
    for (vt, rust_name) in &anon_snapshot {
        emit_named_val_type(&mut out, rust_name, rust_name, vt, None, &reg, opts, "");
    }

    // Emit root world-scoped types that are owned at root (not already owned by an interface).
    for (wit_name, ct) in &root_world_types {
        let rust_name = to_upper_camel_ident(wit_name);
        match ct {
            ComponentType::Resource(id) => {
                if let Some(origin) = reg.resources.get(id) {
                    if origin.module.is_none() && origin.rust_name == rust_name {
                        emit_resource_wrapper(
                            &mut out,
                            &rust_name,
                            wit_name,
                            origin.deterministic_resource_id,
                            prefix,
                            "",
                        );
                    } else if let Some(m) = &origin.module {
                        if origin.rust_name == rust_name {
                            writeln!(out, "pub use {m}::{};", origin.rust_name).unwrap();
                        } else {
                            writeln!(out, "pub type {rust_name} = {m}::{};", origin.rust_name)
                                .unwrap();
                        }
                        writeln!(out).unwrap();
                    }
                }
            }
            ComponentType::Val(vt) => {
                emit_type_decl(&mut out, wit_name, &rust_name, vt, None, &reg, opts, "");
            }
            _ => {}
        }
    }

    // Emit each interface module.
    for (mod_name, (link_name, iface, _is_imported)) in &iface_modules {
        emit_interface_module(&mut out, mod_name, link_name, iface, &reg, opts);
    }

    // Emit world wrapper structs and world-level host import traits.
    for &(world_name, imports, exports) in &selected_worlds {
        emit_world_bindings(&mut out, world_name, imports, exports, &reg, opts);
    }

    Ok(out)
}

fn emit_async_handle_wrappers(out: &mut String, reg: &TypeRegistry, prefix: &str) {
    if reg.needs_future_handle {
        writeln!(
            out,
            "/// Typed handle wrapper for Component Model Async `future<T>`."
        )
        .unwrap();
        writeln!(out, "#[derive(Debug, PartialEq, Eq, Hash)]").unwrap();
        writeln!(
            out,
            "pub struct FutureHandle<T = ()>(pub u32, core::marker::PhantomData<fn() -> T>);"
        )
        .unwrap();
        writeln!(out, "impl<T> Clone for FutureHandle<T> {{").unwrap();
        writeln!(out, "    fn clone(&self) -> Self {{ *self }}").unwrap();
        writeln!(out, "}}").unwrap();
        writeln!(out, "impl<T> Copy for FutureHandle<T> {{}}").unwrap();
        writeln!(out, "impl<T> FutureHandle<T> {{").unwrap();
        writeln!(
            out,
            "    /// Wraps a raw Component Model Async future handle ID."
        )
        .unwrap();
        writeln!(out, "    pub const fn new(handle: u32) -> Self {{").unwrap();
        writeln!(out, "        Self(handle, core::marker::PhantomData)").unwrap();
        writeln!(out, "    }}").unwrap();
        writeln!(out, "    /// Returns the raw numeric future handle ID.").unwrap();
        writeln!(out, "    pub const fn raw(self) -> u32 {{ self.0 }}").unwrap();
        writeln!(out, "}}").unwrap();
        writeln!(
            out,
            "impl<T> TryFrom<{prefix}::ComponentVal> for FutureHandle<T> {{"
        )
        .unwrap();
        writeln!(out, "    type Error = {prefix}::ComponentError;").unwrap();
        writeln!(
            out,
            "    fn try_from(val: {prefix}::ComponentVal) -> core::result::Result<Self, Self::Error> {{"
        )
        .unwrap();
        writeln!(out, "        match val {{").unwrap();
        writeln!(
            out,
            "            {prefix}::ComponentVal::Future(h) => Ok(Self::new(h)),"
        )
        .unwrap();
        writeln!(
            out,
            "            _ => Err({prefix}::ComponentError::canon(\"expected ComponentVal::Future\")),"
        )
        .unwrap();
        writeln!(out, "        }}").unwrap();
        writeln!(out, "    }}").unwrap();
        writeln!(out, "}}").unwrap();
        writeln!(
            out,
            "impl<T> From<FutureHandle<T>> for {prefix}::ComponentVal {{"
        )
        .unwrap();
        writeln!(out, "    fn from(h: FutureHandle<T>) -> Self {{").unwrap();
        writeln!(out, "        {prefix}::ComponentVal::Future(h.0)").unwrap();
        writeln!(out, "    }}").unwrap();
        writeln!(out, "}}").unwrap();
        writeln!(out).unwrap();
    }

    if reg.needs_stream_handle {
        writeln!(
            out,
            "/// Typed handle wrapper for Component Model Async `stream<T>`."
        )
        .unwrap();
        writeln!(out, "#[derive(Debug, PartialEq, Eq, Hash)]").unwrap();
        writeln!(
            out,
            "pub struct StreamHandle<T = ()>(pub u32, core::marker::PhantomData<fn() -> T>);"
        )
        .unwrap();
        writeln!(out, "impl<T> Clone for StreamHandle<T> {{").unwrap();
        writeln!(out, "    fn clone(&self) -> Self {{ *self }}").unwrap();
        writeln!(out, "}}").unwrap();
        writeln!(out, "impl<T> Copy for StreamHandle<T> {{}}").unwrap();
        writeln!(out, "impl<T> StreamHandle<T> {{").unwrap();
        writeln!(
            out,
            "    /// Wraps a raw Component Model Async stream handle ID."
        )
        .unwrap();
        writeln!(out, "    pub const fn new(handle: u32) -> Self {{").unwrap();
        writeln!(out, "        Self(handle, core::marker::PhantomData)").unwrap();
        writeln!(out, "    }}").unwrap();
        writeln!(out, "    /// Returns the raw numeric stream handle ID.").unwrap();
        writeln!(out, "    pub const fn raw(self) -> u32 {{ self.0 }}").unwrap();
        writeln!(out, "}}").unwrap();
        writeln!(
            out,
            "impl<T> TryFrom<{prefix}::ComponentVal> for StreamHandle<T> {{"
        )
        .unwrap();
        writeln!(out, "    type Error = {prefix}::ComponentError;").unwrap();
        writeln!(
            out,
            "    fn try_from(val: {prefix}::ComponentVal) -> core::result::Result<Self, Self::Error> {{"
        )
        .unwrap();
        writeln!(out, "        match val {{").unwrap();
        writeln!(
            out,
            "            {prefix}::ComponentVal::Stream(h) => Ok(Self::new(h)),"
        )
        .unwrap();
        writeln!(
            out,
            "            _ => Err({prefix}::ComponentError::canon(\"expected ComponentVal::Stream\")),"
        )
        .unwrap();
        writeln!(out, "        }}").unwrap();
        writeln!(out, "    }}").unwrap();
        writeln!(out, "}}").unwrap();
        writeln!(
            out,
            "impl<T> From<StreamHandle<T>> for {prefix}::ComponentVal {{"
        )
        .unwrap();
        writeln!(out, "    fn from(h: StreamHandle<T>) -> Self {{").unwrap();
        writeln!(out, "        {prefix}::ComponentVal::Stream(h.0)").unwrap();
        writeln!(out, "    }}").unwrap();
        writeln!(out, "}}").unwrap();
        writeln!(out).unwrap();
    }

    if reg.needs_error_context_handle {
        writeln!(
            out,
            "/// Typed handle wrapper for Component Model Async `error-context`."
        )
        .unwrap();
        writeln!(out, "#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]").unwrap();
        writeln!(out, "pub struct ErrorContextHandle(pub u32);").unwrap();
        writeln!(out, "impl ErrorContextHandle {{").unwrap();
        writeln!(out, "    /// Wraps a raw `error-context` handle ID.").unwrap();
        writeln!(
            out,
            "    pub const fn new(handle: u32) -> Self {{ Self(handle) }}"
        )
        .unwrap();
        writeln!(
            out,
            "    /// Returns the raw numeric `error-context` handle ID."
        )
        .unwrap();
        writeln!(out, "    pub const fn raw(self) -> u32 {{ self.0 }}").unwrap();
        writeln!(out, "}}").unwrap();
        writeln!(
            out,
            "impl TryFrom<{prefix}::ComponentVal> for ErrorContextHandle {{"
        )
        .unwrap();
        writeln!(out, "    type Error = {prefix}::ComponentError;").unwrap();
        writeln!(
            out,
            "    fn try_from(val: {prefix}::ComponentVal) -> core::result::Result<Self, Self::Error> {{"
        )
        .unwrap();
        writeln!(out, "        match val {{").unwrap();
        writeln!(
            out,
            "            {prefix}::ComponentVal::ErrorContext(h) => Ok(Self(h)),"
        )
        .unwrap();
        writeln!(
            out,
            "            _ => Err({prefix}::ComponentError::canon(\"expected ComponentVal::ErrorContext\")),"
        )
        .unwrap();
        writeln!(out, "        }}").unwrap();
        writeln!(out, "    }}").unwrap();
        writeln!(out, "}}").unwrap();
        writeln!(
            out,
            "impl From<ErrorContextHandle> for {prefix}::ComponentVal {{"
        )
        .unwrap();
        writeln!(out, "    fn from(h: ErrorContextHandle) -> Self {{").unwrap();
        writeln!(out, "        {prefix}::ComponentVal::ErrorContext(h.0)").unwrap();
        writeln!(out, "    }}").unwrap();
        writeln!(out, "}}").unwrap();
        writeln!(out).unwrap();
    }
}

fn emit_interface_module(
    out: &mut String,
    mod_name: &str,
    link_name: &str,
    iface: &InstanceType,
    reg: &TypeRegistry,
    opts: &BindgenOptions,
) {
    let prefix = opts.module_prefix.trim();
    writeln!(
        out,
        "/// Generated bindings for WIT interface `{link_name}`."
    )
    .unwrap();
    writeln!(
        out,
        "#[allow(dead_code, unused_imports, unused_variables, clippy::all)]"
    )
    .unwrap();
    writeln!(out, "pub mod {mod_name} {{").unwrap();
    writeln!(
        out,
        "    /// Canonical WIT interface identifier used during component linking."
    )
    .unwrap();
    writeln!(out, "    pub const INTERFACE_NAME: &str = {link_name:?};").unwrap();
    writeln!(out).unwrap();

    // Emit types declared in this interface.
    for (wit_name, ct) in &iface.types {
        let rust_name = to_upper_camel_ident(wit_name);
        match ct {
            ComponentType::Resource(id) => {
                if let Some(origin) = reg.resources.get(id) {
                    if origin.module.as_deref() == Some(mod_name) && origin.rust_name == rust_name {
                        emit_resource_wrapper(
                            out,
                            &rust_name,
                            wit_name,
                            origin.deterministic_resource_id,
                            prefix,
                            "    ",
                        );
                    } else {
                        let target = reg.path_for_origin(origin, Some(mod_name));
                        if origin.rust_name == rust_name {
                            writeln!(out, "    pub use {target};").unwrap();
                        } else {
                            writeln!(out, "    pub type {rust_name} = {target};").unwrap();
                        }
                        writeln!(out).unwrap();
                    }
                } else {
                    emit_resource_wrapper(
                        out,
                        &rust_name,
                        wit_name,
                        reg.deterministic_resource_id(*id),
                        prefix,
                        "    ",
                    );
                }
            }
            ComponentType::Val(vt) => {
                emit_type_decl(
                    out,
                    wit_name,
                    &rust_name,
                    vt,
                    Some(mod_name),
                    reg,
                    opts,
                    "    ",
                );
            }
            _ => {}
        }
    }

    // Emit Host trait and add_to_linker if the interface has any functions.
    if !iface.funcs.is_empty() {
        let has_async = opts.async_imports || iface.funcs.values().any(|f| f.is_async);
        emit_host_trait_and_linker(
            out,
            "Host",
            "add_to_linker",
            Some(link_name),
            &iface.funcs,
            Some(mod_name),
            reg,
            prefix,
            "    ",
        );
        if has_async {
            emit_async_host_trait_and_linker(
                out,
                "AsyncHost",
                "add_to_linker_async",
                Some(link_name),
                &iface.funcs,
                Some(mod_name),
                reg,
                prefix,
                "    ",
            );
        }
    }

    writeln!(out, "}}").unwrap();
    writeln!(out).unwrap();
}

#[allow(clippy::too_many_arguments)]
fn emit_type_decl(
    out: &mut String,
    wit_name: &str,
    rust_name: &str,
    vt: &ValType,
    current_mod: Option<&str>,
    reg: &TypeRegistry,
    opts: &BindgenOptions,
    indent: &str,
) {
    match vt {
        ValType::Record(_) | ValType::Variant(_) | ValType::Enum(_) | ValType::Flags(_) => {
            if let Some(origin) = reg.lookup_val(vt) {
                if origin.module.as_deref() == current_mod && origin.rust_name == rust_name {
                    emit_named_val_type(
                        out,
                        wit_name,
                        rust_name,
                        vt,
                        current_mod,
                        reg,
                        opts,
                        indent,
                    );
                } else {
                    let target = reg.path_for_origin(origin, current_mod);
                    if origin.rust_name == rust_name && origin.module.as_deref() != current_mod {
                        writeln!(out, "{indent}pub use {target};").unwrap();
                    } else {
                        writeln!(out, "{indent}pub type {rust_name} = {target};").unwrap();
                    }
                    writeln!(out).unwrap();
                }
            } else {
                emit_named_val_type(out, wit_name, rust_name, vt, current_mod, reg, opts, indent);
            }
        }
        other => {
            let rhs = rust_type_for_val(other, current_mod, reg);
            writeln!(out, "{indent}/// Type alias for WIT `{wit_name}`.").unwrap();
            writeln!(out, "{indent}pub type {rust_name} = {rhs};").unwrap();
            writeln!(out).unwrap();
        }
    }
}

fn emit_resource_wrapper(
    out: &mut String,
    rust_name: &str,
    wit_name: &str,
    raw_id: u32,
    prefix: &str,
    indent: &str,
) {
    writeln!(
        out,
        "{indent}/// Typed resource handle wrapper for WIT resource `{wit_name}`."
    )
    .unwrap();
    writeln!(
        out,
        "{indent}#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]"
    )
    .unwrap();
    writeln!(out, "{indent}pub struct {rust_name}(pub u32);").unwrap();
    writeln!(out, "{indent}impl {rust_name} {{").unwrap();
    writeln!(
        out,
        "{indent}    /// Nominal resource type ID assigned during WIT parsing."
    )
    .unwrap();
    writeln!(
        out,
        "{indent}    pub const TYPE_ID: {prefix}::ResourceTypeId = {prefix}::ResourceTypeId({raw_id});"
    )
    .unwrap();
    writeln!(out, "{indent}    /// Wraps a raw resource table handle ID.").unwrap();
    writeln!(
        out,
        "{indent}    pub const fn new(handle: u32) -> Self {{ Self(handle) }}"
    )
    .unwrap();
    writeln!(
        out,
        "{indent}    /// Returns the raw resource table handle ID."
    )
    .unwrap();
    writeln!(
        out,
        "{indent}    pub const fn raw(self) -> u32 {{ self.0 }}"
    )
    .unwrap();
    writeln!(
        out,
        "{indent}    /// Converts this handle into an owned [`{prefix}::ComponentVal::Own`]."
    )
    .unwrap();
    writeln!(
        out,
        "{indent}    pub const fn into_own(self) -> {prefix}::ComponentVal {{"
    )
    .unwrap();
    writeln!(
        out,
        "{indent}        {prefix}::ComponentVal::Own({prefix}::ResourceHandle::own(Self::TYPE_ID, self.0, self.0))"
    )
    .unwrap();
    writeln!(out, "{indent}    }}").unwrap();
    writeln!(
        out,
        "{indent}    /// Converts this handle into a borrowed [`{prefix}::ComponentVal::Borrow`]."
    )
    .unwrap();
    writeln!(
        out,
        "{indent}    pub const fn into_borrow(self) -> {prefix}::ComponentVal {{"
    )
    .unwrap();
    writeln!(
        out,
        "{indent}        {prefix}::ComponentVal::Borrow({prefix}::ResourceHandle::borrow(Self::TYPE_ID, self.0, self.0))"
    )
    .unwrap();
    writeln!(out, "{indent}    }}").unwrap();
    writeln!(out, "{indent}}}").unwrap();
    writeln!(
        out,
        "{indent}impl TryFrom<{prefix}::ComponentVal> for {rust_name} {{"
    )
    .unwrap();
    writeln!(out, "{indent}    type Error = {prefix}::ComponentError;").unwrap();
    writeln!(
        out,
        "{indent}    fn try_from(val: {prefix}::ComponentVal) -> core::result::Result<Self, Self::Error> {{"
    )
    .unwrap();
    writeln!(out, "{indent}        match val {{").unwrap();
    writeln!(
        out,
        "{indent}            {prefix}::ComponentVal::Own(h) | {prefix}::ComponentVal::Borrow(h) => Ok(Self(if h.table_id != 0 {{ h.table_id }} else {{ h.rep }})),"
    )
    .unwrap();
    writeln!(
        out,
        "{indent}            _ => Err({prefix}::ComponentError::canon(\"expected resource handle for {wit_name}\")),"
    )
    .unwrap();
    writeln!(out, "{indent}        }}").unwrap();
    writeln!(out, "{indent}    }}").unwrap();
    writeln!(out, "{indent}}}").unwrap();
    writeln!(
        out,
        "{indent}impl From<{rust_name}> for {prefix}::ComponentVal {{"
    )
    .unwrap();
    writeln!(
        out,
        "{indent}    fn from(h: {rust_name}) -> Self {{ h.into_own() }}"
    )
    .unwrap();
    writeln!(out, "{indent}}}").unwrap();
    writeln!(out).unwrap();
}

#[allow(clippy::too_many_arguments)]
fn emit_named_val_type(
    out: &mut String,
    wit_name: &str,
    rust_name: &str,
    vt: &ValType,
    current_mod: Option<&str>,
    reg: &TypeRegistry,
    opts: &BindgenOptions,
    indent: &str,
) {
    let prefix = opts.module_prefix.trim();
    let serde_attr = if opts.derive_serde && is_serde_eligible(vt) {
        ", serde::Serialize, serde::Deserialize"
    } else {
        ""
    };

    match vt {
        ValType::Record(fields) => {
            writeln!(out, "{indent}/// Generated from WIT record `{wit_name}`.").unwrap();
            writeln!(
                out,
                "{indent}#[derive(Clone, Debug, PartialEq{serde_attr})]"
            )
            .unwrap();
            writeln!(out, "{indent}pub struct {rust_name} {{").unwrap();
            let mut field_rust_names = Vec::with_capacity(fields.len());
            for (fname, fty) in fields {
                let rname = to_snake_ident(fname);
                let rty = rust_type_for_val(fty, current_mod, reg);
                writeln!(out, "{indent}    /// Field `{fname}`.").unwrap();
                writeln!(out, "{indent}    pub {rname}: {rty},").unwrap();
                field_rust_names.push(rname);
            }
            writeln!(out, "{indent}}}").unwrap();

            // TryFrom<ComponentVal>
            writeln!(
                out,
                "{indent}impl TryFrom<{prefix}::ComponentVal> for {rust_name} {{"
            )
            .unwrap();
            writeln!(out, "{indent}    type Error = {prefix}::ComponentError;").unwrap();
            writeln!(
                out,
                "{indent}    fn try_from(val: {prefix}::ComponentVal) -> core::result::Result<Self, Self::Error> {{"
            )
            .unwrap();
            writeln!(
                out,
                "{indent}        let {prefix}::ComponentVal::Record(fields) = val else {{"
            )
            .unwrap();
            writeln!(
                out,
                "{indent}            return Err({prefix}::ComponentError::canon(\"expected ComponentVal::Record for {wit_name}\"));"
            )
            .unwrap();
            writeln!(out, "{indent}        }};").unwrap();
            writeln!(out, "{indent}        let mut iter = fields.into_iter();").unwrap();
            for ((fname, fty), rname) in fields.iter().zip(&field_rust_names) {
                writeln!(
                    out,
                    "{indent}        let (_, raw_{raw}) = iter.next().ok_or_else(|| {prefix}::ComponentError::canon(\"missing record field '{fname}'\"))?;",
                    raw = strip_raw_prefix(rname)
                )
                .unwrap();
                let conv = val_to_rust_expr(
                    &format!("raw_{}", strip_raw_prefix(rname)),
                    fty,
                    current_mod,
                    reg,
                    prefix,
                );
                writeln!(out, "{indent}        let {rname} = {conv};").unwrap();
            }
            writeln!(out, "{indent}        Ok(Self {{").unwrap();
            for rname in &field_rust_names {
                writeln!(out, "{indent}            {rname},").unwrap();
            }
            writeln!(out, "{indent}        }})").unwrap();
            writeln!(out, "{indent}    }}").unwrap();
            writeln!(out, "{indent}}}").unwrap();

            // From<Self> for ComponentVal
            writeln!(
                out,
                "{indent}impl From<{rust_name}> for {prefix}::ComponentVal {{"
            )
            .unwrap();
            writeln!(out, "{indent}    fn from(v: {rust_name}) -> Self {{").unwrap();
            writeln!(out, "{indent}        {prefix}::ComponentVal::Record(vec![").unwrap();
            for ((fname, fty), rname) in fields.iter().zip(&field_rust_names) {
                let expr = rust_to_val_expr(&format!("v.{rname}"), fty, reg, prefix);
                writeln!(out, "{indent}            ({fname:?}.to_owned(), {expr}),").unwrap();
            }
            writeln!(out, "{indent}        ])").unwrap();
            writeln!(out, "{indent}    }}").unwrap();
            writeln!(out, "{indent}}}").unwrap();

            // Emit ComponentLower + ComponentLift for eligible flat/structured records!
            if is_record_lower_lift_eligible(fields, reg)
                && let Ok((offsets, total_size, total_align)) =
                    canon::elem_offsets(fields.iter().map(|(_, t)| t))
            {
                let total_flat_len: usize =
                    fields.iter().map(|(_, t)| canon::flat_types(t).len()).sum();
                emit_record_lower_lift_impls(
                    out,
                    rust_name,
                    fields,
                    &field_rust_names,
                    &offsets,
                    total_size,
                    total_align,
                    total_flat_len,
                    current_mod,
                    reg,
                    prefix,
                    indent,
                );
            }
            writeln!(out).unwrap();
        }
        ValType::Enum(cases) => {
            writeln!(out, "{indent}/// Generated from WIT enum `{wit_name}`.").unwrap();
            writeln!(
                out,
                "{indent}#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash{serde_attr})]"
            )
            .unwrap();
            writeln!(out, "{indent}#[repr(u32)]").unwrap();
            writeln!(out, "{indent}pub enum {rust_name} {{").unwrap();
            let mut case_rust_names = Vec::with_capacity(cases.len());
            for (idx, cname) in cases.iter().enumerate() {
                let rname = to_upper_camel_ident(cname);
                writeln!(out, "{indent}    /// Case `{cname}`.").unwrap();
                writeln!(out, "{indent}    {rname} = {idx},").unwrap();
                case_rust_names.push(rname);
            }
            writeln!(out, "{indent}}}").unwrap();

            writeln!(
                out,
                "{indent}impl TryFrom<{prefix}::ComponentVal> for {rust_name} {{"
            )
            .unwrap();
            writeln!(out, "{indent}    type Error = {prefix}::ComponentError;").unwrap();
            writeln!(
                out,
                "{indent}    fn try_from(val: {prefix}::ComponentVal) -> core::result::Result<Self, Self::Error> {{"
            )
            .unwrap();
            writeln!(
                out,
                "{indent}        let {prefix}::ComponentVal::Enum {{ discriminant, .. }} = val else {{"
            )
            .unwrap();
            writeln!(
                out,
                "{indent}            return Err({prefix}::ComponentError::canon(\"expected ComponentVal::Enum for {wit_name}\"));"
            )
            .unwrap();
            writeln!(out, "{indent}        }};").unwrap();
            writeln!(out, "{indent}        match discriminant {{").unwrap();
            for (idx, rname) in case_rust_names.iter().enumerate() {
                writeln!(out, "{indent}            {idx} => Ok(Self::{rname}),").unwrap();
            }
            writeln!(
                out,
                "{indent}            other => Err({prefix}::ComponentError::canon(format!(\"invalid enum discriminant {{other}} for {wit_name}\"))),"
            )
            .unwrap();
            writeln!(out, "{indent}        }}").unwrap();
            writeln!(out, "{indent}    }}").unwrap();
            writeln!(out, "{indent}}}").unwrap();

            writeln!(
                out,
                "{indent}impl From<{rust_name}> for {prefix}::ComponentVal {{"
            )
            .unwrap();
            writeln!(out, "{indent}    fn from(v: {rust_name}) -> Self {{").unwrap();
            writeln!(out, "{indent}        match v {{").unwrap();
            for (idx, (cname, rname)) in cases.iter().zip(&case_rust_names).enumerate() {
                writeln!(
                    out,
                    "{indent}            {rust_name}::{rname} => {prefix}::ComponentVal::enum_val({idx}, {cname:?}),"
                )
                .unwrap();
            }
            writeln!(out, "{indent}        }}").unwrap();
            writeln!(out, "{indent}    }}").unwrap();
            writeln!(out, "{indent}}}").unwrap();
            writeln!(out).unwrap();
        }
        ValType::Variant(cases) => {
            writeln!(out, "{indent}/// Generated from WIT variant `{wit_name}`.").unwrap();
            writeln!(
                out,
                "{indent}#[derive(Clone, Debug, PartialEq{serde_attr})]"
            )
            .unwrap();
            writeln!(out, "{indent}pub enum {rust_name} {{").unwrap();
            let mut case_rust_names = Vec::with_capacity(cases.len());
            for case in cases {
                let rname = to_upper_camel_ident(&case.name);
                writeln!(out, "{indent}    /// Variant case `{}`.", case.name).unwrap();
                match &case.ty {
                    Some(pty) => {
                        let rty = rust_type_for_val(pty, current_mod, reg);
                        writeln!(out, "{indent}    {rname}({rty}),").unwrap();
                    }
                    None => {
                        writeln!(out, "{indent}    {rname},").unwrap();
                    }
                }
                case_rust_names.push(rname);
            }
            writeln!(out, "{indent}}}").unwrap();

            writeln!(
                out,
                "{indent}impl TryFrom<{prefix}::ComponentVal> for {rust_name} {{"
            )
            .unwrap();
            writeln!(out, "{indent}    type Error = {prefix}::ComponentError;").unwrap();
            writeln!(
                out,
                "{indent}    fn try_from(val: {prefix}::ComponentVal) -> core::result::Result<Self, Self::Error> {{"
            )
            .unwrap();
            writeln!(
                out,
                "{indent}        let {prefix}::ComponentVal::Variant {{ discriminant, payload, .. }} = val else {{"
            )
            .unwrap();
            writeln!(
                out,
                "{indent}            return Err({prefix}::ComponentError::canon(\"expected ComponentVal::Variant for {wit_name}\"));"
            )
            .unwrap();
            writeln!(out, "{indent}        }};").unwrap();
            writeln!(out, "{indent}        match discriminant {{").unwrap();
            for (idx, (case, rname)) in cases.iter().zip(&case_rust_names).enumerate() {
                match &case.ty {
                    Some(pty) => {
                        let conv = val_to_rust_expr("raw_payload", pty, current_mod, reg, prefix);
                        writeln!(out, "{indent}            {idx} => {{").unwrap();
                        writeln!(
                            out,
                            "{indent}                let raw_payload = *payload.ok_or_else(|| {prefix}::ComponentError::canon(\"missing payload for variant case '{}'\"))?;",
                            case.name
                        )
                        .unwrap();
                        writeln!(out, "{indent}                Ok(Self::{rname}({conv}))").unwrap();
                        writeln!(out, "{indent}            }}").unwrap();
                    }
                    None => {
                        writeln!(out, "{indent}            {idx} => Ok(Self::{rname}),").unwrap();
                    }
                }
            }
            writeln!(
                out,
                "{indent}            other => Err({prefix}::ComponentError::canon(format!(\"invalid variant discriminant {{other}} for {wit_name}\"))),"
            )
            .unwrap();
            writeln!(out, "{indent}        }}").unwrap();
            writeln!(out, "{indent}    }}").unwrap();
            writeln!(out, "{indent}}}").unwrap();

            writeln!(
                out,
                "{indent}impl From<{rust_name}> for {prefix}::ComponentVal {{"
            )
            .unwrap();
            writeln!(out, "{indent}    fn from(v: {rust_name}) -> Self {{").unwrap();
            writeln!(out, "{indent}        match v {{").unwrap();
            for (idx, (case, rname)) in cases.iter().zip(&case_rust_names).enumerate() {
                match &case.ty {
                    Some(pty) => {
                        let expr = rust_to_val_expr("p", pty, reg, prefix);
                        writeln!(
                            out,
                            "{indent}            {rust_name}::{rname}(p) => {prefix}::ComponentVal::variant({idx}, {:?}, Some({expr})),",
                            case.name
                        )
                        .unwrap();
                    }
                    None => {
                        writeln!(
                            out,
                            "{indent}            {rust_name}::{rname} => {prefix}::ComponentVal::variant({idx}, {:?}, None),",
                            case.name
                        )
                        .unwrap();
                    }
                }
            }
            writeln!(out, "{indent}        }}").unwrap();
            writeln!(out, "{indent}    }}").unwrap();
            writeln!(out, "{indent}}}").unwrap();
            writeln!(out).unwrap();
        }
        ValType::Flags(labels) => {
            emit_flags_type(out, wit_name, rust_name, labels, prefix, serde_attr, indent);
        }
        _ => {}
    }
}

fn emit_flags_type(
    out: &mut String,
    wit_name: &str,
    rust_name: &str,
    labels: &[String],
    prefix: &str,
    serde_attr: &str,
    indent: &str,
) {
    let use_u64 = labels.len() > 32 && labels.len() <= 64;
    let repr = if use_u64 { "u64" } else { "u32" };
    writeln!(out, "{indent}/// Generated from WIT flags `{wit_name}`.").unwrap();
    writeln!(
        out,
        "{indent}#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash{serde_attr})]"
    )
    .unwrap();
    writeln!(out, "{indent}pub struct {rust_name}(pub {repr});").unwrap();
    writeln!(out, "{indent}impl {rust_name} {{").unwrap();
    for (i, label) in labels
        .iter()
        .enumerate()
        .take(if use_u64 { 64 } else { 32 })
    {
        let cname = to_screaming_snake_ident(label);
        writeln!(out, "{indent}    /// Flag `{label}` (bit {i}).").unwrap();
        writeln!(
            out,
            "{indent}    pub const {cname}: Self = Self(1{repr} << {i});"
        )
        .unwrap();
    }
    writeln!(out, "{indent}    /// Returns an empty flags set.").unwrap();
    writeln!(
        out,
        "{indent}    pub const fn empty() -> Self {{ Self(0) }}"
    )
    .unwrap();
    writeln!(out, "{indent}    /// Returns the raw bit representation.").unwrap();
    writeln!(
        out,
        "{indent}    pub const fn bits(self) -> {repr} {{ self.0 }}"
    )
    .unwrap();
    writeln!(
        out,
        "{indent}    /// Returns `true` if all bits in `other` are set in `self`."
    )
    .unwrap();
    writeln!(
        out,
        "{indent}    pub const fn contains(self, other: Self) -> bool {{ (self.0 & other.0) == other.0 }}"
    )
    .unwrap();
    writeln!(
        out,
        "{indent}    /// Inserts all bits from `other` into `self`."
    )
    .unwrap();
    writeln!(
        out,
        "{indent}    pub fn insert(&mut self, other: Self) {{ self.0 |= other.0; }}"
    )
    .unwrap();
    writeln!(
        out,
        "{indent}    /// Removes all bits in `other` from `self`."
    )
    .unwrap();
    writeln!(
        out,
        "{indent}    pub fn remove(&mut self, other: Self) {{ self.0 &= !other.0; }}"
    )
    .unwrap();
    writeln!(out, "{indent}}}").unwrap();

    writeln!(out, "{indent}impl core::ops::BitOr for {rust_name} {{").unwrap();
    writeln!(out, "{indent}    type Output = Self;").unwrap();
    writeln!(
        out,
        "{indent}    fn bitor(self, rhs: Self) -> Self {{ Self(self.0 | rhs.0) }}"
    )
    .unwrap();
    writeln!(out, "{indent}}}").unwrap();
    writeln!(
        out,
        "{indent}impl core::ops::BitOrAssign for {rust_name} {{"
    )
    .unwrap();
    writeln!(
        out,
        "{indent}    fn bitor_assign(&mut self, rhs: Self) {{ self.0 |= rhs.0; }}"
    )
    .unwrap();
    writeln!(out, "{indent}}}").unwrap();
    writeln!(out, "{indent}impl core::ops::BitAnd for {rust_name} {{").unwrap();
    writeln!(out, "{indent}    type Output = Self;").unwrap();
    writeln!(
        out,
        "{indent}    fn bitand(self, rhs: Self) -> Self {{ Self(self.0 & rhs.0) }}"
    )
    .unwrap();
    writeln!(out, "{indent}}}").unwrap();
    writeln!(
        out,
        "{indent}impl core::ops::BitAndAssign for {rust_name} {{"
    )
    .unwrap();
    writeln!(
        out,
        "{indent}    fn bitand_assign(&mut self, rhs: Self) {{ self.0 &= rhs.0; }}"
    )
    .unwrap();
    writeln!(out, "{indent}}}").unwrap();

    writeln!(
        out,
        "{indent}impl TryFrom<{prefix}::ComponentVal> for {rust_name} {{"
    )
    .unwrap();
    writeln!(out, "{indent}    type Error = {prefix}::ComponentError;").unwrap();
    writeln!(
        out,
        "{indent}    fn try_from(val: {prefix}::ComponentVal) -> core::result::Result<Self, Self::Error> {{"
    )
    .unwrap();
    writeln!(
        out,
        "{indent}        let {prefix}::ComponentVal::Flags(words) = val else {{"
    )
    .unwrap();
    writeln!(
        out,
        "{indent}            return Err({prefix}::ComponentError::canon(\"expected ComponentVal::Flags for {wit_name}\"));"
    )
    .unwrap();
    writeln!(out, "{indent}        }};").unwrap();
    if use_u64 {
        writeln!(
            out,
            "{indent}        let lo = u64::from(words.first().copied().unwrap_or(0));"
        )
        .unwrap();
        writeln!(
            out,
            "{indent}        let hi = u64::from(words.get(1).copied().unwrap_or(0));"
        )
        .unwrap();
        writeln!(out, "{indent}        Ok(Self(lo | (hi << 32)))").unwrap();
    } else {
        writeln!(
            out,
            "{indent}        Ok(Self(words.first().copied().unwrap_or(0)))"
        )
        .unwrap();
    }
    writeln!(out, "{indent}    }}").unwrap();
    writeln!(out, "{indent}}}").unwrap();

    writeln!(
        out,
        "{indent}impl From<{rust_name}> for {prefix}::ComponentVal {{"
    )
    .unwrap();
    writeln!(out, "{indent}    fn from(v: {rust_name}) -> Self {{").unwrap();
    if use_u64 {
        writeln!(
            out,
            "{indent}        {prefix}::ComponentVal::Flags(vec![v.0 as u32, (v.0 >> 32) as u32])"
        )
        .unwrap();
    } else {
        writeln!(
            out,
            "{indent}        {prefix}::ComponentVal::flags_u32(v.0)"
        )
        .unwrap();
    }
    writeln!(out, "{indent}    }}").unwrap();
    writeln!(out, "{indent}}}").unwrap();
    writeln!(out).unwrap();
}

#[allow(clippy::too_many_arguments)]
fn emit_record_lower_lift_impls(
    out: &mut String,
    rust_name: &str,
    fields: &[(String, ValType)],
    field_rust_names: &[String],
    offsets: &[u32],
    total_size: u32,
    total_align: u32,
    total_flat_len: usize,
    current_mod: Option<&str>,
    reg: &TypeRegistry,
    prefix: &str,
    indent: &str,
) {
    let field_rust_tys: Vec<String> = fields
        .iter()
        .map(|(_, fty)| rust_type_for_val(fty, current_mod, reg))
        .collect();

    // impl ComponentLower
    writeln!(
        out,
        "{indent}impl {prefix}::ComponentLower for {rust_name} {{"
    )
    .unwrap();
    writeln!(out, "{indent}    const FLAT_LEN: usize = {total_flat_len};").unwrap();
    writeln!(out, "{indent}    const MEM_ALIGN: u32 = {total_align};").unwrap();
    writeln!(out, "{indent}    const MEM_SIZE: u32 = {total_size};").unwrap();
    writeln!(out, "{indent}    type FastScalar = i32;").unwrap();
    writeln!(out, "{indent}    type DirectCoreParams = ();").unwrap();
    writeln!(
        out,
        "{indent}    fn matches_val_type(ty: &{prefix}::ValType) -> bool {{"
    )
    .unwrap();
    writeln!(
        out,
        "{indent}        let {prefix}::ValType::Record(fields) = ty else {{ return false; }};"
    )
    .unwrap();
    writeln!(
        out,
        "{indent}        if fields.len() != {} {{ return false; }}",
        fields.len()
    )
    .unwrap();
    for (i, ((fname, _), rty)) in fields.iter().zip(&field_rust_tys).enumerate() {
        writeln!(
            out,
            "{indent}        if fields[{i}].0 != {fname:?} || !<{rty} as {prefix}::ComponentLower>::matches_val_type(&fields[{i}].1) {{ return false; }}"
        )
        .unwrap();
    }
    writeln!(out, "{indent}        true").unwrap();
    writeln!(out, "{indent}    }}").unwrap();

    writeln!(
        out,
        "{indent}    fn push_flat_types(out: &mut {prefix}::FlatTypeBuf) {{"
    )
    .unwrap();
    for rty in &field_rust_tys {
        writeln!(
            out,
            "{indent}        <{rty} as {prefix}::ComponentLower>::push_flat_types(out);"
        )
        .unwrap();
    }
    writeln!(out, "{indent}    }}").unwrap();

    writeln!(out, "{indent}    fn lower_flat<T>(").unwrap();
    writeln!(out, "{indent}        self,").unwrap();
    writeln!(
        out,
        "{indent}        store: &mut {prefix}::StoreContextMut<'_, T>,"
    )
    .unwrap();
    writeln!(out, "{indent}        opts: &{prefix}::NativeCanonOptions,").unwrap();
    writeln!(
        out,
        "{indent}        realloc: Option<{prefix}::TypedFunc<(i32, i32, i32, i32), i32>>,"
    )
    .unwrap();
    writeln!(out, "{indent}        out: &mut {prefix}::FlatValBuf,").unwrap();
    writeln!(out, "{indent}    ) -> {prefix}::Result<()> {{").unwrap();
    for rname in field_rust_names {
        writeln!(
            out,
            "{indent}        self.{rname}.lower_flat(store, opts, realloc, out)?;"
        )
        .unwrap();
    }
    writeln!(out, "{indent}        Ok(())").unwrap();
    writeln!(out, "{indent}    }}").unwrap();

    writeln!(out, "{indent}    fn store_mem<T>(").unwrap();
    writeln!(out, "{indent}        self,").unwrap();
    writeln!(
        out,
        "{indent}        store: &mut {prefix}::StoreContextMut<'_, T>,"
    )
    .unwrap();
    writeln!(out, "{indent}        opts: &{prefix}::NativeCanonOptions,").unwrap();
    writeln!(
        out,
        "{indent}        realloc: Option<{prefix}::TypedFunc<(i32, i32, i32, i32), i32>>,"
    )
    .unwrap();
    writeln!(out, "{indent}        ptr: u32,").unwrap();
    writeln!(out, "{indent}    ) -> {prefix}::Result<()> {{").unwrap();
    writeln!(
        out,
        "{indent}        if !ptr.is_multiple_of(Self::MEM_ALIGN) {{"
    )
    .unwrap();
    writeln!(
        out,
        "{indent}            return Err({prefix}::component_err({prefix}::ComponentError::canon(\"unaligned record pointer\")));"
    )
    .unwrap();
    writeln!(out, "{indent}        }}").unwrap();
    for (rname, &off) in field_rust_names.iter().zip(offsets) {
        writeln!(
            out,
            "{indent}        let field_ptr = ptr.checked_add({off}).ok_or_else(|| {prefix}::component_err({prefix}::ComponentError::canon(\"record field pointer overflow\")))?;"
        )
        .unwrap();
        writeln!(
            out,
            "{indent}        self.{rname}.store_mem(store, opts, realloc, field_ptr)?;"
        )
        .unwrap();
    }
    writeln!(out, "{indent}        Ok(())").unwrap();
    writeln!(out, "{indent}    }}").unwrap();

    writeln!(out, "{indent}    fn collect_guest_allocs(").unwrap();
    writeln!(out, "{indent}        &self,").unwrap();
    writeln!(out, "{indent}        opts: &{prefix}::NativeCanonOptions,").unwrap();
    writeln!(out, "{indent}        out: &mut Vec<(u32, u32)>,").unwrap();
    writeln!(out, "{indent}    ) -> {prefix}::Result<()> {{").unwrap();
    for rname in field_rust_names {
        writeln!(
            out,
            "{indent}        self.{rname}.collect_guest_allocs(opts, out)?;"
        )
        .unwrap();
    }
    writeln!(out, "{indent}        Ok(())").unwrap();
    writeln!(out, "{indent}    }}").unwrap();
    writeln!(out, "{indent}}}").unwrap();

    // impl ComponentLift
    writeln!(
        out,
        "{indent}impl {prefix}::ComponentLift for {rust_name} {{"
    )
    .unwrap();
    writeln!(out, "{indent}    const FLAT_LEN: usize = {total_flat_len};").unwrap();
    writeln!(out, "{indent}    const MEM_ALIGN: u32 = {total_align};").unwrap();
    writeln!(out, "{indent}    const MEM_SIZE: u32 = {total_size};").unwrap();
    if total_flat_len == 1 && fields.len() == 1 {
        let f0_ty = &field_rust_tys[0];
        writeln!(
            out,
            "{indent}    type CoreResult = <{f0_ty} as {prefix}::ComponentLift>::CoreResult;"
        )
        .unwrap();
    } else {
        writeln!(out, "{indent}    type CoreResult = i32;").unwrap();
    }
    writeln!(
        out,
        "{indent}    fn matches_val_type(ty: &{prefix}::ValType) -> bool {{"
    )
    .unwrap();
    writeln!(
        out,
        "{indent}        let {prefix}::ValType::Record(fields) = ty else {{ return false; }};"
    )
    .unwrap();
    writeln!(
        out,
        "{indent}        if fields.len() != {} {{ return false; }}",
        fields.len()
    )
    .unwrap();
    for (i, ((fname, _), rty)) in fields.iter().zip(&field_rust_tys).enumerate() {
        writeln!(
            out,
            "{indent}        if fields[{i}].0 != {fname:?} || !<{rty} as {prefix}::ComponentLift>::matches_val_type(&fields[{i}].1) {{ return false; }}"
        )
        .unwrap();
    }
    writeln!(out, "{indent}        true").unwrap();
    writeln!(out, "{indent}    }}").unwrap();

    writeln!(out, "{indent}    fn lift_core_result<T>(").unwrap();
    writeln!(out, "{indent}        store: {prefix}::StoreContext<'_, T>,").unwrap();
    writeln!(out, "{indent}        opts: &{prefix}::NativeCanonOptions,").unwrap();
    writeln!(out, "{indent}        raw: Self::CoreResult,").unwrap();
    writeln!(out, "{indent}    ) -> {prefix}::Result<Self> {{").unwrap();
    if total_flat_len == 1 && fields.len() == 1 {
        let f0_name = &field_rust_names[0];
        let f0_ty = &field_rust_tys[0];
        writeln!(
            out,
            "{indent}        let {f0_name} = <{f0_ty} as {prefix}::ComponentLift>::lift_core_result(store, opts, raw)?;"
        )
        .unwrap();
        writeln!(out, "{indent}        Ok(Self {{ {f0_name} }})").unwrap();
    } else {
        writeln!(
            out,
            "{indent}        Self::load_mem(store, opts, raw as u32)"
        )
        .unwrap();
    }
    writeln!(out, "{indent}    }}").unwrap();

    writeln!(out, "{indent}    fn load_mem<T>(").unwrap();
    writeln!(out, "{indent}        store: {prefix}::StoreContext<'_, T>,").unwrap();
    writeln!(out, "{indent}        opts: &{prefix}::NativeCanonOptions,").unwrap();
    writeln!(out, "{indent}        ptr: u32,").unwrap();
    writeln!(out, "{indent}    ) -> {prefix}::Result<Self> {{").unwrap();
    writeln!(
        out,
        "{indent}        if !ptr.is_multiple_of(Self::MEM_ALIGN) {{"
    )
    .unwrap();
    writeln!(
        out,
        "{indent}            return Err({prefix}::component_err({prefix}::ComponentError::canon(\"unaligned record pointer\")));"
    )
    .unwrap();
    writeln!(out, "{indent}        }}").unwrap();
    for ((rname, rty), &off) in field_rust_names.iter().zip(&field_rust_tys).zip(offsets) {
        writeln!(
            out,
            "{indent}        let field_ptr = ptr.checked_add({off}).ok_or_else(|| {prefix}::component_err({prefix}::ComponentError::canon(\"record field pointer overflow\")))?;"
        )
        .unwrap();
        writeln!(
            out,
            "{indent}        let {rname} = <{rty} as {prefix}::ComponentLift>::load_mem(store, opts, field_ptr)?;"
        )
        .unwrap();
    }
    writeln!(out, "{indent}        Ok(Self {{").unwrap();
    for rname in field_rust_names {
        writeln!(out, "{indent}            {rname},").unwrap();
    }
    writeln!(out, "{indent}        }})").unwrap();
    writeln!(out, "{indent}    }}").unwrap();
    writeln!(out, "{indent}}}").unwrap();
}

#[allow(clippy::too_many_arguments)]
fn emit_host_trait_and_linker(
    out: &mut String,
    trait_name: &str,
    linker_fn_name: &str,
    interface_key: Option<&str>,
    funcs: &BTreeMap<String, ComponentFuncType>,
    current_mod: Option<&str>,
    reg: &TypeRegistry,
    prefix: &str,
    indent: &str,
) {
    let method_names = assign_unique_method_names(funcs.keys());

    writeln!(
        out,
        "{indent}/// Host implementation trait for imported functions."
    )
    .unwrap();
    writeln!(out, "{indent}pub trait {trait_name} {{").unwrap();
    for (wit_fname, fty) in funcs {
        let mname = &method_names[wit_fname];
        let params_sig = format_param_sig(&fty.params, current_mod, reg);
        let ret_ty = format_ret_type(fty.result.as_ref(), current_mod, reg);
        writeln!(
            out,
            "{indent}    /// Host callback for WIT function `{wit_fname}`."
        )
        .unwrap();
        if params_sig.is_empty() {
            writeln!(out, "{indent}    fn {mname}(&mut self) -> {ret_ty};").unwrap();
        } else {
            writeln!(
                out,
                "{indent}    fn {mname}(&mut self, {params_sig}) -> {ret_ty};"
            )
            .unwrap();
        }
    }
    writeln!(out, "{indent}}}").unwrap();
    writeln!(out).unwrap();

    writeln!(
        out,
        "{indent}/// Registers every imported function from [`{trait_name}`] onto `linker`."
    )
    .unwrap();
    writeln!(out, "{indent}pub fn {linker_fn_name}<T, F>(").unwrap();
    writeln!(
        out,
        "{indent}    linker: &mut {prefix}::NativeComponentLinker<T>,"
    )
    .unwrap();
    writeln!(out, "{indent}    get_host: F,").unwrap();
    writeln!(out, "{indent}) -> {prefix}::Result<()>").unwrap();
    writeln!(out, "{indent}where").unwrap();
    writeln!(out, "{indent}    T: Send + 'static,").unwrap();
    writeln!(
        out,
        "{indent}    F: for<'h> Fn(&'h mut T) -> &'h mut (dyn {trait_name} + 'h) + Send + Sync + Clone + 'static,"
    )
    .unwrap();
    writeln!(out, "{indent}{{").unwrap();

    if let Some(key) = interface_key {
        writeln!(out, "{indent}    let target = linker.instance({key:?});").unwrap();
    } else {
        writeln!(out, "{indent}    let target = linker;").unwrap();
    }

    for (wit_fname, fty) in funcs {
        let mname = &method_names[wit_fname];
        let func_ty_expr = component_func_type_expr(fty, reg, prefix);
        writeln!(out, "{indent}    {{").unwrap();
        writeln!(out, "{indent}        let get_host = get_host.clone();").unwrap();
        writeln!(out, "{indent}        target.func(").unwrap();
        writeln!(out, "{indent}            {wit_fname:?},").unwrap();
        writeln!(out, "{indent}            {func_ty_expr},").unwrap();
        writeln!(out, "{indent}            move |ctx, args| {{").unwrap();
        let mut arg_vars = Vec::with_capacity(fty.params.len());
        for (i, (_, pty)) in fty.params.iter().enumerate() {
            writeln!(
                out,
                "{indent}                let raw_arg_{i} = args.get({i}).cloned().ok_or_else(|| {prefix}::component_err({prefix}::ComponentError::canon(\"missing argument {i} for '{wit_fname}'\")))?;"
            )
            .unwrap();
            let conv = val_to_rust_expr(&format!("raw_arg_{i}"), pty, current_mod, reg, prefix);
            writeln!(
                out,
                "{indent}                let arg_{i} = (|| -> core::result::Result<_, {prefix}::ComponentError> {{ Ok({conv}) }})().map_err({prefix}::component_err)?;"
            )
            .unwrap();
            arg_vars.push(format!("arg_{i}"));
        }
        writeln!(
            out,
            "{indent}                let host = get_host(ctx.data_mut());"
        )
        .unwrap();
        let call_args = arg_vars.join(", ");
        match &fty.result {
            None => {
                writeln!(out, "{indent}                host.{mname}({call_args});").unwrap();
                writeln!(out, "{indent}                Ok(None)").unwrap();
            }
            Some(rty) => {
                writeln!(
                    out,
                    "{indent}                let res = host.{mname}({call_args});"
                )
                .unwrap();
                let lowered = rust_to_val_expr("res", rty, reg, prefix);
                writeln!(out, "{indent}                Ok(Some({lowered}))").unwrap();
            }
        }
        writeln!(out, "{indent}            }},").unwrap();
        writeln!(out, "{indent}        )?;").unwrap();
        writeln!(out, "{indent}    }}").unwrap();
    }

    writeln!(out, "{indent}    Ok(())").unwrap();
    writeln!(out, "{indent}}}").unwrap();
    writeln!(out).unwrap();
}

#[allow(clippy::too_many_arguments)]
fn emit_async_host_trait_and_linker(
    out: &mut String,
    trait_name: &str,
    linker_fn_name: &str,
    interface_key: Option<&str>,
    funcs: &BTreeMap<String, ComponentFuncType>,
    current_mod: Option<&str>,
    reg: &TypeRegistry,
    prefix: &str,
    indent: &str,
) {
    let method_names = assign_unique_method_names(funcs.keys());

    writeln!(
        out,
        "{indent}/// Asynchronous host implementation trait for imported functions."
    )
    .unwrap();
    writeln!(out, "{indent}pub trait {trait_name}: Send {{").unwrap();
    for (wit_fname, fty) in funcs {
        let mname = &method_names[wit_fname];
        let params_sig = format_param_sig(&fty.params, current_mod, reg);
        let ret_ty = format_ret_type(fty.result.as_ref(), current_mod, reg);
        writeln!(
            out,
            "{indent}    /// Async host callback for WIT function `{wit_fname}`."
        )
        .unwrap();
        if params_sig.is_empty() {
            writeln!(
                out,
                "{indent}    fn {mname}<'a>(&'a mut self) -> core::pin::Pin<Box<dyn core::future::Future<Output = {ret_ty}> + Send + 'a>>;"
            )
            .unwrap();
        } else {
            writeln!(
                out,
                "{indent}    fn {mname}<'a>(&'a mut self, {params_sig}) -> core::pin::Pin<Box<dyn core::future::Future<Output = {ret_ty}> + Send + 'a>>;"
            )
            .unwrap();
        }
    }
    writeln!(out, "{indent}}}").unwrap();
    writeln!(out).unwrap();

    writeln!(
        out,
        "{indent}/// Registers every imported function from [`{trait_name}`] onto `linker` using async host callbacks."
    )
    .unwrap();
    writeln!(out, "{indent}pub fn {linker_fn_name}<T, F>(").unwrap();
    writeln!(
        out,
        "{indent}    linker: &mut {prefix}::NativeComponentLinker<T>,"
    )
    .unwrap();
    writeln!(out, "{indent}    get_host: F,").unwrap();
    writeln!(out, "{indent}) -> {prefix}::Result<()>").unwrap();
    writeln!(out, "{indent}where").unwrap();
    writeln!(out, "{indent}    T: Send + 'static,").unwrap();
    writeln!(
        out,
        "{indent}    F: for<'h> Fn(&'h mut T) -> &'h mut (dyn {trait_name} + 'h) + Send + Sync + Clone + 'static,"
    )
    .unwrap();
    writeln!(out, "{indent}{{").unwrap();

    if let Some(key) = interface_key {
        writeln!(out, "{indent}    let target = linker.instance({key:?});").unwrap();
    } else {
        writeln!(out, "{indent}    let target = linker;").unwrap();
    }

    for (wit_fname, fty) in funcs {
        let mname = &method_names[wit_fname];
        let func_ty_expr = component_func_type_expr(fty, reg, prefix);
        writeln!(out, "{indent}    {{").unwrap();
        writeln!(out, "{indent}        let get_host = get_host.clone();").unwrap();
        writeln!(out, "{indent}        target.func_async(").unwrap();
        writeln!(out, "{indent}            {wit_fname:?},").unwrap();
        writeln!(out, "{indent}            {func_ty_expr},").unwrap();
        writeln!(out, "{indent}            move |mut ctx, args| {{").unwrap();
        writeln!(
            out,
            "{indent}                let get_host = get_host.clone();"
        )
        .unwrap();
        writeln!(out, "{indent}                Box::pin(async move {{").unwrap();
        let mut arg_vars = Vec::with_capacity(fty.params.len());
        for (i, (_, pty)) in fty.params.iter().enumerate() {
            writeln!(
                out,
                "{indent}                    let raw_arg_{i} = args.get({i}).cloned().ok_or_else(|| {prefix}::component_err({prefix}::ComponentError::canon(\"missing argument {i} for '{wit_fname}'\")))?;"
            )
            .unwrap();
            let conv = val_to_rust_expr(&format!("raw_arg_{i}"), pty, current_mod, reg, prefix);
            writeln!(
                out,
                "{indent}                    let arg_{i} = (|| -> core::result::Result<_, {prefix}::ComponentError> {{ Ok({conv}) }})().map_err({prefix}::component_err)?;"
            )
            .unwrap();
            arg_vars.push(format!("arg_{i}"));
        }
        let call_args = arg_vars.join(", ");
        match &fty.result {
            None => {
                writeln!(out, "{indent}                    {{").unwrap();
                writeln!(
                    out,
                    "{indent}                        let host = get_host(ctx.data_mut());"
                )
                .unwrap();
                writeln!(
                    out,
                    "{indent}                        host.{mname}({call_args}).await;"
                )
                .unwrap();
                writeln!(out, "{indent}                    }}").unwrap();
                writeln!(out, "{indent}                    Ok((ctx, None))").unwrap();
            }
            Some(rty) => {
                writeln!(out, "{indent}                    let res = {{").unwrap();
                writeln!(
                    out,
                    "{indent}                        let host = get_host(ctx.data_mut());"
                )
                .unwrap();
                writeln!(
                    out,
                    "{indent}                        host.{mname}({call_args}).await"
                )
                .unwrap();
                writeln!(out, "{indent}                    }};").unwrap();
                let lowered = rust_to_val_expr("res", rty, reg, prefix);
                writeln!(
                    out,
                    "{indent}                    Ok((ctx, Some({lowered})))"
                )
                .unwrap();
            }
        }
        writeln!(out, "{indent}                }})").unwrap();
        writeln!(out, "{indent}            }},").unwrap();
        writeln!(out, "{indent}        )?;").unwrap();
        writeln!(out, "{indent}    }}").unwrap();
    }

    writeln!(out, "{indent}    Ok(())").unwrap();
    writeln!(out, "{indent}}}").unwrap();
    writeln!(out).unwrap();
}

fn emit_world_bindings(
    out: &mut String,
    world_name: &str,
    imports: &BTreeMap<String, ComponentType>,
    exports: &BTreeMap<String, ComponentType>,
    reg: &TypeRegistry,
    opts: &BindgenOptions,
) {
    let prefix = opts.module_prefix.trim();
    let world_struct = to_upper_camel_ident(world_name);

    // 1) World-level imported functions (if any).
    let world_import_funcs: BTreeMap<String, ComponentFuncType> = imports
        .iter()
        .filter_map(|(name, ct)| match ct {
            ComponentType::Func(f) => Some((name.clone(), f.clone())),
            _ => None,
        })
        .collect();

    if !world_import_funcs.is_empty() {
        let imports_mod = to_snake_ident(&format!("{world_name}-imports"));
        let has_async = opts.async_imports || world_import_funcs.values().any(|f| f.is_async);
        writeln!(
            out,
            "/// World-level host imports for WIT world `{world_name}`."
        )
        .unwrap();
        writeln!(
            out,
            "#[allow(dead_code, unused_imports, unused_variables, clippy::all)]"
        )
        .unwrap();
        writeln!(out, "pub mod {imports_mod} {{").unwrap();
        emit_host_trait_and_linker(
            out,
            "Host",
            "add_to_linker",
            None,
            &world_import_funcs,
            Some(&imports_mod),
            reg,
            prefix,
            "    ",
        );
        if has_async {
            emit_async_host_trait_and_linker(
                out,
                "AsyncHost",
                "add_to_linker_async",
                None,
                &world_import_funcs,
                Some(&imports_mod),
                reg,
                prefix,
                "    ",
            );
        }
        writeln!(out, "}}").unwrap();
        writeln!(out).unwrap();
    }

    // 2) Partition world exports into top-level funcs and exported interfaces.
    let mut top_export_funcs: Vec<(&str, &ComponentFuncType)> = Vec::new();
    let mut export_ifaces: Vec<(&str, &InstanceType)> = Vec::new();
    for (name, ct) in exports {
        match ct {
            ComponentType::Func(f) => top_export_funcs.push((name.as_str(), f)),
            ComponentType::Instance(i) => export_ifaces.push((name.as_str(), i)),
            _ => {}
        }
    }

    // Emit pre-bound sub-structs for exported interfaces.
    let mut iface_field_specs: Vec<(String, String, String, String)> = Vec::new();
    // (field_name, method_name, struct_name, ref_struct_name)
    for &(iface_key, iface) in &export_ifaces {
        let local_snake = to_module_ident(iface_key);
        let local_camel = to_upper_camel_ident(strip_raw_prefix(&local_snake));
        let struct_name = format!("{world_struct}{local_camel}Exports");
        let ref_struct_name = format!("{world_struct}{local_camel}ExportsRef");
        let field_name = format!("exports_{}", strip_raw_prefix(&local_snake));

        let func_methods = assign_unique_method_names(iface.funcs.keys());
        let mut typed_fields: Vec<(String, String, String, String)> = Vec::new();
        // (wit_name, field_ident, p_type, r_type)
        for (wit_fname, fty) in &iface.funcs {
            if let Some((p_ty, r_ty)) = typed_func_signature(fty, None, reg) {
                let mname = &func_methods[wit_fname];
                let field_ident = format!("fn_{}", strip_raw_prefix(mname));
                typed_fields.push((wit_fname.clone(), field_ident, p_ty, r_ty));
            }
        }

        writeln!(
            out,
            "/// Pre-bound typed handles for exported interface `{iface_key}` on `{world_struct}`."
        )
        .unwrap();
        writeln!(out, "#[allow(dead_code, clippy::all)]").unwrap();
        writeln!(out, "pub struct {struct_name} {{").unwrap();
        for (_, field_ident, p_ty, r_ty) in &typed_fields {
            writeln!(
                out,
                "    {field_ident}: {prefix}::TypedComponentFunc<{p_ty}, {r_ty}>,"
            )
            .unwrap();
        }
        writeln!(out, "}}").unwrap();
        writeln!(out).unwrap();

        writeln!(
            out,
            "/// Borrowed accessor for exported interface `{iface_key}` on `{world_struct}`."
        )
        .unwrap();
        writeln!(out, "#[allow(dead_code, clippy::all)]").unwrap();
        writeln!(out, "pub struct {ref_struct_name}<'a, T> {{").unwrap();
        writeln!(
            out,
            "    instance: &'a {prefix}::NativeComponentInstance<T>,"
        )
        .unwrap();
        writeln!(out, "    funcs: &'a {struct_name},").unwrap();
        writeln!(out, "}}").unwrap();
        writeln!(out).unwrap();

        writeln!(out, "#[allow(dead_code, unused_variables, clippy::all)]").unwrap();
        writeln!(
            out,
            "impl<'a, T: Send + 'static> {ref_struct_name}<'a, T> {{"
        )
        .unwrap();
        for (wit_fname, fty) in &iface.funcs {
            let mname = &func_methods[wit_fname];
            let typed_field = typed_fields
                .iter()
                .find(|(w, _, _, _)| w == wit_fname)
                .map(|(_, fi, _, _)| fi.as_str());
            emit_export_method(
                out,
                wit_fname,
                mname,
                fty,
                Some(iface_key),
                typed_field.map(|fi| format!("self.funcs.{fi}")),
                None,
                reg,
                opts,
                "    ",
            );
        }
        writeln!(out, "}}").unwrap();
        writeln!(out).unwrap();

        iface_field_specs.push((field_name, local_snake, struct_name, ref_struct_name));
    }

    // Build pre-bound TypedComponentFunc field list for top-level exports.
    let top_method_names =
        assign_unique_method_names(top_export_funcs.iter().map(|(name, _)| *name));
    let mut top_typed_fields: Vec<(String, String, String, String)> = Vec::new();
    for &(wit_fname, fty) in &top_export_funcs {
        if let Some((p_ty, r_ty)) = typed_func_signature(fty, None, reg) {
            let mname = &top_method_names[wit_fname];
            let field_ident = format!("fn_{}", strip_raw_prefix(mname));
            top_typed_fields.push((wit_fname.to_owned(), field_ident, p_ty, r_ty));
        }
    }

    // Emit World Struct
    writeln!(
        out,
        "/// Strongly-typed instantiated wrapper for WIT world `{world_name}`."
    )
    .unwrap();
    writeln!(out, "#[allow(dead_code, clippy::all)]").unwrap();
    writeln!(out, "pub struct {world_struct}<T> {{").unwrap();
    writeln!(out, "    instance: {prefix}::NativeComponentInstance<T>,").unwrap();
    for (_, field_ident, p_ty, r_ty) in &top_typed_fields {
        writeln!(
            out,
            "    {field_ident}: {prefix}::TypedComponentFunc<{p_ty}, {r_ty}>,"
        )
        .unwrap();
    }
    for (field_name, _, struct_name, _) in &iface_field_specs {
        writeln!(out, "    {field_name}: {struct_name},").unwrap();
    }
    writeln!(out, "}}").unwrap();
    writeln!(out).unwrap();

    writeln!(out, "#[allow(dead_code, unused_variables, clippy::all)]").unwrap();
    writeln!(out, "impl<T: Send + 'static> {world_struct}<T> {{").unwrap();
    writeln!(
        out,
        "    /// Instantiates `component` using `linker` and pre-binds all zero-allocation `TypedComponentFunc` handles."
    )
    .unwrap();
    writeln!(out, "    pub fn instantiate(").unwrap();
    writeln!(out, "        store: &mut {prefix}::Store<T>,").unwrap();
    writeln!(out, "        component: &{prefix}::NativeComponent,").unwrap();
    writeln!(out, "        linker: &{prefix}::NativeComponentLinker<T>,").unwrap();
    writeln!(out, "    ) -> {prefix}::Result<Self> {{").unwrap();
    writeln!(
        out,
        "        let instance = linker.instantiate(&mut *store, component)?;"
    )
    .unwrap();
    for (wit_fname, field_ident, p_ty, r_ty) in &top_typed_fields {
        writeln!(
            out,
            "        let {field_ident} = instance.get_typed_func::<{p_ty}, {r_ty}>(&*store, {wit_fname:?})?;"
        )
        .unwrap();
    }
    for ((iface_key, iface), (field_name, _, struct_name, _)) in
        export_ifaces.iter().zip(&iface_field_specs)
    {
        let func_methods = assign_unique_method_names(iface.funcs.keys());
        writeln!(out, "        let {field_name} = {struct_name} {{").unwrap();
        for (wit_fname, fty) in &iface.funcs {
            if let Some((p_ty, r_ty)) = typed_func_signature(fty, None, reg) {
                let mname = &func_methods[wit_fname];
                let field_ident = format!("fn_{}", strip_raw_prefix(mname));
                writeln!(
                    out,
                    "            {field_ident}: instance.get_interface_typed_func::<{p_ty}, {r_ty}>(&*store, {iface_key:?}, {wit_fname:?})?,"
                )
                .unwrap();
            }
        }
        writeln!(out, "        }};").unwrap();
    }
    writeln!(out, "        Ok(Self {{").unwrap();
    writeln!(out, "            instance,").unwrap();
    for (_, field_ident, _, _) in &top_typed_fields {
        writeln!(out, "            {field_ident},").unwrap();
    }
    for (field_name, _, _, _) in &iface_field_specs {
        writeln!(out, "            {field_name},").unwrap();
    }
    writeln!(out, "        }})").unwrap();
    writeln!(out, "    }}").unwrap();
    writeln!(out).unwrap();

    writeln!(
        out,
        "    /// Returns the underlying [`{prefix}::NativeComponentInstance`]."
    )
    .unwrap();
    writeln!(
        out,
        "    pub fn instance(&self) -> &{prefix}::NativeComponentInstance<T> {{"
    )
    .unwrap();
    writeln!(out, "        &self.instance").unwrap();
    writeln!(out, "    }}").unwrap();
    writeln!(out).unwrap();

    // Accessor methods for exported interfaces.
    let mut used_world_methods: BTreeSet<String> = BTreeSet::new();
    used_world_methods.insert("instantiate".to_owned());
    used_world_methods.insert("instance".to_owned());
    for (wit_fname, _) in &top_export_funcs {
        used_world_methods.insert(top_method_names[*wit_fname].clone());
    }

    for (field_name, method_ident, _, ref_struct_name) in &iface_field_specs {
        let mut accessor = method_ident.clone();
        if !used_world_methods.insert(accessor.clone()) {
            accessor = format!("export_{}", strip_raw_prefix(&accessor));
            used_world_methods.insert(accessor.clone());
        }
        writeln!(
            out,
            "    /// Returns a typed accessor for the exported interface."
        )
        .unwrap();
        writeln!(
            out,
            "    pub fn {accessor}(&self) -> {ref_struct_name}<'_, T> {{"
        )
        .unwrap();
        writeln!(out, "        {ref_struct_name} {{").unwrap();
        writeln!(out, "            instance: &self.instance,").unwrap();
        writeln!(out, "            funcs: &self.{field_name},").unwrap();
        writeln!(out, "        }}").unwrap();
        writeln!(out, "    }}").unwrap();
        writeln!(out).unwrap();
    }

    // Exported top-level methods.
    for &(wit_fname, fty) in &top_export_funcs {
        let mname = &top_method_names[wit_fname];
        let typed_field = top_typed_fields
            .iter()
            .find(|(w, _, _, _)| w == wit_fname)
            .map(|(_, fi, _, _)| format!("self.{fi}"));
        emit_export_method(
            out,
            wit_fname,
            mname,
            fty,
            None,
            typed_field,
            None,
            reg,
            opts,
            "    ",
        );
    }

    writeln!(out, "}}").unwrap();
    writeln!(out).unwrap();
}

#[allow(clippy::too_many_arguments)]
fn emit_export_method(
    out: &mut String,
    wit_fname: &str,
    method_name: &str,
    fty: &ComponentFuncType,
    interface_key: Option<&str>,
    typed_field_expr: Option<String>,
    current_mod: Option<&str>,
    reg: &TypeRegistry,
    opts: &BindgenOptions,
    indent: &str,
) {
    let prefix = opts.module_prefix.trim();
    let params_sig = format_param_sig(&fty.params, current_mod, reg);
    let param_idents: Vec<String> = fty
        .params
        .iter()
        .enumerate()
        .map(|(i, (pname, _))| {
            if pname.is_empty() {
                format!("arg_{i}")
            } else {
                to_snake_ident(pname)
            }
        })
        .collect();
    let ret_ty = format_ret_type(fty.result.as_ref(), current_mod, reg);
    let emit_async = fty.is_async || opts.async_exports;

    // Sync method
    writeln!(
        out,
        "{indent}/// Invokes exported WIT function `{wit_fname}` synchronously."
    )
    .unwrap();
    if params_sig.is_empty() {
        writeln!(
            out,
            "{indent}pub fn {method_name}(&self, store: &mut {prefix}::Store<T>) -> {prefix}::Result<{ret_ty}> {{"
        )
        .unwrap();
    } else {
        writeln!(
            out,
            "{indent}pub fn {method_name}(&self, store: &mut {prefix}::Store<T>, {params_sig}) -> {prefix}::Result<{ret_ty}> {{"
        )
        .unwrap();
    }

    if let Some(tf_expr) = &typed_field_expr {
        let arg_tuple = format_typed_call_arg(&param_idents);
        writeln!(out, "{indent}    {tf_expr}.call(store, {arg_tuple})").unwrap();
    } else {
        emit_dynamic_arg_lowering(out, &fty.params, &param_idents, reg, prefix, indent);
        match interface_key {
            Some(ikey) => {
                writeln!(
                    out,
                    "{indent}    let raw_ret = self.instance.call_interface(store, {ikey:?}, {wit_fname:?}, &args)?;"
                )
                .unwrap();
            }
            None => {
                writeln!(
                    out,
                    "{indent}    let raw_ret = self.instance.call(store, {wit_fname:?}, &args)?;"
                )
                .unwrap();
            }
        }
        emit_dynamic_ret_lifting(
            out,
            wit_fname,
            fty.result.as_ref(),
            current_mod,
            reg,
            prefix,
            indent,
        );
    }
    writeln!(out, "{indent}}}").unwrap();
    writeln!(out).unwrap();

    // Async method when async function or --async-exports
    if emit_async {
        let async_method = format!("{}_async", strip_raw_prefix(method_name));
        writeln!(
            out,
            "{indent}/// Invokes exported WIT function `{wit_fname}` asynchronously on a managed guest fiber."
        )
        .unwrap();
        if let Some(tf_expr) = &typed_field_expr {
            let arg_tuple = format_typed_call_arg(&param_idents);
            if params_sig.is_empty() {
                writeln!(
                    out,
                    "{indent}pub fn {async_method}<'call>(&'call self, store: &'call mut {prefix}::Store<T>) -> {prefix}::ComponentCallAsync<'call, {ret_ty}> {{"
                )
                .unwrap();
            } else {
                writeln!(
                    out,
                    "{indent}pub fn {async_method}<'call>(&'call self, store: &'call mut {prefix}::Store<T>, {params_sig}) -> {prefix}::ComponentCallAsync<'call, {ret_ty}> {{"
                )
                .unwrap();
            }
            writeln!(out, "{indent}    {tf_expr}.call_async(store, {arg_tuple})").unwrap();
            writeln!(out, "{indent}}}").unwrap();
        } else {
            if params_sig.is_empty() {
                writeln!(
                    out,
                    "{indent}pub async fn {async_method}(&self, store: &mut {prefix}::Store<T>) -> {prefix}::Result<{ret_ty}> {{"
                )
                .unwrap();
            } else {
                writeln!(
                    out,
                    "{indent}pub async fn {async_method}(&self, store: &mut {prefix}::Store<T>, {params_sig}) -> {prefix}::Result<{ret_ty}> {{"
                )
                .unwrap();
            }
            emit_dynamic_arg_lowering(out, &fty.params, &param_idents, reg, prefix, indent);
            match interface_key {
                Some(ikey) => {
                    writeln!(
                        out,
                        "{indent}    let raw_ret = self.instance.call_interface_async(store, {ikey:?}, {wit_fname:?}, &args).await?;"
                    )
                    .unwrap();
                }
                None => {
                    writeln!(
                        out,
                        "{indent}    let raw_ret = self.instance.call_async(store, {wit_fname:?}, &args).await?;"
                    )
                    .unwrap();
                }
            }
            emit_dynamic_ret_lifting(
                out,
                wit_fname,
                fty.result.as_ref(),
                current_mod,
                reg,
                prefix,
                indent,
            );
            writeln!(out, "{indent}}}").unwrap();
        }
        writeln!(out).unwrap();
    }
}

fn emit_dynamic_arg_lowering(
    out: &mut String,
    params: &[(String, ValType)],
    param_idents: &[String],
    reg: &TypeRegistry,
    prefix: &str,
    indent: &str,
) {
    if params.is_empty() {
        writeln!(
            out,
            "{indent}    let args: [{prefix}::ComponentVal; 0] = [];"
        )
        .unwrap();
    } else {
        writeln!(out, "{indent}    let args = [").unwrap();
        for ((_, pty), ident) in params.iter().zip(param_idents) {
            let expr = rust_to_val_expr(ident, pty, reg, prefix);
            writeln!(out, "{indent}        {expr},").unwrap();
        }
        writeln!(out, "{indent}    ];").unwrap();
    }
}

fn emit_dynamic_ret_lifting(
    out: &mut String,
    wit_fname: &str,
    result: Option<&ValType>,
    current_mod: Option<&str>,
    reg: &TypeRegistry,
    prefix: &str,
    indent: &str,
) {
    match result {
        None => {
            writeln!(out, "{indent}    let _ = raw_ret;").unwrap();
            writeln!(out, "{indent}    Ok(())").unwrap();
        }
        Some(rty) => {
            writeln!(
                out,
                "{indent}    let raw_val = raw_ret.ok_or_else(|| {prefix}::component_err({prefix}::ComponentError::canon(\"missing return value from '{wit_fname}'\")))?;"
            )
            .unwrap();
            let conv = val_to_rust_expr("raw_val", rty, current_mod, reg, prefix);
            writeln!(
                out,
                "{indent}    (|| -> core::result::Result<_, {prefix}::ComponentError> {{ Ok({conv}) }})().map_err({prefix}::component_err)"
            )
            .unwrap();
        }
    }
}

// -----------------------------------------------------------------------------
// Type & Expression Rendering Helpers
// -----------------------------------------------------------------------------

fn assign_unique_method_names<S: AsRef<str>>(
    wit_names: impl IntoIterator<Item = S>,
) -> BTreeMap<String, String> {
    let mut used = BTreeSet::new();
    let mut out = BTreeMap::new();
    for wname in wit_names {
        let wname = wname.as_ref();
        let base = wit_func_to_rust_method(wname);
        let mut candidate = base.clone();
        let mut suffix = 2usize;
        while !used.insert(candidate.clone()) {
            candidate = format!("{}_{suffix}", strip_raw_prefix(&base));
            suffix += 1;
        }
        out.insert(wname.to_owned(), candidate);
    }
    out
}

fn format_param_sig(
    params: &[(String, ValType)],
    current_mod: Option<&str>,
    reg: &TypeRegistry,
) -> String {
    params
        .iter()
        .enumerate()
        .map(|(i, (pname, pty))| {
            let ident = if pname.is_empty() {
                format!("arg_{i}")
            } else {
                to_snake_ident(pname)
            };
            let ty = rust_type_for_val(pty, current_mod, reg);
            format!("{ident}: {ty}")
        })
        .collect::<Vec<_>>()
        .join(", ")
}

fn format_ret_type(
    result: Option<&ValType>,
    current_mod: Option<&str>,
    reg: &TypeRegistry,
) -> String {
    match result {
        None => "()".to_owned(),
        Some(vt) => rust_type_for_val(vt, current_mod, reg),
    }
}

fn format_typed_call_arg(param_idents: &[String]) -> String {
    match param_idents.len() {
        0 => "()".to_owned(),
        1 => param_idents[0].clone(),
        _ => format!("({})", param_idents.join(", ")),
    }
}

/// Returns `true` iff `vt` is natively supported by `wtime_component_host::TypedComponentFunc`
/// without `ComponentVal` boxing.
fn is_typed_func_native_valtype(vt: &ValType) -> bool {
    match vt {
        ValType::Bool
        | ValType::S8
        | ValType::U8
        | ValType::S16
        | ValType::U16
        | ValType::S32
        | ValType::U32
        | ValType::S64
        | ValType::U64
        | ValType::F32
        | ValType::F64
        | ValType::Char
        | ValType::String => true,
        ValType::List(inner) => **inner == ValType::U8,
        ValType::Option(inner) => is_typed_func_native_valtype(inner),
        ValType::Result { ok, err } => {
            ok.as_deref().is_none_or(is_typed_func_native_valtype)
                && err.as_deref().is_none_or(is_typed_func_native_valtype)
        }
        ValType::Tuple(elems) => {
            (1..=4).contains(&elems.len()) && elems.iter().all(is_typed_func_native_valtype)
        }
        _ => false,
    }
}

/// Returns `true` iff every field of a `record` supports `ComponentLower` + `ComponentLift`.
fn is_record_lower_lift_eligible(fields: &[(String, ValType)], reg: &TypeRegistry) -> bool {
    !fields.is_empty()
        && fields
            .iter()
            .all(|(_, fty)| is_val_lower_lift_eligible(fty, reg))
}

fn is_val_lower_lift_eligible(vt: &ValType, reg: &TypeRegistry) -> bool {
    if is_typed_func_native_valtype(vt) {
        return true;
    }
    match vt {
        ValType::Record(fields) => {
            reg.lookup_val(vt).is_some() && is_record_lower_lift_eligible(fields, reg)
        }
        ValType::Option(inner) => is_val_lower_lift_eligible(inner, reg),
        ValType::Result { ok, err } => {
            ok.as_deref()
                .is_none_or(|t| is_val_lower_lift_eligible(t, reg))
                && err
                    .as_deref()
                    .is_none_or(|t| is_val_lower_lift_eligible(t, reg))
        }
        ValType::Tuple(elems) => {
            (1..=4).contains(&elems.len())
                && elems.iter().all(|e| is_val_lower_lift_eligible(e, reg))
        }
        _ => false,
    }
}

/// Returns `Some((P_rust_type, R_rust_type))` when `fty` is eligible for direct pre-bound
/// `TypedComponentFunc<P, R>` dispatch.
fn typed_func_signature(
    fty: &ComponentFuncType,
    current_mod: Option<&str>,
    reg: &TypeRegistry,
) -> Option<(String, String)> {
    if fty.params.len() > 4 {
        return None;
    }
    if !fty
        .params
        .iter()
        .all(|(_, t)| is_typed_func_native_valtype(t))
    {
        return None;
    }
    if !fty.result.as_ref().is_none_or(is_typed_func_native_valtype) {
        return None;
    }
    let p_ty = match fty.params.len() {
        0 => "()".to_owned(),
        1 => rust_type_for_val(&fty.params[0].1, current_mod, reg),
        _ => {
            let inner: Vec<String> = fty
                .params
                .iter()
                .map(|(_, t)| rust_type_for_val(t, current_mod, reg))
                .collect();
            format!("({})", inner.join(", "))
        }
    };
    let r_ty = format_ret_type(fty.result.as_ref(), current_mod, reg);
    Some((p_ty, r_ty))
}

fn is_serde_eligible(vt: &ValType) -> bool {
    match vt {
        ValType::Future(_) | ValType::Stream(_) => false,
        ValType::List(inner) | ValType::Option(inner) => is_serde_eligible(inner),
        ValType::Result { ok, err } => {
            ok.as_deref().is_none_or(is_serde_eligible)
                && err.as_deref().is_none_or(is_serde_eligible)
        }
        ValType::Record(fields) => fields.iter().all(|(_, t)| is_serde_eligible(t)),
        ValType::Tuple(elems) => elems.iter().all(is_serde_eligible),
        ValType::Variant(cases) => cases
            .iter()
            .all(|c| c.ty.as_ref().is_none_or(is_serde_eligible)),
        _ => true,
    }
}

fn rust_type_for_val(vt: &ValType, current_mod: Option<&str>, reg: &TypeRegistry) -> String {
    match vt {
        ValType::Bool => "bool".to_owned(),
        ValType::S8 => "i8".to_owned(),
        ValType::U8 => "u8".to_owned(),
        ValType::S16 => "i16".to_owned(),
        ValType::U16 => "u16".to_owned(),
        ValType::S32 => "i32".to_owned(),
        ValType::U32 => "u32".to_owned(),
        ValType::S64 => "i64".to_owned(),
        ValType::U64 => "u64".to_owned(),
        ValType::F32 => "f32".to_owned(),
        ValType::F64 => "f64".to_owned(),
        ValType::Char => "char".to_owned(),
        ValType::String => "String".to_owned(),
        ValType::List(inner) => {
            format!("Vec<{}>", rust_type_for_val(inner, current_mod, reg))
        }
        ValType::Option(inner) => {
            format!("Option<{}>", rust_type_for_val(inner, current_mod, reg))
        }
        ValType::Result { ok, err } => {
            let ok_ty = ok.as_deref().map_or_else(
                || "()".to_owned(),
                |t| rust_type_for_val(t, current_mod, reg),
            );
            let err_ty = err.as_deref().map_or_else(
                || "()".to_owned(),
                |t| rust_type_for_val(t, current_mod, reg),
            );
            format!("core::result::Result<{ok_ty}, {err_ty}>")
        }
        ValType::Tuple(elems) => {
            if elems.len() == 1 {
                format!("({},)", rust_type_for_val(&elems[0], current_mod, reg))
            } else {
                let parts: Vec<String> = elems
                    .iter()
                    .map(|e| rust_type_for_val(e, current_mod, reg))
                    .collect();
                format!("({})", parts.join(", "))
            }
        }
        ValType::Record(_) | ValType::Variant(_) | ValType::Enum(_) | ValType::Flags(_) => {
            if let Some(origin) = reg.lookup_val(vt) {
                reg.path_for_origin(origin, current_mod)
            } else if let Some(anon) = reg.lookup_anon(vt) {
                reg.path_for_root_item(anon, current_mod)
            } else {
                "()".to_owned()
            }
        }
        ValType::Own(id) | ValType::Borrow(id) => {
            if let Some(origin) = reg.resources.get(id) {
                reg.path_for_origin(origin, current_mod)
            } else {
                "u32".to_owned()
            }
        }
        ValType::Future(inner) => {
            let path = reg.path_for_root_item("FutureHandle", current_mod);
            match inner {
                None => format!("{path}<()>"),
                Some(t) => format!("{path}<{}>", rust_type_for_val(t, current_mod, reg)),
            }
        }
        ValType::Stream(inner) => {
            let path = reg.path_for_root_item("StreamHandle", current_mod);
            match inner {
                None => format!("{path}<()>"),
                Some(t) => format!("{path}<{}>", rust_type_for_val(t, current_mod, reg)),
            }
        }
        ValType::ErrorContext => reg.path_for_root_item("ErrorContextHandle", current_mod),
    }
}

/// Emits a Rust expression converting `val_expr` (of type `{prefix}::ComponentVal`) into the
/// Rust type corresponding to `vt`, returning `Err({prefix}::ComponentError)` via `?`.
fn val_to_rust_expr(
    val_expr: &str,
    vt: &ValType,
    current_mod: Option<&str>,
    reg: &TypeRegistry,
    prefix: &str,
) -> String {
    match vt {
        ValType::Bool => format!(
            "match {val_expr} {{ {prefix}::ComponentVal::Bool(v) => v, _ => return Err({prefix}::ComponentError::canon(\"expected bool\")) }}"
        ),
        ValType::S8 => format!(
            "match {val_expr} {{ {prefix}::ComponentVal::S8(v) => v, _ => return Err({prefix}::ComponentError::canon(\"expected s8\")) }}"
        ),
        ValType::U8 => format!(
            "match {val_expr} {{ {prefix}::ComponentVal::U8(v) => v, _ => return Err({prefix}::ComponentError::canon(\"expected u8\")) }}"
        ),
        ValType::S16 => format!(
            "match {val_expr} {{ {prefix}::ComponentVal::S16(v) => v, _ => return Err({prefix}::ComponentError::canon(\"expected s16\")) }}"
        ),
        ValType::U16 => format!(
            "match {val_expr} {{ {prefix}::ComponentVal::U16(v) => v, _ => return Err({prefix}::ComponentError::canon(\"expected u16\")) }}"
        ),
        ValType::S32 => format!(
            "match {val_expr} {{ {prefix}::ComponentVal::S32(v) => v, _ => return Err({prefix}::ComponentError::canon(\"expected s32\")) }}"
        ),
        ValType::U32 => format!(
            "match {val_expr} {{ {prefix}::ComponentVal::U32(v) => v, _ => return Err({prefix}::ComponentError::canon(\"expected u32\")) }}"
        ),
        ValType::S64 => format!(
            "match {val_expr} {{ {prefix}::ComponentVal::S64(v) => v, _ => return Err({prefix}::ComponentError::canon(\"expected s64\")) }}"
        ),
        ValType::U64 => format!(
            "match {val_expr} {{ {prefix}::ComponentVal::U64(v) => v, _ => return Err({prefix}::ComponentError::canon(\"expected u64\")) }}"
        ),
        ValType::F32 => format!(
            "match {val_expr} {{ {prefix}::ComponentVal::F32(v) => v, _ => return Err({prefix}::ComponentError::canon(\"expected f32\")) }}"
        ),
        ValType::F64 => format!(
            "match {val_expr} {{ {prefix}::ComponentVal::F64(v) => v, _ => return Err({prefix}::ComponentError::canon(\"expected f64\")) }}"
        ),
        ValType::Char => format!(
            "match {val_expr} {{ {prefix}::ComponentVal::Char(v) => v, _ => return Err({prefix}::ComponentError::canon(\"expected char\")) }}"
        ),
        ValType::String => format!(
            "match {val_expr} {{ {prefix}::ComponentVal::String(v) => v, _ => return Err({prefix}::ComponentError::canon(\"expected string\")) }}"
        ),
        ValType::List(inner) if **inner == ValType::U8 => format!("{val_expr}.as_bytes()?"),
        ValType::List(inner) => {
            let elem_conv = val_to_rust_expr("item", inner, current_mod, reg, prefix);
            format!(
                "{{ let {prefix}::ComponentVal::List(items) = {val_expr} else {{ return Err({prefix}::ComponentError::canon(\"expected list\")); }}; let mut out = Vec::with_capacity(items.len()); for item in items {{ out.push({elem_conv}); }} out }}"
            )
        }
        ValType::Option(inner) => {
            let inner_conv = val_to_rust_expr("inner_v", inner, current_mod, reg, prefix);
            format!(
                "match {val_expr} {{ {prefix}::ComponentVal::Option(None) => None, {prefix}::ComponentVal::Option(Some(b)) => {{ let inner_v = *b; Some({inner_conv}) }}, _ => return Err({prefix}::ComponentError::canon(\"expected option\")) }}"
            )
        }
        ValType::Result { ok, err } => {
            let ok_arm = match ok {
                None => "Ok(())".to_owned(),
                Some(t) => {
                    let c = val_to_rust_expr("ok_v", t, current_mod, reg, prefix);
                    format!(
                        "{{ let ok_v = *b.ok_or_else(|| {prefix}::ComponentError::canon(\"missing ok payload\"))?; Ok({c}) }}"
                    )
                }
            };
            let err_arm = match err {
                None => "Err(())".to_owned(),
                Some(t) => {
                    let c = val_to_rust_expr("err_v", t, current_mod, reg, prefix);
                    format!(
                        "{{ let err_v = *b.ok_or_else(|| {prefix}::ComponentError::canon(\"missing err payload\"))?; Err({c}) }}"
                    )
                }
            };
            format!(
                "match {val_expr} {{ {prefix}::ComponentVal::Result(Ok(b)) => {{ let _ = &b; {ok_arm} }}, {prefix}::ComponentVal::Result(Err(b)) => {{ let _ = &b; {err_arm} }}, _ => return Err({prefix}::ComponentError::canon(\"expected result\")) }}"
            )
        }
        ValType::Tuple(elems) => {
            let mut body = format!(
                "{{ let {prefix}::ComponentVal::Tuple(elems) = {val_expr} else {{ return Err({prefix}::ComponentError::canon(\"expected tuple\")); }}; let mut iter = elems.into_iter();"
            );
            let mut vars = Vec::with_capacity(elems.len());
            for (i, ety) in elems.iter().enumerate() {
                let raw_name = format!("t_raw_{i}");
                let conv = val_to_rust_expr(&raw_name, ety, current_mod, reg, prefix);
                write!(
                    body,
                    " let {raw_name} = iter.next().ok_or_else(|| {prefix}::ComponentError::canon(\"tuple too short\"))?; let t_{i} = {conv};"
                )
                .unwrap();
                vars.push(format!("t_{i}"));
            }
            if vars.len() == 1 {
                write!(body, " ({},) }}", vars[0]).unwrap();
            } else {
                write!(body, " ({}) }}", vars.join(", ")).unwrap();
            }
            body
        }
        ValType::Record(_) | ValType::Variant(_) | ValType::Enum(_) | ValType::Flags(_) => {
            let ty = rust_type_for_val(vt, current_mod, reg);
            format!("<{ty} as TryFrom<{prefix}::ComponentVal>>::try_from({val_expr})?")
        }
        ValType::Own(id) | ValType::Borrow(id) => {
            if reg.resources.contains_key(id) {
                let ty = rust_type_for_val(vt, current_mod, reg);
                format!("<{ty} as TryFrom<{prefix}::ComponentVal>>::try_from({val_expr})?")
            } else {
                format!(
                    "match {val_expr} {{ {prefix}::ComponentVal::Own(h) | {prefix}::ComponentVal::Borrow(h) => if h.table_id != 0 {{ h.table_id }} else {{ h.rep }}, _ => return Err({prefix}::ComponentError::canon(\"expected resource handle\")) }}"
                )
            }
        }
        ValType::Future(_) | ValType::Stream(_) | ValType::ErrorContext => {
            let ty = rust_type_for_val(vt, current_mod, reg);
            format!("<{ty} as TryFrom<{prefix}::ComponentVal>>::try_from({val_expr})?")
        }
    }
}

/// Emits a Rust expression converting `rust_expr` (of Rust type for `vt`) into `{prefix}::ComponentVal`.
fn rust_to_val_expr(rust_expr: &str, vt: &ValType, reg: &TypeRegistry, prefix: &str) -> String {
    match vt {
        ValType::Bool => format!("{prefix}::ComponentVal::Bool({rust_expr})"),
        ValType::S8 => format!("{prefix}::ComponentVal::S8({rust_expr})"),
        ValType::U8 => format!("{prefix}::ComponentVal::U8({rust_expr})"),
        ValType::S16 => format!("{prefix}::ComponentVal::S16({rust_expr})"),
        ValType::U16 => format!("{prefix}::ComponentVal::U16({rust_expr})"),
        ValType::S32 => format!("{prefix}::ComponentVal::S32({rust_expr})"),
        ValType::U32 => format!("{prefix}::ComponentVal::U32({rust_expr})"),
        ValType::S64 => format!("{prefix}::ComponentVal::S64({rust_expr})"),
        ValType::U64 => format!("{prefix}::ComponentVal::U64({rust_expr})"),
        ValType::F32 => format!("{prefix}::ComponentVal::F32({rust_expr})"),
        ValType::F64 => format!("{prefix}::ComponentVal::F64({rust_expr})"),
        ValType::Char => format!("{prefix}::ComponentVal::Char({rust_expr})"),
        ValType::String => format!("{prefix}::ComponentVal::String({rust_expr})"),
        ValType::List(inner) if **inner == ValType::U8 => {
            format!("{prefix}::ComponentVal::bytes(&{rust_expr})")
        }
        ValType::List(inner) => {
            let elem_expr = rust_to_val_expr("item", inner, reg, prefix);
            format!(
                "{prefix}::ComponentVal::List(({rust_expr}).into_iter().map(|item| {elem_expr}).collect())"
            )
        }
        ValType::Option(inner) => {
            let inner_expr = rust_to_val_expr("inner_v", inner, reg, prefix);
            format!(
                "match {rust_expr} {{ None => {prefix}::ComponentVal::none(), Some(inner_v) => {prefix}::ComponentVal::some({inner_expr}) }}"
            )
        }
        ValType::Result { ok, err } => {
            let ok_arm = match ok {
                None => format!("{prefix}::ComponentVal::ok(None)"),
                Some(t) => {
                    let e = rust_to_val_expr("ok_v", t, reg, prefix);
                    format!("{prefix}::ComponentVal::ok(Some({e}))")
                }
            };
            let err_arm = match err {
                None => format!("{prefix}::ComponentVal::err(None)"),
                Some(t) => {
                    let e = rust_to_val_expr("err_v", t, reg, prefix);
                    format!("{prefix}::ComponentVal::err(Some({e}))")
                }
            };
            format!(
                "match {rust_expr} {{ Ok(ok_v) => {{ let _ = &ok_v; {ok_arm} }}, Err(err_v) => {{ let _ = &err_v; {err_arm} }} }}"
            )
        }
        ValType::Tuple(elems) => {
            let mut parts = Vec::with_capacity(elems.len());
            for (i, ety) in elems.iter().enumerate() {
                let elem_expr = rust_to_val_expr(&format!("tup.{i}"), ety, reg, prefix);
                parts.push(elem_expr);
            }
            format!(
                "{{ let tup = {rust_expr}; {prefix}::ComponentVal::Tuple(vec![{}]) }}",
                parts.join(", ")
            )
        }
        ValType::Record(_)
        | ValType::Variant(_)
        | ValType::Enum(_)
        | ValType::Flags(_)
        | ValType::Future(_)
        | ValType::Stream(_)
        | ValType::ErrorContext => {
            format!("{prefix}::ComponentVal::from({rust_expr})")
        }
        ValType::Own(id) => {
            if reg.resources.contains_key(id) {
                format!("({rust_expr}).into_own()")
            } else {
                format!(
                    "{{ let h = {rust_expr}; {prefix}::ComponentVal::Own({prefix}::ResourceHandle::own({prefix}::ResourceTypeId({}), h, h)) }}",
                    reg.deterministic_resource_id(*id)
                )
            }
        }
        ValType::Borrow(id) => {
            if reg.resources.contains_key(id) {
                format!("({rust_expr}).into_borrow()")
            } else {
                format!(
                    "{{ let h = {rust_expr}; {prefix}::ComponentVal::Borrow({prefix}::ResourceHandle::borrow({prefix}::ResourceTypeId({}), h, h)) }}",
                    reg.deterministic_resource_id(*id)
                )
            }
        }
    }
}

fn component_func_type_expr(fty: &ComponentFuncType, reg: &TypeRegistry, prefix: &str) -> String {
    let ctor = if fty.is_async { "new_async" } else { "new" };
    let params: Vec<String> = fty
        .params
        .iter()
        .map(|(name, vt)| format!("({name:?}.to_owned(), {})", valtype_expr(vt, reg, prefix)))
        .collect();
    let result = match &fty.result {
        None => "None".to_owned(),
        Some(vt) => format!("Some({})", valtype_expr(vt, reg, prefix)),
    };
    format!(
        "{prefix}::ComponentFuncType::{ctor}(vec![{}], {result})",
        params.join(", ")
    )
}

fn valtype_expr(vt: &ValType, reg: &TypeRegistry, prefix: &str) -> String {
    match vt {
        ValType::Bool => format!("{prefix}::ValType::Bool"),
        ValType::S8 => format!("{prefix}::ValType::S8"),
        ValType::U8 => format!("{prefix}::ValType::U8"),
        ValType::S16 => format!("{prefix}::ValType::S16"),
        ValType::U16 => format!("{prefix}::ValType::U16"),
        ValType::S32 => format!("{prefix}::ValType::S32"),
        ValType::U32 => format!("{prefix}::ValType::U32"),
        ValType::S64 => format!("{prefix}::ValType::S64"),
        ValType::U64 => format!("{prefix}::ValType::U64"),
        ValType::F32 => format!("{prefix}::ValType::F32"),
        ValType::F64 => format!("{prefix}::ValType::F64"),
        ValType::Char => format!("{prefix}::ValType::Char"),
        ValType::String => format!("{prefix}::ValType::String"),
        ValType::List(inner) => {
            format!(
                "{prefix}::ValType::list({})",
                valtype_expr(inner, reg, prefix)
            )
        }
        ValType::Option(inner) => {
            format!(
                "{prefix}::ValType::option({})",
                valtype_expr(inner, reg, prefix)
            )
        }
        ValType::Result { ok, err } => {
            let ok_s = ok.as_deref().map_or_else(
                || "None".to_owned(),
                |t| format!("Some({})", valtype_expr(t, reg, prefix)),
            );
            let err_s = err.as_deref().map_or_else(
                || "None".to_owned(),
                |t| format!("Some({})", valtype_expr(t, reg, prefix)),
            );
            format!("{prefix}::ValType::result({ok_s}, {err_s})")
        }
        ValType::Record(fields) => {
            let parts: Vec<String> = fields
                .iter()
                .map(|(n, t)| format!("({n:?}.to_owned(), {})", valtype_expr(t, reg, prefix)))
                .collect();
            format!("{prefix}::ValType::Record(vec![{}])", parts.join(", "))
        }
        ValType::Tuple(elems) => {
            let parts: Vec<String> = elems.iter().map(|t| valtype_expr(t, reg, prefix)).collect();
            format!("{prefix}::ValType::Tuple(vec![{}])", parts.join(", "))
        }
        ValType::Flags(labels) => {
            let parts: Vec<String> = labels.iter().map(|l| format!("{l:?}.to_owned()")).collect();
            format!("{prefix}::ValType::Flags(vec![{}])", parts.join(", "))
        }
        ValType::Enum(cases) => {
            let parts: Vec<String> = cases.iter().map(|c| format!("{c:?}.to_owned()")).collect();
            format!("{prefix}::ValType::Enum(vec![{}])", parts.join(", "))
        }
        ValType::Variant(cases) => {
            let parts: Vec<String> = cases
                .iter()
                .map(|VariantCase { name, ty }| {
                    let ty_s = ty.as_ref().map_or_else(
                        || "None".to_owned(),
                        |t| format!("Some({})", valtype_expr(t, reg, prefix)),
                    );
                    format!("{prefix}::VariantCase {{ name: {name:?}.to_owned(), ty: {ty_s} }}")
                })
                .collect();
            format!("{prefix}::ValType::Variant(vec![{}])", parts.join(", "))
        }
        ValType::Own(id) => {
            format!(
                "{prefix}::ValType::Own({prefix}::ResourceTypeId({}))",
                reg.deterministic_resource_id(*id)
            )
        }
        ValType::Borrow(id) => format!(
            "{prefix}::ValType::Borrow({prefix}::ResourceTypeId({}))",
            reg.deterministic_resource_id(*id)
        ),
        ValType::Future(inner) => {
            let s = inner.as_deref().map_or_else(
                || "None".to_owned(),
                |t| format!("Some({})", valtype_expr(t, reg, prefix)),
            );
            format!("{prefix}::ValType::future({s})")
        }
        ValType::Stream(inner) => {
            let s = inner.as_deref().map_or_else(
                || "None".to_owned(),
                |t| format!("Some({})", valtype_expr(t, reg, prefix)),
            );
            format!("{prefix}::ValType::stream({s})")
        }
        ValType::ErrorContext => format!("{prefix}::ValType::ErrorContext"),
    }
}
