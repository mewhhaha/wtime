//! Component Model host linker ([`ComponentLinker`], [`HostInstance`], [`HostCallContext`]).

use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};

use wtime_runtime::{Engine, Module, Store};

use crate::instance::{Component, ComponentInstance, instantiate_with_linker};
use crate::resource::{ResourceDestructor, ResourceTable, fresh_resource_type_id};
use crate::types::{
    ComponentError, ComponentFuncType, ComponentLimits, ComponentResult, ComponentType,
    ResourceTypeId, ValType,
};
use crate::value::ComponentVal;

/// Context passed to every host component function registered on a [`ComponentLinker`].
pub struct HostCallContext<'a> {
    store: &'a mut Store,
    resources: &'a Arc<Mutex<ResourceTable>>,
}

impl<'a> HostCallContext<'a> {
    /// Creates a new [`HostCallContext`] from an active [`Store`] and shared [`ResourceTable`].
    pub fn new(store: &'a mut Store, resources: &'a Arc<Mutex<ResourceTable>>) -> Self {
        Self { store, resources }
    }

    /// Returns mutable access to the active core WebAssembly [`Store`].
    pub fn store(&mut self) -> &mut Store {
        self.store
    }

    /// Returns the shared handle to the component's [`ResourceTable`].
    pub fn resources(&self) -> &Arc<Mutex<ResourceTable>> {
        self.resources
    }

    /// Runs `f` with an exclusive lock on the component's [`ResourceTable`].
    pub fn with_resources<R>(
        &self,
        f: impl FnOnce(&mut ResourceTable) -> ComponentResult<R>,
    ) -> ComponentResult<R> {
        let mut guard = self
            .resources
            .lock()
            .map_err(|_| ComponentError::resource("resource table lock poisoned"))?;
        f(&mut guard)
    }
}

/// Type-erased host callback for a Component Model function.
pub type HostCallback = Arc<
    dyn Fn(&mut HostCallContext<'_>, &[ComponentVal]) -> ComponentResult<Option<ComponentVal>>
        + Send
        + Sync,
>;

/// A host-implemented Component Model function with its resolved [`ComponentFuncType`].
#[derive(Clone)]
pub struct HostFunc {
    /// Component function signature.
    pub ty: ComponentFuncType,
    /// Host callback invoked with lifted [`ComponentVal`] arguments.
    pub callback: HostCallback,
}

impl HostFunc {
    /// Creates a new [`HostFunc`] from a signature and closure.
    pub fn new<F>(ty: ComponentFuncType, callback: F) -> Self
    where
        F: Fn(&mut HostCallContext<'_>, &[ComponentVal]) -> ComponentResult<Option<ComponentVal>>
            + Send
            + Sync
            + 'static,
    {
        Self {
            ty,
            callback: Arc::new(callback),
        }
    }
}

/// Host-provided resource type registration (nominal ID + destructor).
#[derive(Clone)]
pub struct HostResource {
    /// Nominal resource type ID.
    pub type_id: ResourceTypeId,
    /// Optional debug name.
    pub name: String,
    /// Destructor called when owned handles of this resource are dropped.
    pub dtor: ResourceDestructor,
}

/// Host-provided component instance (typically a WIT interface such as `wasi:io/streams@0.2.0`).
#[derive(Clone, Default)]
pub struct HostInstance {
    /// Exported host functions by name.
    pub(crate) funcs: BTreeMap<String, HostFunc>,
    /// Exported resource types by name.
    pub(crate) resources: BTreeMap<String, HostResource>,
    /// Exported defined/other component types by name.
    pub(crate) types: BTreeMap<String, ComponentType>,
    /// Exported nested instances by name.
    pub(crate) instances: BTreeMap<String, HostInstance>,
}

impl HostInstance {
    /// Creates an empty [`HostInstance`].
    pub fn new() -> Self {
        Self::default()
    }

    /// Registers a host function export on this instance.
    pub fn func<F>(
        &mut self,
        name: impl Into<String>,
        ty: ComponentFuncType,
        callback: F,
    ) -> ComponentResult<&mut Self>
    where
        F: Fn(&mut HostCallContext<'_>, &[ComponentVal]) -> ComponentResult<Option<ComponentVal>>
            + Send
            + Sync
            + 'static,
    {
        let name = name.into();
        if self.funcs.contains_key(&name) {
            return Err(ComponentError::link(format!(
                "duplicate host instance function '{name}'"
            )));
        }
        self.funcs.insert(name, HostFunc::new(ty, callback));
        Ok(self)
    }

    /// Registers a host resource export using an explicit [`ResourceTypeId`] (enabling cross-interface sharing).
    pub fn resource(
        &mut self,
        name: impl Into<String>,
        type_id: ResourceTypeId,
        dtor: ResourceDestructor,
    ) -> ComponentResult<&mut Self> {
        let name = name.into();
        if self.resources.contains_key(&name) {
            return Err(ComponentError::link(format!(
                "duplicate host instance resource '{name}'"
            )));
        }
        self.resources.insert(
            name.clone(),
            HostResource {
                type_id,
                name,
                dtor,
            },
        );
        Ok(self)
    }

    /// Allocates a fresh [`ResourceTypeId`], registers it on this instance, and returns the ID.
    pub fn define_resource(
        &mut self,
        name: impl Into<String>,
        dtor: ResourceDestructor,
    ) -> ComponentResult<ResourceTypeId> {
        let id = fresh_resource_type_id();
        self.resource(name, id, dtor)?;
        Ok(id)
    }

    /// Registers a named component type export on this instance.
    pub fn ty(&mut self, name: impl Into<String>, ty: ComponentType) -> &mut Self {
        self.types.insert(name.into(), ty);
        self
    }

    /// Returns a mutable reference to a nested host instance, creating it if absent.
    pub fn instance(&mut self, name: impl Into<String>) -> &mut HostInstance {
        self.instances.entry(name.into()).or_default()
    }

    pub(crate) fn collect_resources(&self, out: &mut Vec<HostResource>) {
        for r in self.resources.values() {
            out.push(r.clone());
        }
        for sub in self.instances.values() {
            sub.collect_resources(out);
        }
    }
}

/// Registry of host functions, interfaces, resources, and core modules used to instantiate [`Component`]s.
#[derive(Clone)]
pub struct ComponentLinker {
    pub(crate) engine: Engine,
    pub(crate) limits: ComponentLimits,
    pub(crate) funcs: BTreeMap<String, HostFunc>,
    pub(crate) instances: BTreeMap<String, HostInstance>,
    pub(crate) resources: BTreeMap<String, HostResource>,
    pub(crate) types: BTreeMap<String, ComponentType>,
    pub(crate) core_modules: BTreeMap<String, Module>,
}

impl ComponentLinker {
    /// Creates an empty [`ComponentLinker`] bound to `engine`.
    pub fn new(engine: &Engine) -> Self {
        Self {
            engine: engine.clone(),
            limits: ComponentLimits::default(),
            funcs: BTreeMap::new(),
            instances: BTreeMap::new(),
            resources: BTreeMap::new(),
            types: BTreeMap::new(),
            core_modules: BTreeMap::new(),
        }
    }

    /// Returns the underlying [`Engine`] bound to this linker.
    pub fn engine(&self) -> &Engine {
        &self.engine
    }

    /// Overrides the [`ComponentLimits`] enforced during instantiation and Canonical ABI execution.
    pub fn with_limits(mut self, limits: ComponentLimits) -> Self {
        self.limits = limits;
        self
    }

    /// Registers a top-level host component function import.
    pub fn func<F>(
        &mut self,
        name: impl Into<String>,
        ty: ComponentFuncType,
        callback: F,
    ) -> ComponentResult<&mut Self>
    where
        F: Fn(&mut HostCallContext<'_>, &[ComponentVal]) -> ComponentResult<Option<ComponentVal>>
            + Send
            + Sync
            + 'static,
    {
        let name = name.into();
        if self.funcs.contains_key(&name) {
            return Err(ComponentError::link(format!(
                "duplicate linker function '{name}'"
            )));
        }
        self.funcs.insert(name, HostFunc::new(ty, callback));
        Ok(self)
    }

    /// Returns a mutable reference to a named host interface/instance, creating it if absent.
    pub fn instance(&mut self, name: impl Into<String>) -> &mut HostInstance {
        self.instances.entry(name.into()).or_default()
    }

    /// Registers a top-level host resource type import with an explicit [`ResourceTypeId`].
    pub fn resource(
        &mut self,
        name: impl Into<String>,
        type_id: ResourceTypeId,
        dtor: ResourceDestructor,
    ) -> ComponentResult<&mut Self> {
        let name = name.into();
        if self.resources.contains_key(&name) {
            return Err(ComponentError::link(format!(
                "duplicate linker resource '{name}'"
            )));
        }
        self.resources.insert(
            name.clone(),
            HostResource {
                type_id,
                name,
                dtor,
            },
        );
        Ok(self)
    }

    /// Allocates a fresh [`ResourceTypeId`], registers it as a top-level resource import, and returns it.
    pub fn define_resource(
        &mut self,
        name: impl Into<String>,
        dtor: ResourceDestructor,
    ) -> ComponentResult<ResourceTypeId> {
        let id = fresh_resource_type_id();
        self.resource(name, id, dtor)?;
        Ok(id)
    }

    /// Registers a top-level named component type import.
    pub fn ty(&mut self, name: impl Into<String>, ty: ComponentType) -> &mut Self {
        self.types.insert(name.into(), ty);
        self
    }

    /// Registers a pre-compiled core WebAssembly [`Module`] import.
    pub fn core_module(
        &mut self,
        name: impl Into<String>,
        module: Module,
    ) -> ComponentResult<&mut Self> {
        let name = name.into();
        if self.core_modules.contains_key(&name) {
            return Err(ComponentError::link(format!(
                "duplicate linker core module '{name}'"
            )));
        }
        self.core_modules.insert(name, module);
        Ok(self)
    }

    /// Instantiates a validated [`Component`] into `store`, resolving all imports from this linker.
    pub fn instantiate(
        &self,
        store: &mut Store,
        component: &Component,
    ) -> ComponentResult<ComponentInstance> {
        instantiate_with_linker(self, store, component)
    }

    pub(crate) fn collect_all_resources(&self) -> Vec<HostResource> {
        let mut out = Vec::new();
        for r in self.resources.values() {
            out.push(r.clone());
        }
        for inst in self.instances.values() {
            inst.collect_resources(&mut out);
        }
        out
    }
}

/// Checks structural compatibility between an actual and expected [`ValType`].
pub(crate) fn val_types_compatible(actual: &ValType, expected: &ValType) -> bool {
    match (actual, expected) {
        (ValType::Record(a), ValType::Record(b)) => {
            a.len() == b.len()
                && a.iter()
                    .zip(b.iter())
                    .all(|((na, ta), (nb, tb))| na == nb && val_types_compatible(ta, tb))
        }
        (ValType::Tuple(a), ValType::Tuple(b)) => {
            a.len() == b.len()
                && a.iter()
                    .zip(b.iter())
                    .all(|(ta, tb)| val_types_compatible(ta, tb))
        }
        (ValType::List(a), ValType::List(b)) => val_types_compatible(a, b),
        (ValType::Option(a), ValType::Option(b)) => val_types_compatible(a, b),
        (
            ValType::Result {
                ok: ok_a,
                err: err_a,
            },
            ValType::Result {
                ok: ok_b,
                err: err_b,
            },
        ) => {
            opt_val_compatible(ok_a.as_deref(), ok_b.as_deref())
                && opt_val_compatible(err_a.as_deref(), err_b.as_deref())
        }
        (ValType::Variant(a), ValType::Variant(b)) => {
            a.len() == b.len()
                && a.iter().zip(b.iter()).all(|(ca, cb)| {
                    ca.name == cb.name && opt_val_compatible(ca.ty.as_ref(), cb.ty.as_ref())
                })
        }
        (ValType::Enum(a), ValType::Enum(b)) => a == b,
        (ValType::Flags(a), ValType::Flags(b)) => a == b,
        (ValType::Future(a), ValType::Future(b)) | (ValType::Stream(a), ValType::Stream(b)) => {
            opt_val_compatible(a.as_deref(), b.as_deref())
        }
        _ => actual == expected,
    }
}

fn opt_val_compatible(a: Option<&ValType>, b: Option<&ValType>) -> bool {
    match (a, b) {
        (None, None) => true,
        (Some(ta), Some(tb)) => val_types_compatible(ta, tb),
        _ => false,
    }
}

/// Checks structural compatibility between two [`ComponentFuncType`]s (ignoring parameter names).
pub(crate) fn func_types_compatible(
    actual: &ComponentFuncType,
    expected: &ComponentFuncType,
) -> bool {
    actual.is_async == expected.is_async
        && actual.params.len() == expected.params.len()
        && actual
            .params
            .iter()
            .zip(expected.params.iter())
            .all(|((_, ta), (_, tb))| val_types_compatible(ta, tb))
        && opt_val_compatible(actual.result.as_ref(), expected.result.as_ref())
}

// -----------------------------------------------------------------------------
// Component Model SemVer Interface Resolution
// -----------------------------------------------------------------------------

/// Parsed Component Model SemVer 2.0.0 version (`MAJOR.MINOR.PATCH[-prerelease][+build]`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SemVer<'a> {
    /// Major version number as a validated canonical decimal string (no leading zeroes except `"0"`).
    pub major: &'a str,
    /// Minor version number as a validated canonical decimal string (no leading zeroes except `"0"`).
    pub minor: &'a str,
    /// Patch version number as a validated canonical decimal string (no leading zeroes except `"0"`).
    pub patch: &'a str,
    /// Optional pre-release tag (without leading `-`).
    pub pre: Option<&'a str>,
    /// Optional build metadata (without leading `+`).
    pub build: Option<&'a str>,
}

fn valid_semver_num(s: &str) -> bool {
    !s.is_empty() && !(s.len() > 1 && s.starts_with('0')) && s.bytes().all(|b| b.is_ascii_digit())
}

fn cmp_semver_num(a: &str, b: &str) -> std::cmp::Ordering {
    a.len().cmp(&b.len()).then_with(|| a.cmp(b))
}

fn cmp_semver_prerelease(a: &str, b: &str) -> std::cmp::Ordering {
    let mut iter_a = a.split('.');
    let mut iter_b = b.split('.');
    loop {
        match (iter_a.next(), iter_b.next()) {
            (None, None) => return std::cmp::Ordering::Equal,
            (None, Some(_)) => return std::cmp::Ordering::Less,
            (Some(_), None) => return std::cmp::Ordering::Greater,
            (Some(ia), Some(ib)) => {
                let a_num = ia.bytes().all(|c| c.is_ascii_digit());
                let b_num = ib.bytes().all(|c| c.is_ascii_digit());
                let ord = match (a_num, b_num) {
                    (true, true) => cmp_semver_num(ia, ib),
                    (true, false) => std::cmp::Ordering::Less,
                    (false, true) => std::cmp::Ordering::Greater,
                    (false, false) => ia.cmp(ib),
                };
                if ord != std::cmp::Ordering::Equal {
                    return ord;
                }
            }
        }
    }
}

fn valid_prerelease(pre: &str) -> bool {
    if pre.is_empty() {
        return false;
    }
    pre.split('.').all(|ident| {
        if ident.is_empty()
            || !ident
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b == b'-')
        {
            return false;
        }
        let all_digits = ident.bytes().all(|b| b.is_ascii_digit());
        !(all_digits && ident.len() > 1 && ident.starts_with('0'))
    })
}

fn valid_build_metadata(build: &str) -> bool {
    if build.is_empty() {
        return false;
    }
    build.split('.').all(|ident| {
        !ident.is_empty()
            && ident
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b == b'-')
    })
}

impl<'a> SemVer<'a> {
    /// Parses a strict SemVer 2.0.0 version string (`MAJOR.MINOR.PATCH[-pre][+build]`).
    pub fn parse(s: &'a str) -> Option<Self> {
        let (without_build, build) = match s.split_once('+') {
            Some((rest, b)) => {
                if !valid_build_metadata(b) {
                    return None;
                }
                (rest, Some(b))
            }
            None => (s, None),
        };
        let (core, pre) = match without_build.split_once('-') {
            Some((c, p)) => {
                if !valid_prerelease(p) {
                    return None;
                }
                (c, Some(p))
            }
            None => (without_build, None),
        };
        let mut parts = core.split('.');
        let major = parts.next()?;
        let minor = parts.next()?;
        let patch = parts.next()?;
        if parts.next().is_some()
            || !valid_semver_num(major)
            || !valid_semver_num(minor)
            || !valid_semver_num(patch)
        {
            return None;
        }
        Some(Self {
            major,
            minor,
            patch,
            pre,
            build,
        })
    }

    /// Compares `(major, minor, patch)` numerically without fixed-width integer overflow.
    pub fn cmp_core_version(&self, other: &Self) -> std::cmp::Ordering {
        cmp_semver_num(self.major, other.major)
            .then_with(|| cmp_semver_num(self.minor, other.minor))
            .then_with(|| cmp_semver_num(self.patch, other.patch))
    }

    /// Compares full SemVer 2.0.0 precedence (`MAJOR.MINOR.PATCH` followed by prerelease
    /// identifiers per SemVer 2.0.0 Section 11; build metadata is ignored).
    pub fn cmp_precedence(&self, other: &Self) -> std::cmp::Ordering {
        self.cmp_core_version(other)
            .then_with(|| match (self.pre, other.pre) {
                (None, None) => std::cmp::Ordering::Equal,
                (None, Some(_)) => std::cmp::Ordering::Greater,
                (Some(_), None) => std::cmp::Ordering::Less,
                (Some(a), Some(b)) => cmp_semver_prerelease(a, b),
            })
    }

    /// Compares full SemVer 2.0.0 precedence with a deterministic lexical tie-breaker on
    /// build metadata when precedence is otherwise equal.
    pub fn cmp_precedence_deterministic(&self, other: &Self) -> std::cmp::Ordering {
        self.cmp_precedence(other)
            .then_with(|| self.build.cmp(&other.build))
    }

    /// Returns `true` if `self` and `other` belong to the same Component Model SemVer
    /// compatibility range:
    /// - `X.Y.Z` (`X >= 1`) matches `X.*.*`
    /// - `0.Y.Z` (`Y >= 1`) matches `0.Y.*`
    /// - `0.0.Z` matches only exact `0.0.Z`
    /// - Pre-release versions match only exact `(major, minor, patch, pre)`.
    pub fn is_compatible_with(&self, other: &Self) -> bool {
        if self.pre.is_some() || other.pre.is_some() {
            return self.major == other.major
                && self.minor == other.minor
                && self.patch == other.patch
                && self.pre == other.pre;
        }
        if self.major != "0" {
            self.major == other.major
        } else if self.minor != "0" {
            other.major == "0" && self.minor == other.minor
        } else {
            other.major == "0" && other.minor == "0" && self.patch == other.patch
        }
    }
}

/// Splits a versioned Component Model interface name (`ns:pkg/iface@MAJOR.MINOR.PATCH...`) into
/// its unversioned prefix and parsed [`SemVer`].
///
/// Returns `None` for unversioned names or malformed SemVer suffixes.
pub fn split_versioned_interface(name: &str) -> Option<(&str, SemVer<'_>)> {
    let (prefix, ver_str) = name.split_once('@')?;
    if prefix.is_empty() {
        return None;
    }
    let ver = SemVer::parse(ver_str)?;
    Some((prefix, ver))
}

/// Returns `true` if two Component Model interface names match either identically or via
/// SemVer-compatible versions sharing the exact same `ns:pkg/iface` prefix.
pub fn semver_interfaces_compatible(requested: &str, candidate: &str) -> bool {
    if requested == candidate {
        return true;
    }
    let (Some((req_prefix, req_ver)), Some((cand_prefix, cand_ver))) = (
        split_versioned_interface(requested),
        split_versioned_interface(candidate),
    ) else {
        return false;
    };
    req_prefix == cand_prefix && req_ver.is_compatible_with(&cand_ver)
}

/// Looks up `name` in `map` using exact match first, then falling back to the highest
/// SemVer-compatible registered interface whose value satisfies `predicate`.
///
/// Unversioned names only match exact keys and never fall back to versioned entries (and vice
/// versa).
pub fn lookup_semver_compatible_by<'a, V>(
    map: &'a BTreeMap<String, V>,
    name: &str,
    mut predicate: impl FnMut(&V) -> bool,
) -> Option<(&'a str, &'a V)> {
    if let Some((k, v)) = map.get_key_value(name)
        && predicate(v)
    {
        return Some((k.as_str(), v));
    }
    let (req_prefix, req_ver) = split_versioned_interface(name)?;
    let search_prefix = &name[..req_prefix.len() + 1];
    let mut best: Option<(SemVer<'a>, &'a str, &'a V)> = None;
    for (k, v) in map.range::<str, _>((
        std::ops::Bound::Included(search_prefix),
        std::ops::Bound::Unbounded,
    )) {
        if !k.starts_with(search_prefix) {
            break;
        }
        if !predicate(v) {
            continue;
        }
        let Some((cand_prefix, cand_ver)) = split_versioned_interface(k) else {
            continue;
        };
        if cand_prefix != req_prefix || !req_ver.is_compatible_with(&cand_ver) {
            continue;
        }
        let is_higher = match &best {
            None => true,
            Some((best_ver, best_k, _)) => {
                cand_ver
                    .cmp_precedence_deterministic(best_ver)
                    .then_with(|| k.as_str().cmp(*best_k))
                    == std::cmp::Ordering::Greater
            }
        };
        if is_higher {
            best = Some((cand_ver, k.as_str(), v));
        }
    }
    best.map(|(_, k, v)| (k, v))
}

/// Looks up `name` in `map` using exact match first, then falling back to the highest
/// SemVer-compatible registered key.
pub fn lookup_semver_compatible<'a, V>(
    map: &'a BTreeMap<String, V>,
    name: &str,
) -> Option<(&'a str, &'a V)> {
    lookup_semver_compatible_by(map, name, |_| true)
}

#[cfg(test)]
mod semver_tests {
    use super::*;

    #[test]
    fn semver_compatibility_rules() {
        assert!(semver_interfaces_compatible(
            "wasi:io/poll@0.2.12",
            "wasi:io/poll@0.2.0"
        ));
        assert!(semver_interfaces_compatible(
            "wasi:io/poll@0.2.0",
            "wasi:io/poll@0.2.12"
        ));
        assert!(semver_interfaces_compatible(
            "demo:math/ops@1.0.0",
            "demo:math/ops@1.9.4"
        ));
        assert!(semver_interfaces_compatible(
            "demo:math/ops@1.9.4",
            "demo:math/ops@1.0.0"
        ));
        assert!(semver_interfaces_compatible(
            "demo:math/ops@0.0.1",
            "demo:math/ops@0.0.1"
        ));
        assert!(semver_interfaces_compatible(
            "wasi:clocks/monotonic-clock@0.3.0-rc-2026-03-15",
            "wasi:clocks/monotonic-clock@0.3.0-rc-2026-03-15"
        ));

        // Incompatible ranges MUST be rejected.
        assert!(!semver_interfaces_compatible(
            "wasi:io/poll@0.2.0",
            "wasi:io/poll@0.3.0"
        ));
        assert!(!semver_interfaces_compatible(
            "wasi:io/poll@0.2.0",
            "wasi:io/poll@1.0.0"
        ));
        assert!(!semver_interfaces_compatible(
            "demo:math/ops@1.0.0",
            "demo:math/ops@2.0.0"
        ));
        assert!(!semver_interfaces_compatible(
            "demo:math/ops@0.0.1",
            "demo:math/ops@0.0.2"
        ));
        assert!(!semver_interfaces_compatible(
            "wasi:io/poll@0.2.0",
            "wasi:io/poll@0.2.0-rc.1"
        ));
        assert!(!semver_interfaces_compatible(
            "wasi:clocks/monotonic-clock@0.3.0-rc-2026-03-15",
            "wasi:clocks/monotonic-clock@0.3.0-rc-2026-03-16"
        ));
        // Unversioned never matches versioned and vice versa.
        assert!(!semver_interfaces_compatible(
            "wasi:io/poll",
            "wasi:io/poll@0.2.0"
        ));
        assert!(!semver_interfaces_compatible(
            "wasi:io/poll@0.2.0",
            "wasi:io/poll"
        ));
        // Different interface prefix never matches.
        assert!(!semver_interfaces_compatible(
            "wasi:io/poll@0.2.0",
            "wasi:io/streams@0.2.0"
        ));
    }

    #[test]
    fn semver_full_prerelease_precedence_and_build_tiebreaker() {
        let ordered = [
            "1.0.0-1",
            "1.0.0-alpha",
            "1.0.0-alpha.1",
            "1.0.0-alpha.2",
            "1.0.0-alpha.10",
            "1.0.0-alpha.beta",
            "1.0.0-beta",
            "1.0.0-beta.2",
            "1.0.0-beta.11",
            "1.0.0-rc.1",
            "1.0.0",
        ];
        for pair in ordered.windows(2) {
            let lo = SemVer::parse(pair[0]).expect("valid semver");
            let hi = SemVer::parse(pair[1]).expect("valid semver");
            assert_eq!(
                lo.cmp_precedence(&hi),
                std::cmp::Ordering::Less,
                "expected {} < {}",
                pair[0],
                pair[1]
            );
            assert_eq!(
                hi.cmp_precedence(&lo),
                std::cmp::Ordering::Greater,
                "expected {} > {}",
                pair[1],
                pair[0]
            );
        }

        let b1 = SemVer::parse("1.2.3+build.1").unwrap();
        let b2 = SemVer::parse("1.2.3+build.2").unwrap();
        assert_eq!(b1.cmp_precedence(&b2), std::cmp::Ordering::Equal);
        assert_eq!(
            b1.cmp_precedence_deterministic(&b2),
            std::cmp::Ordering::Less
        );
    }

    #[test]
    fn semver_lookup_prefers_exact_then_highest_compatible() {
        let mut map = BTreeMap::new();
        map.insert("wasi:io/poll@0.2.0".to_owned(), 20);
        map.insert("wasi:io/poll@0.2.12".to_owned(), 212);
        map.insert("wasi:io/poll@0.2.5".to_owned(), 25);
        map.insert("wasi:io/poll@0.3.0".to_owned(), 30);
        map.insert("wasi:io/poll@1.0.0".to_owned(), 100);
        map.insert("wasi:io/poll@1.4.2".to_owned(), 142);
        map.insert("wasi:io/poll@2.0.0".to_owned(), 200);

        // Exact match wins over higher compatible versions.
        assert_eq!(
            lookup_semver_compatible(&map, "wasi:io/poll@0.2.5"),
            Some(("wasi:io/poll@0.2.5", &25))
        );
        // Non-exact 0.2.x selects highest compatible 0.2.12 (NOT 0.3.0 or 1.x).
        assert_eq!(
            lookup_semver_compatible(&map, "wasi:io/poll@0.2.8"),
            Some(("wasi:io/poll@0.2.12", &212))
        );
        // Non-exact 1.x selects highest compatible 1.4.2 (NOT 2.0.0).
        assert_eq!(
            lookup_semver_compatible(&map, "wasi:io/poll@1.1.0"),
            Some(("wasi:io/poll@1.4.2", &142))
        );
        // Unregistered incompatible minor/major returns None.
        assert_eq!(lookup_semver_compatible(&map, "wasi:io/poll@0.4.0"), None);
        assert_eq!(lookup_semver_compatible(&map, "wasi:io/poll@3.0.0"), None);
        assert_eq!(lookup_semver_compatible(&map, "wasi:io/poll"), None);
    }

    fn push_leb(out: &mut Vec<u8>, mut v: u32) {
        loop {
            let b = (v & 0x7f) as u8;
            v >>= 7;
            if v == 0 {
                out.push(b);
                break;
            }
            out.push(b | 0x80);
        }
    }

    fn push_str(out: &mut Vec<u8>, s: &str) {
        push_leb(out, s.len() as u32);
        out.extend_from_slice(s.as_bytes());
    }

    fn push_sec(out: &mut Vec<u8>, id: u8, payload: &[u8]) {
        out.push(id);
        push_leb(out, payload.len() as u32);
        out.extend_from_slice(payload);
    }

    fn build_interp_semver_comp(import_iface: &str, export_iface: &str) -> Vec<u8> {
        let mut core = vec![0x00, 0x61, 0x73, 0x6d, 0x01, 0x00, 0x00, 0x00];
        push_sec(&mut core, 1, &[1, 0x60, 2, 0x7f, 0x7f, 1, 0x7f]);
        {
            let mut p = vec![1];
            push_str(&mut p, "env");
            push_str(&mut p, "add");
            p.push(0x00);
            p.push(0x00);
            push_sec(&mut core, 2, &p);
        }
        push_sec(&mut core, 3, &[1, 0]);
        {
            let mut p = vec![1];
            push_str(&mut p, "compute");
            p.push(0x00);
            p.push(0x01);
            push_sec(&mut core, 7, &p);
        }
        {
            let body = vec![0x00, 0x20, 0x00, 0x20, 0x01, 0x10, 0x00, 0x0b];
            let mut p = vec![1];
            push_leb(&mut p, body.len() as u32);
            p.extend_from_slice(&body);
            push_sec(&mut core, 10, &p);
        }

        let mut comp = crate::binary::COMPONENT_HEADER.to_vec();
        {
            let mut p = Vec::new();
            push_leb(&mut p, 2);
            p.push(0x42);
            push_leb(&mut p, 2);
            p.push(0x01);
            p.push(0x40);
            push_leb(&mut p, 2);
            push_str(&mut p, "a");
            p.push(0x79);
            push_str(&mut p, "b");
            p.push(0x79);
            p.push(0x00);
            p.push(0x79);
            p.push(0x04);
            p.push(0x00);
            push_str(&mut p, "add");
            p.push(0x01);
            push_leb(&mut p, 0);
            p.push(0x40);
            push_leb(&mut p, 2);
            push_str(&mut p, "a");
            p.push(0x79);
            push_str(&mut p, "b");
            p.push(0x79);
            p.push(0x00);
            p.push(0x79);
            push_sec(&mut comp, 7, &p);
        }
        {
            let mut p = Vec::new();
            push_leb(&mut p, 1);
            p.push(0x00);
            push_str(&mut p, import_iface);
            p.push(0x05);
            push_leb(&mut p, 0);
            push_sec(&mut comp, 10, &p);
        }
        {
            let mut p = Vec::new();
            push_leb(&mut p, 1);
            p.push(0x01);
            p.push(0x00);
            push_leb(&mut p, 0);
            push_str(&mut p, "add");
            push_sec(&mut comp, 6, &p);
        }
        {
            let mut p = Vec::new();
            push_leb(&mut p, 1);
            p.push(0x01);
            p.push(0x00);
            push_leb(&mut p, 0);
            push_leb(&mut p, 0);
            push_sec(&mut comp, 8, &p);
        }
        push_sec(&mut comp, 1, &core);
        {
            let mut p = Vec::new();
            push_leb(&mut p, 2);
            p.push(0x01);
            push_leb(&mut p, 1);
            push_str(&mut p, "add");
            p.push(0x00);
            push_leb(&mut p, 0);
            p.push(0x00);
            push_leb(&mut p, 0);
            push_leb(&mut p, 1);
            push_str(&mut p, "env");
            p.push(0x12);
            push_leb(&mut p, 0);
            push_sec(&mut comp, 2, &p);
        }
        {
            let mut p = Vec::new();
            push_leb(&mut p, 1);
            p.push(0x00);
            p.push(0x00);
            p.push(0x01);
            push_leb(&mut p, 1);
            push_str(&mut p, "compute");
            push_sec(&mut comp, 6, &p);
        }
        {
            let mut p = Vec::new();
            push_leb(&mut p, 1);
            p.push(0x00);
            p.push(0x00);
            push_leb(&mut p, 1);
            push_leb(&mut p, 0);
            push_leb(&mut p, 1);
            push_sec(&mut comp, 8, &p);
        }
        {
            let mut p = Vec::new();
            push_leb(&mut p, 1);
            p.push(0x01);
            push_leb(&mut p, 1);
            p.push(0x00);
            push_str(&mut p, "compute");
            p.push(0x01);
            push_leb(&mut p, 1);
            push_sec(&mut comp, 5, &p);
        }
        {
            let mut p = Vec::new();
            push_leb(&mut p, 1);
            p.push(0x00);
            push_str(&mut p, export_iface);
            p.push(0x05);
            push_leb(&mut p, 1);
            p.push(0x00);
            push_sec(&mut comp, 11, &p);
        }
        comp
    }

    #[test]
    fn interpreter_linker_and_instance_semver_resolution() {
        let engine = Engine::new(wtime_runtime::Config::default()).unwrap();
        let mut linker = ComponentLinker::new(&engine);
        let add_ty = ComponentFuncType::new(
            vec![("a".into(), ValType::U32), ("b".into(), ValType::U32)],
            Some(ValType::U32),
        );
        linker
            .instance("demo:calc/ops@0.2.0")
            .func("add", add_ty, |_ctx, args| {
                let (ComponentVal::U32(a), ComponentVal::U32(b)) = (&args[0], &args[1]) else {
                    unreachable!();
                };
                Ok(Some(ComponentVal::U32(a + b)))
            })
            .unwrap();

        let ok_comp = Component::from_binary(&build_interp_semver_comp(
            "demo:calc/ops@0.2.12",
            "demo:calc/out@0.2.12",
        ))
        .unwrap();
        let mut store = Store::new(&engine);
        let inst = linker.instantiate(&mut store, &ok_comp).unwrap();
        assert_eq!(
            inst.call_interface(
                &mut store,
                "demo:calc/out@0.2.0",
                "compute",
                &[ComponentVal::U32(19), ComponentVal::U32(23)],
            )
            .unwrap(),
            Some(ComponentVal::U32(42))
        );
        assert!(
            inst.get_interface_func("demo:calc/out@0.3.0", "compute")
                .is_err()
        );

        let bad_comp = Component::from_binary(&build_interp_semver_comp(
            "demo:calc/ops@0.3.0",
            "demo:calc/out@0.3.0",
        ))
        .unwrap();
        assert!(linker.instantiate(&mut store, &bad_comp).is_err());
    }

    #[test]
    fn semver_numeric_fields_above_u64_max() {
        // u64::MAX == 18446744073709551615; u64::MAX + 1 == 18446744073709551616
        let max_u64 = "18446744073709551615";
        let above_u64 = "18446744073709551616";
        let huge = "99999999999999999999999999999";

        assert!(semver_interfaces_compatible(
            &format!("demo:big/ops@0.2.{above_u64}"),
            "demo:big/ops@0.2.0"
        ));
        assert!(semver_interfaces_compatible(
            &format!("demo:big/ops@{above_u64}.0.0"),
            &format!("demo:big/ops@{above_u64}.{huge}.1")
        ));
        assert!(!semver_interfaces_compatible(
            &format!("demo:big/ops@{above_u64}.0.0"),
            &format!("demo:big/ops@{max_u64}.0.0")
        ));
        assert!(semver_interfaces_compatible(
            &format!("demo:big/ops@0.0.{above_u64}"),
            &format!("demo:big/ops@0.0.{above_u64}")
        ));
        assert!(!semver_interfaces_compatible(
            &format!("demo:big/ops@0.0.{above_u64}"),
            &format!("demo:big/ops@0.0.{max_u64}")
        ));
        // Leading zeroes remain invalid per SemVer 2.0.0.
        assert!(SemVer::parse("0.2.01").is_none());
        assert!(SemVer::parse("01.0.0").is_none());
        assert!(SemVer::parse("0.02.0").is_none());

        let mut map = BTreeMap::new();
        map.insert(format!("demo:big/ops@0.2.{max_u64}"), 1u32);
        map.insert(format!("demo:big/ops@0.2.{above_u64}"), 2u32);
        map.insert(format!("demo:big/ops@0.2.{huge}"), 3u32);
        map.insert("demo:big/ops@0.2.9".to_owned(), 0u32);

        // Non-exact 0.2.1 picks the numerically largest patch (not lexicographical "9").
        assert_eq!(
            lookup_semver_compatible(&map, "demo:big/ops@0.2.1"),
            Some((format!("demo:big/ops@0.2.{huge}").as_str(), &3))
        );
        // Exact match on >u64::MAX works.
        let exact_key = format!("demo:big/ops@0.2.{above_u64}");
        assert_eq!(
            lookup_semver_compatible(&map, &exact_key),
            Some((exact_key.as_str(), &2))
        );
    }

    fn build_nested_instantiate_arg_comp(
        nested_import_name: &str,
        passed_arg_name: &str,
    ) -> Vec<u8> {
        let mut inner = crate::binary::COMPONENT_HEADER.to_vec();
        // Type 0: func() -> ()
        {
            let mut p = Vec::new();
            push_leb(&mut p, 1);
            p.push(0x40);
            push_leb(&mut p, 0);
            p.push(0x01); // result list
            push_leb(&mut p, 0);
            push_sec(&mut inner, 7, &p);
        }
        // Import nested_import_name : func 0
        {
            let mut p = Vec::new();
            push_leb(&mut p, 1);
            p.push(0x00);
            push_str(&mut p, nested_import_name);
            p.push(0x01); // ExternDesc::Func
            push_leb(&mut p, 0);
            push_sec(&mut inner, 10, &p);
        }

        let mut outer = crate::binary::COMPONENT_HEADER.to_vec();
        // Type 0: func() -> ()
        {
            let mut p = Vec::new();
            push_leb(&mut p, 1);
            p.push(0x40);
            push_leb(&mut p, 0);
            p.push(0x01);
            push_leb(&mut p, 0);
            push_sec(&mut outer, 7, &p);
        }
        // Import "host:fn/f@0.2.0" : func 0 -> func idx 0
        {
            let mut p = Vec::new();
            push_leb(&mut p, 1);
            p.push(0x00);
            push_str(&mut p, "host:fn/f@0.2.0");
            p.push(0x01);
            push_leb(&mut p, 0);
            push_sec(&mut outer, 10, &p);
        }
        // Section 4: nested component 0
        push_sec(&mut outer, 4, &inner);
        // Section 5: Instantiate component 0 with (passed_arg_name => func 0)
        {
            let mut p = Vec::new();
            push_leb(&mut p, 1);
            p.push(0x00); // Instantiate
            push_leb(&mut p, 0); // component 0
            push_leb(&mut p, 1); // 1 arg
            push_str(&mut p, passed_arg_name);
            p.push(0x01); // Sort::Func
            push_leb(&mut p, 0);
            push_sec(&mut outer, 5, &p);
        }
        outer
    }

    #[test]
    fn nested_component_instantiate_requires_exact_import_names() {
        let engine = Engine::new(wtime_runtime::Config::default()).unwrap();
        let mut linker = ComponentLinker::new(&engine);
        let unit_ty = ComponentFuncType::new(vec![], None);
        linker
            .func("host:fn/f@0.2.0", unit_ty, |_ctx, _| Ok(None))
            .unwrap();

        let mut store = Store::new(&engine);

        // SemVer-compatible (but non-exact) explicit instantiate arg name MUST be rejected.
        let non_exact = Component::from_binary(&build_nested_instantiate_arg_comp(
            "nested:fn/f@0.2.12",
            "nested:fn/f@0.2.0",
        ))
        .unwrap();
        let err = linker
            .instantiate(&mut store, &non_exact)
            .expect_err("nested instantiate must not apply SemVer fallback");
        assert!(
            err.to_string().contains("missing component import"),
            "unexpected error: {err}"
        );

        // Exact explicit instantiate arg name MUST succeed.
        let exact = Component::from_binary(&build_nested_instantiate_arg_comp(
            "nested:fn/f@0.2.12",
            "nested:fn/f@0.2.12",
        ))
        .unwrap();
        linker.instantiate(&mut store, &exact).unwrap();
    }

    #[test]
    fn versioned_alias_resolution_matches_kind_aware_import_validation() {
        let engine = Engine::new(wtime_runtime::Config::default()).unwrap();
        let mut linker = ComponentLinker::new(&engine);
        let add_ty = ComponentFuncType::new(
            vec![("a".into(), ValType::U32), ("b".into(), ValType::U32)],
            Some(ValType::U32),
        );
        // Register BOTH a Func at @0.2.0 and a HIGHER compatible Instance at @0.2.12 under the
        // same interface prefix. Validation & alias evaluation for Func @0.2.5 must both pick @0.2.0.
        let wrap = linker.instance("host:wrap/bag@0.2.0");
        wrap.func("demo:pkg/item@0.2.0", add_ty, |_ctx, args| {
            let (ComponentVal::U32(a), ComponentVal::U32(b)) = (&args[0], &args[1]) else {
                unreachable!();
            };
            Ok(Some(ComponentVal::U32(a + b)))
        })
        .unwrap();
        let _ = wrap.instance("demo:pkg/item@0.2.12");

        let mut comp = crate::binary::COMPONENT_HEADER.to_vec();
        // Type 0: instance { type 0 = func(a: u32, b: u32) -> u32; export "demo:pkg/item@0.2.5" : func 0 }
        {
            let mut p = Vec::new();
            push_leb(&mut p, 1);
            p.push(0x42);
            push_leb(&mut p, 2);
            p.push(0x01);
            p.push(0x40);
            push_leb(&mut p, 2);
            push_str(&mut p, "a");
            p.push(0x79);
            push_str(&mut p, "b");
            p.push(0x79);
            p.push(0x00);
            p.push(0x79);
            p.push(0x04);
            p.push(0x00);
            push_str(&mut p, "demo:pkg/item@0.2.5");
            p.push(0x01);
            push_leb(&mut p, 0);
            push_sec(&mut comp, 7, &p);
        }
        // Import "host:wrap/bag@0.2.0" : instance 0 -> instance 0
        {
            let mut p = Vec::new();
            push_leb(&mut p, 1);
            p.push(0x00);
            push_str(&mut p, "host:wrap/bag@0.2.0");
            p.push(0x05);
            push_leb(&mut p, 0);
            push_sec(&mut comp, 10, &p);
        }
        // Alias instance 0 export "demo:pkg/item@0.2.5" (Sort::Func) -> func 0
        {
            let mut p = Vec::new();
            push_leb(&mut p, 1);
            p.push(0x01);
            p.push(0x00);
            push_leb(&mut p, 0);
            push_str(&mut p, "demo:pkg/item@0.2.5");
            push_sec(&mut comp, 6, &p);
        }
        // Export "call" => func 0
        {
            let mut p = Vec::new();
            push_leb(&mut p, 1);
            p.push(0x00);
            push_str(&mut p, "call");
            p.push(0x01);
            push_leb(&mut p, 0);
            p.push(0x00);
            push_sec(&mut comp, 11, &p);
        }

        let parsed = Component::from_binary(&comp).unwrap();
        let mut store = Store::new(&engine);
        let inst = linker.instantiate(&mut store, &parsed).unwrap();
        assert_eq!(
            inst.call(
                &mut store,
                "call",
                &[ComponentVal::U32(19), ComponentVal::U32(23)]
            )
            .unwrap(),
            Some(ComponentVal::U32(42))
        );
    }
}
