//! Zero-allocation strongly-typed Component Model function handles ([`TypedComponentFunc`]) and
//! direct Canonical ABI lowering/lifting traits ([`ComponentLower`], [`ComponentLift`]).
//!
//! Unlike [`crate::NativeComponentFunc::call`], which boxes every argument and return value into
//! `Vec<ComponentVal>`, [`TypedComponentFunc<P, R>`]:
//! - Validates the component's [`ComponentFuncType`] **once** when resolved via
//!   [`crate::NativeComponentInstance::get_typed_func`] or
//!   [`crate::NativeComponentInstance::get_interface_typed_func`].
//! - Pre-resolves the underlying [`wtime_aot_host::TypedFunc`] (and optional `cabi_realloc` /
//!   `post-return` typed handles) directly.
//! - Executes flat scalar and unit calls (`()`, `bool`, `u8..u64`, `i8..i64`, `f32`, `f64`, `char`,
//!   and flat scalar tuples up to 8 elements) with **zero heap allocations per call**.
//! - Lowers `&str`, `String`, `&[u8]`, `Vec<u8>`, `Option<T>`, `Result<T, E>`, and tuples up to 8
//!   elements directly to/from guest linear memory via `cabi_realloc` + `Memory::write`/`read`
//!   without constructing any intermediate [`crate::ComponentVal`].

use std::marker::PhantomData;

use wtime_aot_host::{
    AsContext, AsContextMut, Func, Result, Store, StoreContext, StoreContextMut, TypedFunc, Val,
    WasmParams, WasmResults, WasmTy,
};
use wtime_component::{ComponentError, ComponentFuncType, ValType};
use wtime_types::ValType as CoreValType;

use crate::async_rt::{ComponentCallAsync, call_core_func_async_typed, prealloc_guest_ptrs_async};
use crate::canon::{
    MAX_FLAT_PARAMS, MAX_FLAT_RESULTS, MayLeaveGuard, NativeCanonOptions, PreallocGuestGuard,
    alloc_guest_typed, canonicalize_f32, canonicalize_f64, check_aligned_range, checked_ptr_add,
    coerce_flat_to_joined, collect_bytes_list_alloc, collect_string_alloc, expect_f32, expect_f64,
    expect_i32, expect_i64, flat_types, join_flat, load_bytes_list, load_discriminant, load_string,
    read_u8, read_u16, read_u32, read_u64, require_memory, store_bytes_list_typed,
    store_discriminant, store_string_typed, write_bytes, zero_core_value,
};
use crate::instance::NativeComponentFunc;
use crate::resource::{component_err, trap_uncaught_wasm_exception};

/// Stack-allocated buffer holding up to [`MAX_FLAT_PARAMS`] (16) flattened core WebAssembly values
/// without heap allocation.
#[derive(Clone, Debug)]
pub struct FlatValBuf {
    vals: [Val; MAX_FLAT_PARAMS],
    len: usize,
}

impl Default for FlatValBuf {
    fn default() -> Self {
        Self::new()
    }
}

impl FlatValBuf {
    /// Creates an empty stack-allocated flat value buffer.
    #[inline]
    pub const fn new() -> Self {
        Self {
            vals: [Val::I32(0); MAX_FLAT_PARAMS],
            len: 0,
        }
    }

    /// Appends a single flat core [`Val`], failing if capacity (`MAX_FLAT_PARAMS`) is exceeded.
    #[inline]
    pub fn push(&mut self, val: Val) -> Result<()> {
        if self.len >= MAX_FLAT_PARAMS {
            return Err(component_err(ComponentError::canon(
                "flat parameter count exceeds MAX_FLAT_PARAMS (16)",
            )));
        }
        self.vals[self.len] = val;
        self.len += 1;
        Ok(())
    }

    /// Returns the populated flat core values as a slice.
    #[inline]
    pub fn as_slice(&self) -> &[Val] {
        &self.vals[..self.len]
    }

    /// Returns the number of populated flat values.
    #[inline]
    pub const fn len(&self) -> usize {
        self.len
    }

    /// Returns `true` if no values have been pushed.
    #[inline]
    pub const fn is_empty(&self) -> bool {
        self.len == 0
    }
}

/// Stack-allocated buffer holding up to [`MAX_FLAT_PARAMS`] (16) flattened [`CoreValType`]s.
#[derive(Clone, Copy, Debug)]
pub struct FlatTypeBuf {
    tys: [CoreValType; MAX_FLAT_PARAMS],
    len: usize,
}

impl Default for FlatTypeBuf {
    fn default() -> Self {
        Self::new()
    }
}

impl FlatTypeBuf {
    /// Creates an empty stack-allocated flat type buffer.
    #[inline]
    pub const fn new() -> Self {
        Self {
            tys: [CoreValType::I32; MAX_FLAT_PARAMS],
            len: 0,
        }
    }

    /// Appends a single [`CoreValType`].
    #[inline]
    pub fn push(&mut self, ty: CoreValType) {
        if self.len < MAX_FLAT_PARAMS {
            self.tys[self.len] = ty;
            self.len += 1;
        }
    }

    /// Returns the populated core value types as a slice.
    #[inline]
    pub fn as_slice(&self) -> &[CoreValType] {
        &self.tys[..self.len]
    }

    /// Returns the number of populated core value types.
    #[inline]
    pub const fn len(&self) -> usize {
        self.len
    }

    /// Returns `true` if no types have been pushed.
    #[inline]
    pub const fn is_empty(&self) -> bool {
        self.len == 0
    }
}

/// Stack-backed cursor reading flat core values without allocation.
pub struct FlatValReader<'a> {
    slice: &'a [Val],
    pos: usize,
}

impl<'a> FlatValReader<'a> {
    /// Creates a new reader over `slice`.
    #[inline]
    pub const fn new(slice: &'a [Val]) -> Self {
        Self { slice, pos: 0 }
    }

    /// Reads the next core [`Val`].
    #[inline]
    pub fn next_val(&mut self) -> Result<Val> {
        let Some(&v) = self.slice.get(self.pos) else {
            return Err(component_err(ComponentError::canon(
                "unexpected end of flat core values",
            )));
        };
        self.pos += 1;
        Ok(v)
    }
}

/// Computes the joined variant payload flat types for two optional branches on the stack.
fn join_two_flat_types(a: &FlatTypeBuf, b: &FlatTypeBuf) -> FlatTypeBuf {
    let mut out = FlatTypeBuf::new();
    let max_len = a.len().max(b.len());
    for i in 0..max_len {
        let joined = match (a.as_slice().get(i), b.as_slice().get(i)) {
            (Some(&ta), Some(&tb)) => join_flat(ta, tb),
            (Some(&ta), None) => ta,
            (None, Some(&tb)) => tb,
            (None, None) => unreachable!(),
        };
        out.push(joined);
    }
    out
}

/// Canonical ABI typed lowering trait for Rust parameter values passed to [`TypedComponentFunc`].
///
/// Implemented for `()`, all Wasm Component Model scalar primitives (`bool`, `u8`, `i8`, `u16`,
/// `i16`, `u32`, `i32`, `u64`, `i64`, `f32`, `f64`, `char`), borrowed and owned strings (`&str`,
/// `String`), borrowed and owned byte lists (`&[u8]`, `Vec<u8>`), `Option<T>`, `Result<T, E>`, and
/// tuples of 1 to 8 elements.
pub trait ComponentLower: Sized {
    /// `true` for unit `()` (maps to empty params or absent `result` payload).
    const IS_UNIT: bool = false;
    /// `true` iff this type lowers to a single core Wasm scalar with zero linear memory access.
    const IS_SINGLE_FLAT_SCALAR: bool = false;
    /// `true` iff this type can be dispatched directly through [`Self::DirectCoreParams`].
    const HAS_DIRECT_TYPED: bool = false;
    /// Number of flat core Wasm values produced when lowering this value.
    const FLAT_LEN: usize;
    /// Linear-memory alignment in bytes.
    const MEM_ALIGN: u32;
    /// Linear-memory byte size.
    const MEM_SIZE: u32;

    /// Single core scalar type used when [`Self::IS_SINGLE_FLAT_SCALAR`] is `true` (placeholder
    /// `i32` otherwise).
    type FastScalar: WasmTy;
    /// Exact [`WasmParams`] signature used when [`Self::HAS_DIRECT_TYPED`] is `true`.
    type DirectCoreParams: WasmParams;

    /// Converts a single flat scalar value into [`Self::FastScalar`].
    #[inline]
    fn to_fast_scalar(self) -> Self::FastScalar {
        unreachable!("to_fast_scalar called on non-scalar ComponentLower type")
    }

    /// Converts directly into [`Self::DirectCoreParams`] when [`Self::HAS_DIRECT_TYPED`] is `true`.
    #[inline]
    fn to_direct_core_params<T>(
        self,
        _store: &mut StoreContextMut<'_, T>,
        _opts: &NativeCanonOptions,
        _realloc: Option<TypedFunc<(i32, i32, i32, i32), i32>>,
    ) -> Result<Self::DirectCoreParams> {
        unreachable!("to_direct_core_params called when HAS_DIRECT_TYPED is false")
    }

    /// Returns `true` if `ty` structurally matches this Rust type as a component value type.
    fn matches_val_type(ty: &ValType) -> bool;

    /// Returns `true` if `params` matches this Rust type as a component function parameter list.
    fn matches_params(params: &[(String, ValType)]) -> bool {
        params.len() == 1 && Self::matches_val_type(&params[0].1)
    }

    /// Appends this type's flat core Wasm types into `out`.
    fn push_flat_types(out: &mut FlatTypeBuf);

    /// Lowers `self` into flat core WebAssembly values in `out` without allocating `ComponentVal`.
    fn lower_flat<T>(
        self,
        store: &mut StoreContextMut<'_, T>,
        opts: &NativeCanonOptions,
        realloc: Option<TypedFunc<(i32, i32, i32, i32), i32>>,
        out: &mut FlatValBuf,
    ) -> Result<()>;

    /// Stores `self` directly into guest 32-bit linear memory at aligned offset `ptr`.
    fn store_mem<T>(
        self,
        store: &mut StoreContextMut<'_, T>,
        opts: &NativeCanonOptions,
        realloc: Option<TypedFunc<(i32, i32, i32, i32), i32>>,
        ptr: u32,
    ) -> Result<()>;

    /// Appends every `(align, size)` `cabi_realloc` allocation required to lower `self` in exact
    /// lowering order so [`TypedComponentFunc::call_async`] can invoke `cabi_realloc`
    /// asynchronously on managed guest fibers.
    fn collect_guest_allocs(
        &self,
        _opts: &NativeCanonOptions,
        _out: &mut Vec<(u32, u32)>,
    ) -> Result<()> {
        Ok(())
    }
}

/// Canonical ABI typed lifting trait for Rust return values produced by [`TypedComponentFunc`].
///
/// Implemented for `()`, all scalar primitives (`bool`, `u8`, `i8`, `u16`, `i16`, `u32`, `i32`,
/// `u64`, `i64`, `f32`, `f64`, `char`), `String`, `Vec<u8>`, `Option<T>`, `Result<T, E>`, and
/// tuples of 1 to 8 elements.
pub trait ComponentLift: Sized {
    /// `true` for unit `()` (maps to void return or absent `result` payload).
    const IS_UNIT: bool = false;
    /// `true` iff this type lifts from a single core Wasm scalar with zero linear memory access.
    const IS_SINGLE_FLAT_SCALAR: bool = false;
    /// Number of flat core Wasm values representing this type.
    const FLAT_LEN: usize;
    /// Linear-memory alignment in bytes.
    const MEM_ALIGN: u32;
    /// Linear-memory byte size.
    const MEM_SIZE: u32;

    /// Core Wasm return type of a `canon lift` function returning `Self` (`()`, `i32`, `i64`,
    /// `f32`, or `f64` — where spilled multi-word results use `i32` for the returned `retptr`).
    type CoreResult: WasmResults + WasmParams + Copy + Send + 'static;

    /// Returns `true` if `ty` structurally matches this Rust type as a component value type.
    fn matches_val_type(ty: &ValType) -> bool;

    /// Returns `true` if `result` matches this Rust type as a component function return type.
    fn matches_result(result: Option<&ValType>) -> bool {
        matches!(result, Some(vt) if Self::matches_val_type(vt))
    }

    /// Lifts `Self` from the raw `canon lift` core return value (either direct flat scalar or
    /// loading from the returned `retptr` in linear memory).
    fn lift_core_result<T>(
        store: StoreContext<'_, T>,
        opts: &NativeCanonOptions,
        raw: Self::CoreResult,
    ) -> Result<Self>;

    /// Loads `Self` directly from guest 32-bit linear memory at aligned offset `ptr`.
    fn load_mem<T>(store: StoreContext<'_, T>, opts: &NativeCanonOptions, ptr: u32)
    -> Result<Self>;
}

/// Helper matching an optional component payload type against a Rust type (treating `()` as `None`
/// or an empty tuple).
#[inline]
fn matches_opt_val<T: ComponentLower>(opt: Option<&ValType>) -> bool {
    if T::IS_UNIT {
        opt.is_none() || matches!(opt, Some(ValType::Tuple(v)) if v.is_empty())
    } else {
        matches!(opt, Some(vt) if T::matches_val_type(vt))
    }
}

#[inline]
fn matches_opt_lift_val<T: ComponentLift>(opt: Option<&ValType>) -> bool {
    if T::IS_UNIT {
        opt.is_none() || matches!(opt, Some(ValType::Tuple(v)) if v.is_empty())
    } else {
        matches!(opt, Some(vt) if T::matches_val_type(vt))
    }
}

// -----------------------------------------------------------------------------
// Unit `()`
// -----------------------------------------------------------------------------

impl ComponentLower for () {
    const IS_UNIT: bool = true;
    const IS_SINGLE_FLAT_SCALAR: bool = false;
    const HAS_DIRECT_TYPED: bool = true;
    const FLAT_LEN: usize = 0;
    const MEM_ALIGN: u32 = 1;
    const MEM_SIZE: u32 = 0;

    type FastScalar = i32;
    type DirectCoreParams = ();

    #[inline]
    fn to_direct_core_params<T>(
        self,
        _store: &mut StoreContextMut<'_, T>,
        _opts: &NativeCanonOptions,
        _realloc: Option<TypedFunc<(i32, i32, i32, i32), i32>>,
    ) -> Result<()> {
        Ok(())
    }

    #[inline]
    fn matches_val_type(ty: &ValType) -> bool {
        matches!(ty, ValType::Tuple(v) if v.is_empty())
    }

    #[inline]
    fn matches_params(params: &[(String, ValType)]) -> bool {
        params.is_empty()
            || (params.len() == 1 && matches!(&params[0].1, ValType::Tuple(v) if v.is_empty()))
    }

    #[inline]
    fn push_flat_types(_out: &mut FlatTypeBuf) {}

    #[inline]
    fn lower_flat<T>(
        self,
        _store: &mut StoreContextMut<'_, T>,
        _opts: &NativeCanonOptions,
        _realloc: Option<TypedFunc<(i32, i32, i32, i32), i32>>,
        _out: &mut FlatValBuf,
    ) -> Result<()> {
        Ok(())
    }

    #[inline]
    fn store_mem<T>(
        self,
        _store: &mut StoreContextMut<'_, T>,
        _opts: &NativeCanonOptions,
        _realloc: Option<TypedFunc<(i32, i32, i32, i32), i32>>,
        _ptr: u32,
    ) -> Result<()> {
        Ok(())
    }
}

impl ComponentLift for () {
    const IS_UNIT: bool = true;
    const IS_SINGLE_FLAT_SCALAR: bool = false;
    const FLAT_LEN: usize = 0;
    const MEM_ALIGN: u32 = 1;
    const MEM_SIZE: u32 = 0;

    type CoreResult = ();

    #[inline]
    fn matches_val_type(ty: &ValType) -> bool {
        matches!(ty, ValType::Tuple(v) if v.is_empty())
    }

    #[inline]
    fn matches_result(result: Option<&ValType>) -> bool {
        result.is_none() || matches!(result, Some(ValType::Tuple(v)) if v.is_empty())
    }

    #[inline]
    fn lift_core_result<T>(
        _store: StoreContext<'_, T>,
        _opts: &NativeCanonOptions,
        _raw: (),
    ) -> Result<()> {
        Ok(())
    }

    #[inline]
    fn load_mem<T>(
        _store: StoreContext<'_, T>,
        _opts: &NativeCanonOptions,
        _ptr: u32,
    ) -> Result<()> {
        Ok(())
    }
}

// -----------------------------------------------------------------------------
// Scalar Primitives (Zero-Allocation Direct Core Dispatch)
// -----------------------------------------------------------------------------

macro_rules! impl_scalar {
    (
        $rust_ty:ty,
        $val_ty:pat,
        $core_vt:expr,
        $fast_ty:ty,
        align = $align:expr,
        size = $size:expr,
        to_fast = |$v:ident| $to_fast:expr,
        to_val = |$v2:ident| $to_val:expr,
        from_fast = |$raw:ident| $from_fast:expr,
        store_mem = |$sm_store:ident, $sm_mem:ident, $sm_ptr:ident, $sm_val:ident| $store_mem:expr,
        load_mem = |$lm_store:ident, $lm_mem:ident, $lm_ptr:ident| $load_mem:expr
    ) => {
        impl ComponentLower for $rust_ty {
            const IS_SINGLE_FLAT_SCALAR: bool = true;
            const HAS_DIRECT_TYPED: bool = true;
            const FLAT_LEN: usize = 1;
            const MEM_ALIGN: u32 = $align;
            const MEM_SIZE: u32 = $size;

            type FastScalar = $fast_ty;
            type DirectCoreParams = $fast_ty;

            #[inline(always)]
            fn to_fast_scalar(self) -> $fast_ty {
                let $v = self;
                $to_fast
            }

            #[inline(always)]
            fn to_direct_core_params<T>(
                self,
                _store: &mut StoreContextMut<'_, T>,
                _opts: &NativeCanonOptions,
                _realloc: Option<TypedFunc<(i32, i32, i32, i32), i32>>,
            ) -> Result<$fast_ty> {
                Ok(self.to_fast_scalar())
            }

            #[inline]
            fn matches_val_type(ty: &ValType) -> bool {
                matches!(ty, $val_ty)
            }

            #[inline]
            fn push_flat_types(out: &mut FlatTypeBuf) {
                out.push($core_vt);
            }

            #[inline]
            fn lower_flat<T>(
                self,
                _store: &mut StoreContextMut<'_, T>,
                _opts: &NativeCanonOptions,
                _realloc: Option<TypedFunc<(i32, i32, i32, i32), i32>>,
                out: &mut FlatValBuf,
            ) -> Result<()> {
                let $v2 = self;
                out.push($to_val)
            }

            #[inline]
            fn store_mem<T>(
                self,
                store: &mut StoreContextMut<'_, T>,
                opts: &NativeCanonOptions,
                _realloc: Option<TypedFunc<(i32, i32, i32, i32), i32>>,
                ptr: u32,
            ) -> Result<()> {
                let $sm_mem = require_memory(&*store, opts)?;
                check_aligned_range(&*store, $sm_mem, ptr, $align, $size)?;
                let $sm_store = store;
                let $sm_ptr = ptr;
                let $sm_val = self;
                $store_mem
            }
        }

        impl ComponentLift for $rust_ty {
            const IS_SINGLE_FLAT_SCALAR: bool = true;
            const FLAT_LEN: usize = 1;
            const MEM_ALIGN: u32 = $align;
            const MEM_SIZE: u32 = $size;

            type CoreResult = $fast_ty;

            #[inline]
            fn matches_val_type(ty: &ValType) -> bool {
                matches!(ty, $val_ty)
            }

            #[inline(always)]
            fn lift_core_result<T>(
                _store: StoreContext<'_, T>,
                _opts: &NativeCanonOptions,
                $raw: $fast_ty,
            ) -> Result<Self> {
                $from_fast
            }

            #[inline]
            fn load_mem<T>(
                store: StoreContext<'_, T>,
                opts: &NativeCanonOptions,
                ptr: u32,
            ) -> Result<Self> {
                let $lm_mem = require_memory(store, opts)?;
                check_aligned_range(store, $lm_mem, ptr, $align, $size)?;
                let $lm_store = store;
                let $lm_ptr = ptr;
                $load_mem
            }
        }
    };
}

impl_scalar!(
    bool,
    ValType::Bool,
    CoreValType::I32,
    i32,
    align = 1,
    size = 1,
    to_fast = |v| i32::from(v),
    to_val = |v| Val::I32(i32::from(v)),
    from_fast = |raw| Ok(raw != 0),
    store_mem = |store, mem, ptr, val| write_bytes(store, mem, ptr, &[u8::from(val)]),
    load_mem = |store, mem, ptr| Ok(read_u8(store, mem, ptr)? != 0)
);

impl_scalar!(
    u8,
    ValType::U8,
    CoreValType::I32,
    i32,
    align = 1,
    size = 1,
    to_fast = |v| i32::from(v),
    to_val = |v| Val::I32(i32::from(v)),
    from_fast = |raw| Ok(raw as u8),
    store_mem = |store, mem, ptr, val| write_bytes(store, mem, ptr, &[val]),
    load_mem = |store, mem, ptr| read_u8(store, mem, ptr)
);

impl_scalar!(
    i8,
    ValType::S8,
    CoreValType::I32,
    i32,
    align = 1,
    size = 1,
    to_fast = |v| i32::from(v),
    to_val = |v| Val::I32(i32::from(v)),
    from_fast = |raw| Ok(raw as i8),
    store_mem = |store, mem, ptr, val| write_bytes(store, mem, ptr, &[val as u8]),
    load_mem = |store, mem, ptr| Ok(read_u8(store, mem, ptr)? as i8)
);

impl_scalar!(
    u16,
    ValType::U16,
    CoreValType::I32,
    i32,
    align = 2,
    size = 2,
    to_fast = |v| i32::from(v),
    to_val = |v| Val::I32(i32::from(v)),
    from_fast = |raw| Ok(raw as u16),
    store_mem = |store, mem, ptr, val| write_bytes(store, mem, ptr, &val.to_le_bytes()),
    load_mem = |store, mem, ptr| read_u16(store, mem, ptr)
);

impl_scalar!(
    i16,
    ValType::S16,
    CoreValType::I32,
    i32,
    align = 2,
    size = 2,
    to_fast = |v| i32::from(v),
    to_val = |v| Val::I32(i32::from(v)),
    from_fast = |raw| Ok(raw as i16),
    store_mem = |store, mem, ptr, val| write_bytes(store, mem, ptr, &val.to_le_bytes()),
    load_mem = |store, mem, ptr| Ok(read_u16(store, mem, ptr)? as i16)
);

impl_scalar!(
    u32,
    ValType::U32,
    CoreValType::I32,
    i32,
    align = 4,
    size = 4,
    to_fast = |v| v as i32,
    to_val = |v| Val::I32(v as i32),
    from_fast = |raw| Ok(raw as u32),
    store_mem = |store, mem, ptr, val| write_bytes(store, mem, ptr, &val.to_le_bytes()),
    load_mem = |store, mem, ptr| read_u32(store, mem, ptr)
);

impl_scalar!(
    i32,
    ValType::S32,
    CoreValType::I32,
    i32,
    align = 4,
    size = 4,
    to_fast = |v| v,
    to_val = |v| Val::I32(v),
    from_fast = |raw| Ok(raw),
    store_mem = |store, mem, ptr, val| write_bytes(store, mem, ptr, &val.to_le_bytes()),
    load_mem = |store, mem, ptr| Ok(read_u32(store, mem, ptr)? as i32)
);

impl_scalar!(
    u64,
    ValType::U64,
    CoreValType::I64,
    i64,
    align = 8,
    size = 8,
    to_fast = |v| v as i64,
    to_val = |v| Val::I64(v as i64),
    from_fast = |raw| Ok(raw as u64),
    store_mem = |store, mem, ptr, val| write_bytes(store, mem, ptr, &val.to_le_bytes()),
    load_mem = |store, mem, ptr| read_u64(store, mem, ptr)
);

impl_scalar!(
    i64,
    ValType::S64,
    CoreValType::I64,
    i64,
    align = 8,
    size = 8,
    to_fast = |v| v,
    to_val = |v| Val::I64(v),
    from_fast = |raw| Ok(raw),
    store_mem = |store, mem, ptr, val| write_bytes(store, mem, ptr, &val.to_le_bytes()),
    load_mem = |store, mem, ptr| Ok(read_u64(store, mem, ptr)? as i64)
);

impl_scalar!(
    f32,
    ValType::F32,
    CoreValType::F32,
    f32,
    align = 4,
    size = 4,
    to_fast = |v| v,
    to_val = |v| Val::F32(v.to_bits()),
    from_fast = |raw| Ok(canonicalize_f32(raw.to_bits())),
    store_mem = |store, mem, ptr, val| write_bytes(store, mem, ptr, &val.to_bits().to_le_bytes()),
    load_mem = |store, mem, ptr| Ok(canonicalize_f32(read_u32(store, mem, ptr)?))
);

impl_scalar!(
    f64,
    ValType::F64,
    CoreValType::F64,
    f64,
    align = 8,
    size = 8,
    to_fast = |v| v,
    to_val = |v| Val::F64(v.to_bits()),
    from_fast = |raw| Ok(canonicalize_f64(raw.to_bits())),
    store_mem = |store, mem, ptr, val| write_bytes(store, mem, ptr, &val.to_bits().to_le_bytes()),
    load_mem = |store, mem, ptr| Ok(canonicalize_f64(read_u64(store, mem, ptr)?))
);

impl_scalar!(
    char,
    ValType::Char,
    CoreValType::I32,
    i32,
    align = 4,
    size = 4,
    to_fast = |v| v as u32 as i32,
    to_val = |v| Val::I32(v as u32 as i32),
    from_fast = |raw| {
        let code = raw as u32;
        char::from_u32(code).ok_or_else(|| {
            component_err(ComponentError::canon(format!(
                "invalid Unicode scalar value 0x{code:x} for char"
            )))
        })
    },
    store_mem = |store, mem, ptr, val| write_bytes(store, mem, ptr, &(val as u32).to_le_bytes()),
    load_mem = |store, mem, ptr| {
        let code = read_u32(store, mem, ptr)?;
        char::from_u32(code).ok_or_else(|| {
            component_err(ComponentError::canon(format!(
                "invalid Unicode scalar value 0x{code:x} for char"
            )))
        })
    }
);

// -----------------------------------------------------------------------------
// Strings (`&str`, `String`) and Byte Slices/Vecs (`&[u8]`, `Vec<u8>`)
// -----------------------------------------------------------------------------

impl ComponentLower for &str {
    const HAS_DIRECT_TYPED: bool = true;
    const FLAT_LEN: usize = 2;
    const MEM_ALIGN: u32 = 4;
    const MEM_SIZE: u32 = 8;

    type FastScalar = i32;
    type DirectCoreParams = (i32, i32);

    #[inline]
    fn to_direct_core_params<T>(
        self,
        store: &mut StoreContextMut<'_, T>,
        opts: &NativeCanonOptions,
        realloc: Option<TypedFunc<(i32, i32, i32, i32), i32>>,
    ) -> Result<(i32, i32)> {
        let (ptr, len) = store_string_typed(store, opts, realloc, self)?;
        Ok((ptr as i32, len as i32))
    }

    #[inline]
    fn matches_val_type(ty: &ValType) -> bool {
        matches!(ty, ValType::String)
    }

    #[inline]
    fn push_flat_types(out: &mut FlatTypeBuf) {
        out.push(CoreValType::I32);
        out.push(CoreValType::I32);
    }

    #[inline]
    fn lower_flat<T>(
        self,
        store: &mut StoreContextMut<'_, T>,
        opts: &NativeCanonOptions,
        realloc: Option<TypedFunc<(i32, i32, i32, i32), i32>>,
        out: &mut FlatValBuf,
    ) -> Result<()> {
        let (ptr, len) = store_string_typed(store, opts, realloc, self)?;
        out.push(Val::I32(ptr as i32))?;
        out.push(Val::I32(len as i32))
    }

    #[inline]
    fn store_mem<T>(
        self,
        store: &mut StoreContextMut<'_, T>,
        opts: &NativeCanonOptions,
        realloc: Option<TypedFunc<(i32, i32, i32, i32), i32>>,
        ptr: u32,
    ) -> Result<()> {
        let mem = require_memory(&*store, opts)?;
        check_aligned_range(&*store, mem, ptr, 4, 8)?;
        let (data_ptr, data_len) = store_string_typed(&mut *store, opts, realloc, self)?;
        write_bytes(&mut *store, mem, ptr, &data_ptr.to_le_bytes())?;
        write_bytes(
            &mut *store,
            mem,
            checked_ptr_add(ptr, 4)?,
            &data_len.to_le_bytes(),
        )
    }

    #[inline]
    fn collect_guest_allocs(
        &self,
        opts: &NativeCanonOptions,
        out: &mut Vec<(u32, u32)>,
    ) -> Result<()> {
        collect_string_alloc(opts, self, out)
    }
}

impl ComponentLower for String {
    const HAS_DIRECT_TYPED: bool = true;
    const FLAT_LEN: usize = 2;
    const MEM_ALIGN: u32 = 4;
    const MEM_SIZE: u32 = 8;

    type FastScalar = i32;
    type DirectCoreParams = (i32, i32);

    #[inline]
    fn to_direct_core_params<T>(
        self,
        store: &mut StoreContextMut<'_, T>,
        opts: &NativeCanonOptions,
        realloc: Option<TypedFunc<(i32, i32, i32, i32), i32>>,
    ) -> Result<(i32, i32)> {
        self.as_str().to_direct_core_params(store, opts, realloc)
    }

    #[inline]
    fn matches_val_type(ty: &ValType) -> bool {
        matches!(ty, ValType::String)
    }

    #[inline]
    fn push_flat_types(out: &mut FlatTypeBuf) {
        <&str as ComponentLower>::push_flat_types(out);
    }

    #[inline]
    fn lower_flat<T>(
        self,
        store: &mut StoreContextMut<'_, T>,
        opts: &NativeCanonOptions,
        realloc: Option<TypedFunc<(i32, i32, i32, i32), i32>>,
        out: &mut FlatValBuf,
    ) -> Result<()> {
        self.as_str().lower_flat(store, opts, realloc, out)
    }

    #[inline]
    fn store_mem<T>(
        self,
        store: &mut StoreContextMut<'_, T>,
        opts: &NativeCanonOptions,
        realloc: Option<TypedFunc<(i32, i32, i32, i32), i32>>,
        ptr: u32,
    ) -> Result<()> {
        self.as_str().store_mem(store, opts, realloc, ptr)
    }

    #[inline]
    fn collect_guest_allocs(
        &self,
        opts: &NativeCanonOptions,
        out: &mut Vec<(u32, u32)>,
    ) -> Result<()> {
        collect_string_alloc(opts, self.as_str(), out)
    }
}

impl ComponentLift for String {
    const FLAT_LEN: usize = 2;
    const MEM_ALIGN: u32 = 4;
    const MEM_SIZE: u32 = 8;

    type CoreResult = i32; // spilled retptr

    #[inline]
    fn matches_val_type(ty: &ValType) -> bool {
        matches!(ty, ValType::String)
    }

    #[inline]
    fn lift_core_result<T>(
        store: StoreContext<'_, T>,
        opts: &NativeCanonOptions,
        raw: i32,
    ) -> Result<Self> {
        Self::load_mem(store, opts, raw as u32)
    }

    #[inline]
    fn load_mem<T>(
        store: StoreContext<'_, T>,
        opts: &NativeCanonOptions,
        ptr: u32,
    ) -> Result<Self> {
        let mem = require_memory(store, opts)?;
        check_aligned_range(store, mem, ptr, 4, 8)?;
        let data_ptr = read_u32(store, mem, ptr)?;
        let data_len = read_u32(store, mem, checked_ptr_add(ptr, 4)?)?;
        load_string(store, opts, data_ptr, data_len)
    }
}

impl ComponentLower for &[u8] {
    const HAS_DIRECT_TYPED: bool = true;
    const FLAT_LEN: usize = 2;
    const MEM_ALIGN: u32 = 4;
    const MEM_SIZE: u32 = 8;

    type FastScalar = i32;
    type DirectCoreParams = (i32, i32);

    #[inline]
    fn to_direct_core_params<T>(
        self,
        store: &mut StoreContextMut<'_, T>,
        opts: &NativeCanonOptions,
        realloc: Option<TypedFunc<(i32, i32, i32, i32), i32>>,
    ) -> Result<(i32, i32)> {
        let (ptr, len) = store_bytes_list_typed(store, opts, realloc, self)?;
        Ok((ptr as i32, len as i32))
    }

    #[inline]
    fn matches_val_type(ty: &ValType) -> bool {
        matches!(ty, ValType::List(inner) if **inner == ValType::U8)
    }

    #[inline]
    fn push_flat_types(out: &mut FlatTypeBuf) {
        out.push(CoreValType::I32);
        out.push(CoreValType::I32);
    }

    #[inline]
    fn lower_flat<T>(
        self,
        store: &mut StoreContextMut<'_, T>,
        opts: &NativeCanonOptions,
        realloc: Option<TypedFunc<(i32, i32, i32, i32), i32>>,
        out: &mut FlatValBuf,
    ) -> Result<()> {
        let (ptr, len) = store_bytes_list_typed(store, opts, realloc, self)?;
        out.push(Val::I32(ptr as i32))?;
        out.push(Val::I32(len as i32))
    }

    #[inline]
    fn store_mem<T>(
        self,
        store: &mut StoreContextMut<'_, T>,
        opts: &NativeCanonOptions,
        realloc: Option<TypedFunc<(i32, i32, i32, i32), i32>>,
        ptr: u32,
    ) -> Result<()> {
        let mem = require_memory(&*store, opts)?;
        check_aligned_range(&*store, mem, ptr, 4, 8)?;
        let (data_ptr, data_len) = store_bytes_list_typed(&mut *store, opts, realloc, self)?;
        write_bytes(&mut *store, mem, ptr, &data_ptr.to_le_bytes())?;
        write_bytes(
            &mut *store,
            mem,
            checked_ptr_add(ptr, 4)?,
            &data_len.to_le_bytes(),
        )
    }

    #[inline]
    fn collect_guest_allocs(
        &self,
        opts: &NativeCanonOptions,
        out: &mut Vec<(u32, u32)>,
    ) -> Result<()> {
        collect_bytes_list_alloc(opts, self, out)
    }
}

impl ComponentLower for Vec<u8> {
    const HAS_DIRECT_TYPED: bool = true;
    const FLAT_LEN: usize = 2;
    const MEM_ALIGN: u32 = 4;
    const MEM_SIZE: u32 = 8;

    type FastScalar = i32;
    type DirectCoreParams = (i32, i32);

    #[inline]
    fn to_direct_core_params<T>(
        self,
        store: &mut StoreContextMut<'_, T>,
        opts: &NativeCanonOptions,
        realloc: Option<TypedFunc<(i32, i32, i32, i32), i32>>,
    ) -> Result<(i32, i32)> {
        self.as_slice().to_direct_core_params(store, opts, realloc)
    }

    #[inline]
    fn matches_val_type(ty: &ValType) -> bool {
        matches!(ty, ValType::List(inner) if **inner == ValType::U8)
    }

    #[inline]
    fn push_flat_types(out: &mut FlatTypeBuf) {
        <&[u8] as ComponentLower>::push_flat_types(out);
    }

    #[inline]
    fn lower_flat<T>(
        self,
        store: &mut StoreContextMut<'_, T>,
        opts: &NativeCanonOptions,
        realloc: Option<TypedFunc<(i32, i32, i32, i32), i32>>,
        out: &mut FlatValBuf,
    ) -> Result<()> {
        self.as_slice().lower_flat(store, opts, realloc, out)
    }

    #[inline]
    fn store_mem<T>(
        self,
        store: &mut StoreContextMut<'_, T>,
        opts: &NativeCanonOptions,
        realloc: Option<TypedFunc<(i32, i32, i32, i32), i32>>,
        ptr: u32,
    ) -> Result<()> {
        self.as_slice().store_mem(store, opts, realloc, ptr)
    }

    #[inline]
    fn collect_guest_allocs(
        &self,
        opts: &NativeCanonOptions,
        out: &mut Vec<(u32, u32)>,
    ) -> Result<()> {
        collect_bytes_list_alloc(opts, self.as_slice(), out)
    }
}

impl ComponentLift for Vec<u8> {
    const FLAT_LEN: usize = 2;
    const MEM_ALIGN: u32 = 4;
    const MEM_SIZE: u32 = 8;

    type CoreResult = i32; // spilled retptr

    #[inline]
    fn matches_val_type(ty: &ValType) -> bool {
        matches!(ty, ValType::List(inner) if **inner == ValType::U8)
    }

    #[inline]
    fn lift_core_result<T>(
        store: StoreContext<'_, T>,
        opts: &NativeCanonOptions,
        raw: i32,
    ) -> Result<Self> {
        Self::load_mem(store, opts, raw as u32)
    }

    #[inline]
    fn load_mem<T>(
        store: StoreContext<'_, T>,
        opts: &NativeCanonOptions,
        ptr: u32,
    ) -> Result<Self> {
        let mem = require_memory(store, opts)?;
        check_aligned_range(store, mem, ptr, 4, 8)?;
        let data_ptr = read_u32(store, mem, ptr)?;
        let data_len = read_u32(store, mem, checked_ptr_add(ptr, 4)?)?;
        load_bytes_list(store, opts, data_ptr, data_len)
    }
}

// -----------------------------------------------------------------------------
// `Option<T>`
// -----------------------------------------------------------------------------

const fn const_align_to(offset: u32, align: u32) -> u32 {
    let a = if align == 0 { 1 } else { align };
    let rem = offset % a;
    if rem == 0 { offset } else { offset + (a - rem) }
}

const fn const_max_u32(a: u32, b: u32) -> u32 {
    if a >= b { a } else { b }
}

const fn const_max_usize(a: usize, b: usize) -> usize {
    if a >= b { a } else { b }
}

impl<V: ComponentLower> ComponentLower for Option<V> {
    const HAS_DIRECT_TYPED: bool = false;
    const FLAT_LEN: usize = 1 + V::FLAT_LEN;
    const MEM_ALIGN: u32 = const_max_u32(1, V::MEM_ALIGN);
    const MEM_SIZE: u32 = const_align_to(
        const_align_to(1, V::MEM_ALIGN) + V::MEM_SIZE,
        const_max_u32(1, V::MEM_ALIGN),
    );

    type FastScalar = i32;
    type DirectCoreParams = ();

    #[inline]
    fn matches_val_type(ty: &ValType) -> bool {
        matches!(ty, ValType::Option(inner) if V::matches_val_type(inner))
    }

    #[inline]
    fn push_flat_types(out: &mut FlatTypeBuf) {
        out.push(CoreValType::I32);
        V::push_flat_types(out);
    }

    fn lower_flat<T>(
        self,
        store: &mut StoreContextMut<'_, T>,
        opts: &NativeCanonOptions,
        realloc: Option<TypedFunc<(i32, i32, i32, i32), i32>>,
        out: &mut FlatValBuf,
    ) -> Result<()> {
        let mut inner_tys = FlatTypeBuf::new();
        V::push_flat_types(&mut inner_tys);
        match self {
            None => {
                out.push(Val::I32(0))?;
                for &vt in inner_tys.as_slice() {
                    out.push(zero_core_value(vt))?;
                }
                Ok(())
            }
            Some(v) => {
                out.push(Val::I32(1))?;
                v.lower_flat(store, opts, realloc, out)
            }
        }
    }

    fn store_mem<T>(
        self,
        store: &mut StoreContextMut<'_, T>,
        opts: &NativeCanonOptions,
        realloc: Option<TypedFunc<(i32, i32, i32, i32), i32>>,
        ptr: u32,
    ) -> Result<()> {
        let mem = require_memory(&*store, opts)?;
        check_aligned_range(&*store, mem, ptr, Self::MEM_ALIGN, Self::MEM_SIZE)?;
        match self {
            None => store_discriminant(store, mem, ptr, 2, 0),
            Some(v) => {
                store_discriminant(&mut *store, mem, ptr, 2, 1)?;
                let payload_off = const_align_to(1, V::MEM_ALIGN);
                v.store_mem(store, opts, realloc, checked_ptr_add(ptr, payload_off)?)
            }
        }
    }

    fn collect_guest_allocs(
        &self,
        opts: &NativeCanonOptions,
        out: &mut Vec<(u32, u32)>,
    ) -> Result<()> {
        if let Some(v) = self {
            v.collect_guest_allocs(opts, out)?;
        }
        Ok(())
    }
}

impl<V: ComponentLift> ComponentLift for Option<V> {
    const FLAT_LEN: usize = 1 + V::FLAT_LEN;
    const MEM_ALIGN: u32 = const_max_u32(1, V::MEM_ALIGN);
    const MEM_SIZE: u32 = const_align_to(
        const_align_to(1, V::MEM_ALIGN) + V::MEM_SIZE,
        const_max_u32(1, V::MEM_ALIGN),
    );

    // Either flat `i32` discriminant (when V is `()`, FLAT_LEN == 1) OR spilled `retptr: i32`.
    type CoreResult = i32;

    #[inline]
    fn matches_val_type(ty: &ValType) -> bool {
        matches!(ty, ValType::Option(inner) if V::matches_val_type(inner))
    }

    fn lift_core_result<T>(
        store: StoreContext<'_, T>,
        opts: &NativeCanonOptions,
        raw: i32,
    ) -> Result<Self> {
        if Self::FLAT_LEN <= MAX_FLAT_RESULTS {
            // Only possible when V::FLAT_LEN == 0 (i.e. Option<()>)
            match raw as u32 {
                0 => Ok(None),
                1 => Ok(Some(V::load_mem(store, opts, 0)?)),
                d => Err(component_err(ComponentError::canon(format!(
                    "option discriminant {d} out of bounds (expected 0 or 1)"
                )))),
            }
        } else {
            Self::load_mem(store, opts, raw as u32)
        }
    }

    fn load_mem<T>(
        store: StoreContext<'_, T>,
        opts: &NativeCanonOptions,
        ptr: u32,
    ) -> Result<Self> {
        let mem = require_memory(store, opts)?;
        check_aligned_range(store, mem, ptr, Self::MEM_ALIGN, Self::MEM_SIZE)?;
        let disc = load_discriminant(store, mem, ptr, 2)?;
        match disc {
            0 => Ok(None),
            1 => {
                let payload_off = const_align_to(1, V::MEM_ALIGN);
                let v = V::load_mem(store, opts, checked_ptr_add(ptr, payload_off)?)?;
                Ok(Some(v))
            }
            d => Err(component_err(ComponentError::canon(format!(
                "option discriminant {d} out of bounds (expected 0 or 1)"
            )))),
        }
    }
}

// -----------------------------------------------------------------------------
// `Result<T, E>`
// -----------------------------------------------------------------------------

impl<OkT: ComponentLower, ErrT: ComponentLower> ComponentLower for std::result::Result<OkT, ErrT> {
    const HAS_DIRECT_TYPED: bool = false;
    const FLAT_LEN: usize = 1 + const_max_usize(OkT::FLAT_LEN, ErrT::FLAT_LEN);
    const MEM_ALIGN: u32 = const_max_u32(1, const_max_u32(OkT::MEM_ALIGN, ErrT::MEM_ALIGN));
    const MEM_SIZE: u32 = const_align_to(
        const_align_to(1, const_max_u32(OkT::MEM_ALIGN, ErrT::MEM_ALIGN))
            + const_max_u32(OkT::MEM_SIZE, ErrT::MEM_SIZE),
        const_max_u32(1, const_max_u32(OkT::MEM_ALIGN, ErrT::MEM_ALIGN)),
    );

    type FastScalar = i32;
    type DirectCoreParams = ();

    #[inline]
    fn matches_val_type(ty: &ValType) -> bool {
        matches!(
            ty,
            ValType::Result { ok, err }
                if matches_opt_val::<OkT>(ok.as_deref()) && matches_opt_val::<ErrT>(err.as_deref())
        )
    }

    fn push_flat_types(out: &mut FlatTypeBuf) {
        out.push(CoreValType::I32);
        let mut ok_tys = FlatTypeBuf::new();
        OkT::push_flat_types(&mut ok_tys);
        let mut err_tys = FlatTypeBuf::new();
        ErrT::push_flat_types(&mut err_tys);
        let joined = join_two_flat_types(&ok_tys, &err_tys);
        for &vt in joined.as_slice() {
            out.push(vt);
        }
    }

    fn lower_flat<T>(
        self,
        store: &mut StoreContextMut<'_, T>,
        opts: &NativeCanonOptions,
        realloc: Option<TypedFunc<(i32, i32, i32, i32), i32>>,
        out: &mut FlatValBuf,
    ) -> Result<()> {
        let mut ok_tys = FlatTypeBuf::new();
        OkT::push_flat_types(&mut ok_tys);
        let mut err_tys = FlatTypeBuf::new();
        ErrT::push_flat_types(&mut err_tys);
        let joined = join_two_flat_types(&ok_tys, &err_tys);

        let mut payload_vals = FlatValBuf::new();
        let src_tys = match self {
            Ok(v) => {
                out.push(Val::I32(0))?;
                v.lower_flat(store, opts, realloc, &mut payload_vals)?;
                ok_tys
            }
            Err(e) => {
                out.push(Val::I32(1))?;
                e.lower_flat(store, opts, realloc, &mut payload_vals)?;
                err_tys
            }
        };
        for (i, &dst_ty) in joined.as_slice().iter().enumerate() {
            if i < payload_vals.len() {
                let coerced = coerce_flat_to_joined(
                    payload_vals.as_slice()[i],
                    src_tys.as_slice()[i],
                    dst_ty,
                )?;
                out.push(coerced)?;
            } else {
                out.push(zero_core_value(dst_ty))?;
            }
        }
        Ok(())
    }

    fn store_mem<T>(
        self,
        store: &mut StoreContextMut<'_, T>,
        opts: &NativeCanonOptions,
        realloc: Option<TypedFunc<(i32, i32, i32, i32), i32>>,
        ptr: u32,
    ) -> Result<()> {
        let mem = require_memory(&*store, opts)?;
        check_aligned_range(&*store, mem, ptr, Self::MEM_ALIGN, Self::MEM_SIZE)?;
        let payload_off = const_align_to(1, const_max_u32(OkT::MEM_ALIGN, ErrT::MEM_ALIGN));
        match self {
            Ok(v) => {
                store_discriminant(&mut *store, mem, ptr, 2, 0)?;
                if !OkT::IS_UNIT {
                    v.store_mem(store, opts, realloc, checked_ptr_add(ptr, payload_off)?)?;
                }
                Ok(())
            }
            Err(e) => {
                store_discriminant(&mut *store, mem, ptr, 2, 1)?;
                if !ErrT::IS_UNIT {
                    e.store_mem(store, opts, realloc, checked_ptr_add(ptr, payload_off)?)?;
                }
                Ok(())
            }
        }
    }

    fn collect_guest_allocs(
        &self,
        opts: &NativeCanonOptions,
        out: &mut Vec<(u32, u32)>,
    ) -> Result<()> {
        match self {
            Ok(v) => v.collect_guest_allocs(opts, out),
            Err(e) => e.collect_guest_allocs(opts, out),
        }
    }
}

impl<OkT: ComponentLift, ErrT: ComponentLift> ComponentLift for std::result::Result<OkT, ErrT> {
    const FLAT_LEN: usize = 1 + const_max_usize(OkT::FLAT_LEN, ErrT::FLAT_LEN);
    const MEM_ALIGN: u32 = const_max_u32(1, const_max_u32(OkT::MEM_ALIGN, ErrT::MEM_ALIGN));
    const MEM_SIZE: u32 = const_align_to(
        const_align_to(1, const_max_u32(OkT::MEM_ALIGN, ErrT::MEM_ALIGN))
            + const_max_u32(OkT::MEM_SIZE, ErrT::MEM_SIZE),
        const_max_u32(1, const_max_u32(OkT::MEM_ALIGN, ErrT::MEM_ALIGN)),
    );

    // Either flat `i32` discriminant (when Result<(), ()>) OR spilled `retptr: i32`.
    type CoreResult = i32;

    #[inline]
    fn matches_val_type(ty: &ValType) -> bool {
        matches!(
            ty,
            ValType::Result { ok, err }
                if matches_opt_lift_val::<OkT>(ok.as_deref())
                    && matches_opt_lift_val::<ErrT>(err.as_deref())
        )
    }

    fn lift_core_result<T>(
        store: StoreContext<'_, T>,
        opts: &NativeCanonOptions,
        raw: i32,
    ) -> Result<Self> {
        if Self::FLAT_LEN <= MAX_FLAT_RESULTS {
            // Only possible when OkT::FLAT_LEN == 0 && ErrT::FLAT_LEN == 0 (e.g. Result<(), ()>).
            match raw as u32 {
                0 => Ok(Ok(OkT::load_mem(store, opts, 0)?)),
                1 => Ok(Err(ErrT::load_mem(store, opts, 0)?)),
                d => Err(component_err(ComponentError::canon(format!(
                    "result discriminant {d} out of bounds (expected 0 or 1)"
                )))),
            }
        } else {
            Self::load_mem(store, opts, raw as u32)
        }
    }

    fn load_mem<T>(
        store: StoreContext<'_, T>,
        opts: &NativeCanonOptions,
        ptr: u32,
    ) -> Result<Self> {
        let mem = require_memory(store, opts)?;
        check_aligned_range(store, mem, ptr, Self::MEM_ALIGN, Self::MEM_SIZE)?;
        let disc = load_discriminant(store, mem, ptr, 2)?;
        let payload_off = const_align_to(1, const_max_u32(OkT::MEM_ALIGN, ErrT::MEM_ALIGN));
        match disc {
            0 => {
                let v = if OkT::IS_UNIT {
                    OkT::load_mem(store, opts, 0)?
                } else {
                    OkT::load_mem(store, opts, checked_ptr_add(ptr, payload_off)?)?
                };
                Ok(Ok(v))
            }
            1 => {
                let e = if ErrT::IS_UNIT {
                    ErrT::load_mem(store, opts, 0)?
                } else {
                    ErrT::load_mem(store, opts, checked_ptr_add(ptr, payload_off)?)?
                };
                Ok(Err(e))
            }
            d => Err(component_err(ComponentError::canon(format!(
                "result discriminant {d} out of bounds (expected 0 or 1)"
            )))),
        }
    }
}

// -----------------------------------------------------------------------------
// Tuples of 1 to 8 Elements
// -----------------------------------------------------------------------------

const fn tuple_layout<const N: usize>(aligns: [u32; N], sizes: [u32; N]) -> ([u32; N], u32, u32) {
    let mut offsets = [0u32; N];
    let mut cur = 0u32;
    let mut max_align = 1u32;
    let mut i = 0usize;
    while i < N {
        let a = if aligns[i] == 0 { 1 } else { aligns[i] };
        if a > max_align {
            max_align = a;
        }
        cur = const_align_to(cur, a);
        offsets[i] = cur;
        cur += sizes[i];
        i += 1;
    }
    let total = const_align_to(cur, max_align);
    (offsets, total, max_align)
}

// 1-tuple `(A,)` preserves exact single-value core result type.
impl<A: ComponentLower> ComponentLower for (A,) {
    const IS_UNIT: bool = A::IS_UNIT;
    const IS_SINGLE_FLAT_SCALAR: bool = A::IS_SINGLE_FLAT_SCALAR;
    const HAS_DIRECT_TYPED: bool = A::IS_SINGLE_FLAT_SCALAR;
    const FLAT_LEN: usize = A::FLAT_LEN;
    const MEM_ALIGN: u32 = A::MEM_ALIGN;
    const MEM_SIZE: u32 = A::MEM_SIZE;

    type FastScalar = A::FastScalar;
    type DirectCoreParams = (A::FastScalar,);

    #[inline(always)]
    fn to_fast_scalar(self) -> Self::FastScalar {
        self.0.to_fast_scalar()
    }

    #[inline(always)]
    fn to_direct_core_params<T>(
        self,
        _store: &mut StoreContextMut<'_, T>,
        _opts: &NativeCanonOptions,
        _realloc: Option<TypedFunc<(i32, i32, i32, i32), i32>>,
    ) -> Result<(A::FastScalar,)> {
        Ok((self.0.to_fast_scalar(),))
    }

    #[inline]
    fn matches_val_type(ty: &ValType) -> bool {
        matches!(ty, ValType::Tuple(v) if v.len() == 1 && A::matches_val_type(&v[0]))
    }

    #[inline]
    fn matches_params(params: &[(String, ValType)]) -> bool {
        params.len() == 1
            && (A::matches_val_type(&params[0].1) || Self::matches_val_type(&params[0].1))
    }

    #[inline]
    fn push_flat_types(out: &mut FlatTypeBuf) {
        A::push_flat_types(out);
    }

    #[inline]
    fn lower_flat<T>(
        self,
        store: &mut StoreContextMut<'_, T>,
        opts: &NativeCanonOptions,
        realloc: Option<TypedFunc<(i32, i32, i32, i32), i32>>,
        out: &mut FlatValBuf,
    ) -> Result<()> {
        self.0.lower_flat(store, opts, realloc, out)
    }

    #[inline]
    fn store_mem<T>(
        self,
        store: &mut StoreContextMut<'_, T>,
        opts: &NativeCanonOptions,
        realloc: Option<TypedFunc<(i32, i32, i32, i32), i32>>,
        ptr: u32,
    ) -> Result<()> {
        self.0.store_mem(store, opts, realloc, ptr)
    }

    #[inline]
    fn collect_guest_allocs(
        &self,
        opts: &NativeCanonOptions,
        out: &mut Vec<(u32, u32)>,
    ) -> Result<()> {
        self.0.collect_guest_allocs(opts, out)
    }
}

impl<A: ComponentLift> ComponentLift for (A,) {
    const IS_UNIT: bool = A::IS_UNIT;
    const IS_SINGLE_FLAT_SCALAR: bool = A::IS_SINGLE_FLAT_SCALAR;
    const FLAT_LEN: usize = A::FLAT_LEN;
    const MEM_ALIGN: u32 = A::MEM_ALIGN;
    const MEM_SIZE: u32 = A::MEM_SIZE;

    type CoreResult = A::CoreResult;

    #[inline]
    fn matches_val_type(ty: &ValType) -> bool {
        matches!(ty, ValType::Tuple(v) if v.len() == 1 && A::matches_val_type(&v[0]))
    }

    #[inline]
    fn matches_result(result: Option<&ValType>) -> bool {
        match result {
            Some(vt) => Self::matches_val_type(vt) || A::matches_val_type(vt),
            None => false,
        }
    }

    #[inline]
    fn lift_core_result<T>(
        store: StoreContext<'_, T>,
        opts: &NativeCanonOptions,
        raw: Self::CoreResult,
    ) -> Result<Self> {
        Ok((A::lift_core_result(store, opts, raw)?,))
    }

    #[inline]
    fn load_mem<T>(
        store: StoreContext<'_, T>,
        opts: &NativeCanonOptions,
        ptr: u32,
    ) -> Result<Self> {
        Ok((A::load_mem(store, opts, ptr)?,))
    }
}

macro_rules! impl_component_tuple {
    ($count:expr; $($name:ident : $idx:tt),+) => {
        impl<$($name: ComponentLower),+> ComponentLower for ($($name,)+) {
            const IS_SINGLE_FLAT_SCALAR: bool = false;
            const HAS_DIRECT_TYPED: bool = true $(&& $name::IS_SINGLE_FLAT_SCALAR)+;
            const FLAT_LEN: usize = 0 $(+ $name::FLAT_LEN)+;
            const MEM_ALIGN: u32 = tuple_layout::<$count>(
                [$($name::MEM_ALIGN),+],
                [$($name::MEM_SIZE),+],
            ).2;
            const MEM_SIZE: u32 = tuple_layout::<$count>(
                [$($name::MEM_ALIGN),+],
                [$($name::MEM_SIZE),+],
            ).1;

            type FastScalar = i32;
            type DirectCoreParams = ($($name::FastScalar,)+);

            #[inline(always)]
            fn to_direct_core_params<T>(
                self,
                _store: &mut StoreContextMut<'_, T>,
                _opts: &NativeCanonOptions,
                _realloc: Option<TypedFunc<(i32, i32, i32, i32), i32>>,
            ) -> Result<Self::DirectCoreParams> {
                Ok(($(self.$idx.to_fast_scalar(),)+))
            }

            fn matches_val_type(ty: &ValType) -> bool {
                matches!(
                    ty,
                    ValType::Tuple(elems)
                        if elems.len() == $count $(&& $name::matches_val_type(&elems[$idx]))+
                )
            }

            fn matches_params(params: &[(String, ValType)]) -> bool {
                (params.len() == $count $(&& $name::matches_val_type(&params[$idx].1))+)
                    || (params.len() == 1 && Self::matches_val_type(&params[0].1))
            }

            fn push_flat_types(out: &mut FlatTypeBuf) {
                $($name::push_flat_types(out);)+
            }

            fn lower_flat<T>(
                self,
                store: &mut StoreContextMut<'_, T>,
                opts: &NativeCanonOptions,
                realloc: Option<TypedFunc<(i32, i32, i32, i32), i32>>,
                out: &mut FlatValBuf,
            ) -> Result<()> {
                $(self.$idx.lower_flat(store, opts, realloc, out)?;)+
                Ok(())
            }

            fn store_mem<T>(
                self,
                store: &mut StoreContextMut<'_, T>,
                opts: &NativeCanonOptions,
                realloc: Option<TypedFunc<(i32, i32, i32, i32), i32>>,
                ptr: u32,
            ) -> Result<()> {
                let mem = require_memory(&*store, opts)?;
                let (offsets, total, align) = tuple_layout::<$count>(
                    [$($name::MEM_ALIGN),+],
                    [$($name::MEM_SIZE),+],
                );
                check_aligned_range(&*store, mem, ptr, align, total)?;
                $(
                    self.$idx.store_mem(
                        store,
                        opts,
                        realloc,
                        checked_ptr_add(ptr, offsets[$idx])?,
                    )?;
                )+
                Ok(())
            }

            fn collect_guest_allocs(
                &self,
                opts: &NativeCanonOptions,
                out: &mut Vec<(u32, u32)>,
            ) -> Result<()> {
                $(self.$idx.collect_guest_allocs(opts, out)?;)+
                Ok(())
            }
        }

        impl<$($name: ComponentLift),+> ComponentLift for ($($name,)+) {
            const FLAT_LEN: usize = 0 $(+ $name::FLAT_LEN)+;
            const MEM_ALIGN: u32 = tuple_layout::<$count>(
                [$($name::MEM_ALIGN),+],
                [$($name::MEM_SIZE),+],
            ).2;
            const MEM_SIZE: u32 = tuple_layout::<$count>(
                [$($name::MEM_ALIGN),+],
                [$($name::MEM_SIZE),+],
            ).1;

            // Multi-element tuples always have >= 2 flat values (> MAX_FLAT_RESULTS = 1) or
            // zero-sized unit elements; non-unit 2..8 tuples spill via `retptr: i32`.
            type CoreResult = i32;

            fn matches_val_type(ty: &ValType) -> bool {
                matches!(
                    ty,
                    ValType::Tuple(elems)
                        if elems.len() == $count $(&& $name::matches_val_type(&elems[$idx]))+
                )
            }

            fn lift_core_result<T>(
                store: StoreContext<'_, T>,
                opts: &NativeCanonOptions,
                raw: i32,
            ) -> Result<Self> {
                Self::load_mem(store, opts, raw as u32)
            }

            fn load_mem<T>(
                store: StoreContext<'_, T>,
                opts: &NativeCanonOptions,
                ptr: u32,
            ) -> Result<Self> {
                let mem = require_memory(store, opts)?;
                let (offsets, total, align) = tuple_layout::<$count>(
                    [$($name::MEM_ALIGN),+],
                    [$($name::MEM_SIZE),+],
                );
                check_aligned_range(store, mem, ptr, align, total)?;
                Ok(($($name::load_mem(store, opts, checked_ptr_add(ptr, offsets[$idx])?)?,)+))
            }
        }
    };
}

impl_component_tuple!(2; A: 0, B: 1);
impl_component_tuple!(3; A: 0, B: 1, C: 2);
impl_component_tuple!(4; A: 0, B: 1, C: 2, D: 3);
impl_component_tuple!(5; A: 0, B: 1, C: 2, D: 3, E: 4);
impl_component_tuple!(6; A: 0, B: 1, C: 2, D: 3, E: 4, F: 5);
impl_component_tuple!(7; A: 0, B: 1, C: 2, D: 3, E: 4, F: 5, G: 6);
impl_component_tuple!(8; A: 0, B: 1, C: 2, D: 3, E: 4, F: 5, G: 6, H: 7);

// -----------------------------------------------------------------------------
// Pre-Resolved Core Call Dispatch & `TypedComponentFunc<P, R>`
// -----------------------------------------------------------------------------

type I32x7 = (i32, i32, i32, i32, i32, i32, i32);
type I32x8 = (i32, i32, i32, i32, i32, i32, i32, i32);
type I32x9 = (i32, i32, i32, i32, i32, i32, i32, i32, i32);
type I32x10 = (i32, i32, i32, i32, i32, i32, i32, i32, i32, i32);

#[derive(Clone, Copy)]
enum ResolvedFlatCore<R: WasmResults + Copy> {
    P0(TypedFunc<(), R>),
    P1I32(TypedFunc<i32, R>),
    P1I64(TypedFunc<i64, R>),
    P1F32(TypedFunc<f32, R>),
    P1F64(TypedFunc<f64, R>),
    P2I32I32(TypedFunc<(i32, i32), R>),
    P2I32I64(TypedFunc<(i32, i64), R>),
    P2I32F32(TypedFunc<(i32, f32), R>),
    P2I32F64(TypedFunc<(i32, f64), R>),
    P2I64I32(TypedFunc<(i64, i32), R>),
    P2I64I64(TypedFunc<(i64, i64), R>),
    P3AllI32(TypedFunc<(i32, i32, i32), R>),
    P3I32I32I64(TypedFunc<(i32, i32, i64), R>),
    P3I32I32F32(TypedFunc<(i32, i32, f32), R>),
    P3I32I32F64(TypedFunc<(i32, i32, f64), R>),
    P3I32I64I32(TypedFunc<(i32, i64, i32), R>),
    P3I64I32I32(TypedFunc<(i64, i32, i32), R>),
    P4AllI32(TypedFunc<(i32, i32, i32, i32), R>),
    P5AllI32(TypedFunc<(i32, i32, i32, i32, i32), R>),
    P6AllI32(TypedFunc<(i32, i32, i32, i32, i32, i32), R>),
    P7AllI32(TypedFunc<I32x7, R>),
    P8AllI32(TypedFunc<I32x8, R>),
    P9AllI32(TypedFunc<I32x9, R>),
    P10AllI32(TypedFunc<I32x10, R>),
    Dynamic(Func),
}

impl<R: WasmResults + Copy + Send + 'static> ResolvedFlatCore<R> {
    fn resolve(store: impl AsContext, func: Func, param_tys: &[CoreValType]) -> Result<Self> {
        use CoreValType::{F32, F64, I32, I64};
        let resolved = match param_tys {
            [] => Self::P0(func.typed(store)?),
            [I32] => Self::P1I32(func.typed(store)?),
            [I64] => Self::P1I64(func.typed(store)?),
            [F32] => Self::P1F32(func.typed(store)?),
            [F64] => Self::P1F64(func.typed(store)?),
            [I32, I32] => Self::P2I32I32(func.typed(store)?),
            [I32, I64] => Self::P2I32I64(func.typed(store)?),
            [I32, F32] => Self::P2I32F32(func.typed(store)?),
            [I32, F64] => Self::P2I32F64(func.typed(store)?),
            [I64, I32] => Self::P2I64I32(func.typed(store)?),
            [I64, I64] => Self::P2I64I64(func.typed(store)?),
            [I32, I32, I32] => Self::P3AllI32(func.typed(store)?),
            [I32, I32, I64] => Self::P3I32I32I64(func.typed(store)?),
            [I32, I32, F32] => Self::P3I32I32F32(func.typed(store)?),
            [I32, I32, F64] => Self::P3I32I32F64(func.typed(store)?),
            [I32, I64, I32] => Self::P3I32I64I32(func.typed(store)?),
            [I64, I32, I32] => Self::P3I64I32I32(func.typed(store)?),
            [I32, I32, I32, I32] => Self::P4AllI32(func.typed(store)?),
            [I32, I32, I32, I32, I32] => Self::P5AllI32(func.typed(store)?),
            [I32, I32, I32, I32, I32, I32] => Self::P6AllI32(func.typed(store)?),
            [I32, I32, I32, I32, I32, I32, I32] => Self::P7AllI32(func.typed(store)?),
            [I32, I32, I32, I32, I32, I32, I32, I32] => Self::P8AllI32(func.typed(store)?),
            [I32, I32, I32, I32, I32, I32, I32, I32, I32] => Self::P9AllI32(func.typed(store)?),
            [I32, I32, I32, I32, I32, I32, I32, I32, I32, I32] => {
                Self::P10AllI32(func.typed(store)?)
            }
            _ => Self::Dynamic(func),
        };
        Ok(resolved)
    }

    #[inline]
    fn is_typed(&self) -> bool {
        !matches!(self, Self::Dynamic(_))
    }

    fn call(&self, mut store: impl AsContextMut, args: &[Val]) -> Result<R> {
        match *self {
            Self::P0(f) => f.call(store, ()),
            Self::P1I32(f) => f.call(store, expect_i32(args[0])?),
            Self::P1I64(f) => f.call(store, expect_i64(args[0])?),
            Self::P1F32(f) => f.call(store, f32::from_bits(expect_f32(args[0])?)),
            Self::P1F64(f) => f.call(store, f64::from_bits(expect_f64(args[0])?)),
            Self::P2I32I32(f) => f.call(store, (expect_i32(args[0])?, expect_i32(args[1])?)),
            Self::P2I32I64(f) => f.call(store, (expect_i32(args[0])?, expect_i64(args[1])?)),
            Self::P2I32F32(f) => f.call(
                store,
                (expect_i32(args[0])?, f32::from_bits(expect_f32(args[1])?)),
            ),
            Self::P2I32F64(f) => f.call(
                store,
                (expect_i32(args[0])?, f64::from_bits(expect_f64(args[1])?)),
            ),
            Self::P2I64I32(f) => f.call(store, (expect_i64(args[0])?, expect_i32(args[1])?)),
            Self::P2I64I64(f) => f.call(store, (expect_i64(args[0])?, expect_i64(args[1])?)),
            Self::P3AllI32(f) => f.call(
                store,
                (
                    expect_i32(args[0])?,
                    expect_i32(args[1])?,
                    expect_i32(args[2])?,
                ),
            ),
            Self::P3I32I32I64(f) => f.call(
                store,
                (
                    expect_i32(args[0])?,
                    expect_i32(args[1])?,
                    expect_i64(args[2])?,
                ),
            ),
            Self::P3I32I32F32(f) => f.call(
                store,
                (
                    expect_i32(args[0])?,
                    expect_i32(args[1])?,
                    f32::from_bits(expect_f32(args[2])?),
                ),
            ),
            Self::P3I32I32F64(f) => f.call(
                store,
                (
                    expect_i32(args[0])?,
                    expect_i32(args[1])?,
                    f64::from_bits(expect_f64(args[2])?),
                ),
            ),
            Self::P3I32I64I32(f) => f.call(
                store,
                (
                    expect_i32(args[0])?,
                    expect_i64(args[1])?,
                    expect_i32(args[2])?,
                ),
            ),
            Self::P3I64I32I32(f) => f.call(
                store,
                (
                    expect_i64(args[0])?,
                    expect_i32(args[1])?,
                    expect_i32(args[2])?,
                ),
            ),
            Self::P4AllI32(f) => f.call(
                store,
                (
                    expect_i32(args[0])?,
                    expect_i32(args[1])?,
                    expect_i32(args[2])?,
                    expect_i32(args[3])?,
                ),
            ),
            Self::P5AllI32(f) => f.call(
                store,
                (
                    expect_i32(args[0])?,
                    expect_i32(args[1])?,
                    expect_i32(args[2])?,
                    expect_i32(args[3])?,
                    expect_i32(args[4])?,
                ),
            ),
            Self::P6AllI32(f) => f.call(
                store,
                (
                    expect_i32(args[0])?,
                    expect_i32(args[1])?,
                    expect_i32(args[2])?,
                    expect_i32(args[3])?,
                    expect_i32(args[4])?,
                    expect_i32(args[5])?,
                ),
            ),
            Self::P7AllI32(f) => f.call(
                store,
                (
                    expect_i32(args[0])?,
                    expect_i32(args[1])?,
                    expect_i32(args[2])?,
                    expect_i32(args[3])?,
                    expect_i32(args[4])?,
                    expect_i32(args[5])?,
                    expect_i32(args[6])?,
                ),
            ),
            Self::P8AllI32(f) => f.call(
                store,
                (
                    expect_i32(args[0])?,
                    expect_i32(args[1])?,
                    expect_i32(args[2])?,
                    expect_i32(args[3])?,
                    expect_i32(args[4])?,
                    expect_i32(args[5])?,
                    expect_i32(args[6])?,
                    expect_i32(args[7])?,
                ),
            ),
            Self::P9AllI32(f) => f.call(
                store,
                (
                    expect_i32(args[0])?,
                    expect_i32(args[1])?,
                    expect_i32(args[2])?,
                    expect_i32(args[3])?,
                    expect_i32(args[4])?,
                    expect_i32(args[5])?,
                    expect_i32(args[6])?,
                    expect_i32(args[7])?,
                    expect_i32(args[8])?,
                ),
            ),
            Self::P10AllI32(f) => f.call(
                store,
                (
                    expect_i32(args[0])?,
                    expect_i32(args[1])?,
                    expect_i32(args[2])?,
                    expect_i32(args[3])?,
                    expect_i32(args[4])?,
                    expect_i32(args[5])?,
                    expect_i32(args[6])?,
                    expect_i32(args[7])?,
                    expect_i32(args[8])?,
                    expect_i32(args[9])?,
                ),
            ),
            Self::Dynamic(f) => {
                let res_tys = R::val_types();
                let mut rets = [Val::I32(0); 1];
                let out_slice = if res_tys.is_empty() {
                    &mut rets[..0]
                } else {
                    rets[0] = match res_tys[0] {
                        wtime_aot_host::ValType::I32 => Val::I32(0),
                        wtime_aot_host::ValType::I64 => Val::I64(0),
                        wtime_aot_host::ValType::F32 => Val::F32(0),
                        wtime_aot_host::ValType::F64 => Val::F64(0),
                        _ => Val::I32(0),
                    };
                    &mut rets[..1]
                };
                f.call(&mut store, args, out_slice)?;
                val_slice_to_core_result(out_slice)
            }
        }
    }

    async fn call_async<T: Send + 'static>(&self, store: &mut Store<T>, args: &[Val]) -> Result<R> {
        match *self {
            Self::P0(f) => f.call_async(store, ()).await,
            Self::P1I32(f) => f.call_async(store, expect_i32(args[0])?).await,
            Self::P1I64(f) => f.call_async(store, expect_i64(args[0])?).await,
            Self::P1F32(f) => {
                f.call_async(store, f32::from_bits(expect_f32(args[0])?))
                    .await
            }
            Self::P1F64(f) => {
                f.call_async(store, f64::from_bits(expect_f64(args[0])?))
                    .await
            }
            Self::P2I32I32(f) => {
                f.call_async(store, (expect_i32(args[0])?, expect_i32(args[1])?))
                    .await
            }
            Self::P2I32I64(f) => {
                f.call_async(store, (expect_i32(args[0])?, expect_i64(args[1])?))
                    .await
            }
            Self::P2I32F32(f) => {
                f.call_async(
                    store,
                    (expect_i32(args[0])?, f32::from_bits(expect_f32(args[1])?)),
                )
                .await
            }
            Self::P2I32F64(f) => {
                f.call_async(
                    store,
                    (expect_i32(args[0])?, f64::from_bits(expect_f64(args[1])?)),
                )
                .await
            }
            Self::P2I64I32(f) => {
                f.call_async(store, (expect_i64(args[0])?, expect_i32(args[1])?))
                    .await
            }
            Self::P2I64I64(f) => {
                f.call_async(store, (expect_i64(args[0])?, expect_i64(args[1])?))
                    .await
            }
            Self::P3AllI32(f) => {
                f.call_async(
                    store,
                    (
                        expect_i32(args[0])?,
                        expect_i32(args[1])?,
                        expect_i32(args[2])?,
                    ),
                )
                .await
            }
            Self::P3I32I32I64(f) => {
                f.call_async(
                    store,
                    (
                        expect_i32(args[0])?,
                        expect_i32(args[1])?,
                        expect_i64(args[2])?,
                    ),
                )
                .await
            }
            Self::P3I32I32F32(f) => {
                f.call_async(
                    store,
                    (
                        expect_i32(args[0])?,
                        expect_i32(args[1])?,
                        f32::from_bits(expect_f32(args[2])?),
                    ),
                )
                .await
            }
            Self::P3I32I32F64(f) => {
                f.call_async(
                    store,
                    (
                        expect_i32(args[0])?,
                        expect_i32(args[1])?,
                        f64::from_bits(expect_f64(args[2])?),
                    ),
                )
                .await
            }
            Self::P3I32I64I32(f) => {
                f.call_async(
                    store,
                    (
                        expect_i32(args[0])?,
                        expect_i64(args[1])?,
                        expect_i32(args[2])?,
                    ),
                )
                .await
            }
            Self::P3I64I32I32(f) => {
                f.call_async(
                    store,
                    (
                        expect_i64(args[0])?,
                        expect_i32(args[1])?,
                        expect_i32(args[2])?,
                    ),
                )
                .await
            }
            Self::P4AllI32(f) => {
                f.call_async(
                    store,
                    (
                        expect_i32(args[0])?,
                        expect_i32(args[1])?,
                        expect_i32(args[2])?,
                        expect_i32(args[3])?,
                    ),
                )
                .await
            }
            Self::P5AllI32(f) => {
                f.call_async(
                    store,
                    (
                        expect_i32(args[0])?,
                        expect_i32(args[1])?,
                        expect_i32(args[2])?,
                        expect_i32(args[3])?,
                        expect_i32(args[4])?,
                    ),
                )
                .await
            }
            Self::P6AllI32(f) => {
                f.call_async(
                    store,
                    (
                        expect_i32(args[0])?,
                        expect_i32(args[1])?,
                        expect_i32(args[2])?,
                        expect_i32(args[3])?,
                        expect_i32(args[4])?,
                        expect_i32(args[5])?,
                    ),
                )
                .await
            }
            Self::P7AllI32(f) => {
                f.call_async(
                    store,
                    (
                        expect_i32(args[0])?,
                        expect_i32(args[1])?,
                        expect_i32(args[2])?,
                        expect_i32(args[3])?,
                        expect_i32(args[4])?,
                        expect_i32(args[5])?,
                        expect_i32(args[6])?,
                    ),
                )
                .await
            }
            Self::P8AllI32(f) => {
                f.call_async(
                    store,
                    (
                        expect_i32(args[0])?,
                        expect_i32(args[1])?,
                        expect_i32(args[2])?,
                        expect_i32(args[3])?,
                        expect_i32(args[4])?,
                        expect_i32(args[5])?,
                        expect_i32(args[6])?,
                        expect_i32(args[7])?,
                    ),
                )
                .await
            }
            Self::P9AllI32(f) => {
                f.call_async(
                    store,
                    (
                        expect_i32(args[0])?,
                        expect_i32(args[1])?,
                        expect_i32(args[2])?,
                        expect_i32(args[3])?,
                        expect_i32(args[4])?,
                        expect_i32(args[5])?,
                        expect_i32(args[6])?,
                        expect_i32(args[7])?,
                        expect_i32(args[8])?,
                    ),
                )
                .await
            }
            Self::P10AllI32(f) => {
                f.call_async(
                    store,
                    (
                        expect_i32(args[0])?,
                        expect_i32(args[1])?,
                        expect_i32(args[2])?,
                        expect_i32(args[3])?,
                        expect_i32(args[4])?,
                        expect_i32(args[5])?,
                        expect_i32(args[6])?,
                        expect_i32(args[7])?,
                        expect_i32(args[8])?,
                        expect_i32(args[9])?,
                    ),
                )
                .await
            }
            Self::Dynamic(f) => {
                let raw = call_core_func_async_typed(store, f, args).await?;
                val_slice_to_core_result(&raw)
            }
        }
    }
}

/// Converts a 0-or-1-element `Val` slice into a concrete `WasmResults` scalar/unit using
/// `std::any::Any` downcasting (used only on the rare 11..16 flat-param fallback).
fn val_slice_to_core_result<R: WasmResults + 'static>(slice: &[Val]) -> Result<R> {
    let mut boxed: Box<dyn std::any::Any> = match slice {
        [] => Box::new(()),
        [Val::I32(v)] => Box::new(*v),
        [Val::I64(v)] => Box::new(*v),
        [Val::F32(bits)] => Box::new(f32::from_bits(*bits)),
        [Val::F64(bits)] => Box::new(f64::from_bits(*bits)),
        other => {
            return Err(component_err(ComponentError::canon(format!(
                "unexpected core return value {other:?} in typed component call"
            ))));
        }
    };
    if let Ok(r) = boxed.downcast::<R>() {
        return Ok(*r);
    }
    boxed = Box::new(());
    let _ = boxed;
    Err(component_err(ComponentError::canon(
        "core return value type mismatch in typed component call",
    )))
}

enum TypedCoreDispatch<P: ComponentLower, R: ComponentLift> {
    /// Zero-allocation direct `wtime_aot_host::TypedFunc<P::DirectCoreParams, R::CoreResult>`.
    Direct(TypedFunc<P::DirectCoreParams, R::CoreResult>),
    /// Spilled parameter buffer (`> MAX_FLAT_PARAMS`): single `i32` arg pointer.
    SpilledParams {
        func: TypedFunc<i32, R::CoreResult>,
        align: u32,
        size: u32,
    },
    /// Flat compound params (e.g. mixed tuples / `Option` / `Result`) using stack `FlatValBuf`.
    FlatCompound(ResolvedFlatCore<R::CoreResult>),
}

impl<P: ComponentLower, R: ComponentLift> Clone for TypedCoreDispatch<P, R> {
    fn clone(&self) -> Self {
        match self {
            Self::Direct(f) => Self::Direct(*f),
            Self::SpilledParams { func, align, size } => Self::SpilledParams {
                func: *func,
                align: *align,
                size: *size,
            },
            Self::FlatCompound(f) => Self::FlatCompound(*f),
        }
    }
}

/// A statically validated, zero-allocation typed handle to an exported native AOT Component Model
/// function.
///
/// Created via [`crate::NativeComponentInstance::get_typed_func`] or
/// [`crate::NativeComponentInstance::get_interface_typed_func`]. Type checking against the
/// component's [`ComponentFuncType`] happens once at lookup time; subsequent calls bypass
/// [`crate::ComponentVal`] completely.
pub struct TypedComponentFunc<P: ComponentLower, R: ComponentLift> {
    dispatch: TypedCoreDispatch<P, R>,
    realloc: Option<TypedFunc<(i32, i32, i32, i32), i32>>,
    post_return: Option<TypedFunc<R::CoreResult, ()>>,
    opts: NativeCanonOptions,
    ty: ComponentFuncType,
    _marker: PhantomData<fn(P) -> R>,
}

impl<P: ComponentLower, R: ComponentLift> Clone for TypedComponentFunc<P, R> {
    fn clone(&self) -> Self {
        Self {
            dispatch: self.dispatch.clone(),
            realloc: self.realloc,
            post_return: self.post_return,
            opts: self.opts.clone(),
            ty: self.ty.clone(),
            _marker: PhantomData,
        }
    }
}

impl<P: ComponentLower, R: ComponentLift> std::fmt::Debug for TypedComponentFunc<P, R> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("TypedComponentFunc")
            .field("ty", &self.ty)
            .field("direct_typed", &self.uses_direct_typed_func())
            .finish()
    }
}

impl<P: ComponentLower, R: ComponentLift> TypedComponentFunc<P, R> {
    /// Validates `func` against `(P, R)` and resolves the underlying [`wtime_aot_host::TypedFunc`]
    /// handles once.
    pub(crate) fn from_component_func<T>(
        store: impl AsContext,
        func: &NativeComponentFunc<T>,
    ) -> Result<Self> {
        let NativeComponentFunc::Lifted {
            core_func,
            ty,
            opts,
            is_async,
            ..
        } = func
        else {
            return Err(component_err(ComponentError::link(
                "TypedComponentFunc requires a canon-lifted guest component function",
            )));
        };
        if *is_async || ty.is_async {
            return Err(component_err(ComponentError::link(
                "TypedComponentFunc does not support async canon lift (task.return) functions; use call_async instead",
            )));
        }

        if !P::matches_params(&ty.params) {
            return Err(component_err(ComponentError::canon(format!(
                "typed component function parameter mismatch: component expects {:?}",
                ty.params
            ))));
        }
        if !R::matches_result(ty.result.as_ref()) {
            return Err(component_err(ComponentError::canon(format!(
                "typed component function result mismatch: component expects {:?}",
                ty.result
            ))));
        }

        let flat_param_types: Vec<CoreValType> = ty
            .params
            .iter()
            .flat_map(|(_, vt)| flat_types(vt))
            .collect();

        let dispatch = if flat_param_types.len() > MAX_FLAT_PARAMS {
            let f = core_func.typed::<i32, R::CoreResult>(&store)?;
            TypedCoreDispatch::SpilledParams {
                func: f,
                align: P::MEM_ALIGN,
                size: P::MEM_SIZE,
            }
        } else if P::HAS_DIRECT_TYPED {
            let f = core_func.typed::<P::DirectCoreParams, R::CoreResult>(&store)?;
            TypedCoreDispatch::Direct(f)
        } else {
            let resolved = ResolvedFlatCore::resolve(&store, *core_func, &flat_param_types)?;
            TypedCoreDispatch::FlatCompound(resolved)
        };

        let realloc = match opts.realloc {
            Some(rf) => Some(rf.typed::<(i32, i32, i32, i32), i32>(&store)?),
            None => None,
        };
        let post_return = match opts.post_return {
            Some(pr) => Some(pr.typed::<R::CoreResult, ()>(&store)?),
            None => None,
        };

        Ok(Self {
            dispatch,
            realloc,
            post_return,
            opts: (**opts).clone(),
            ty: (**ty).clone(),
            _marker: PhantomData,
        })
    }

    /// Returns the validated [`ComponentFuncType`] of this handle.
    #[inline]
    pub fn ty(&self) -> &ComponentFuncType {
        &self.ty
    }

    /// Returns `true` if this handle invokes a pre-resolved [`wtime_aot_host::TypedFunc`] directly
    /// without dynamic `Func::call` dispatch.
    #[inline]
    pub fn uses_direct_typed_func(&self) -> bool {
        match &self.dispatch {
            TypedCoreDispatch::Direct(_) | TypedCoreDispatch::SpilledParams { .. } => true,
            TypedCoreDispatch::FlatCompound(r) => r.is_typed(),
        }
    }

    /// Invokes this typed component function synchronously inside `store`.
    ///
    /// For flat scalar and unit signatures (no linear memory spill or string/list allocation),
    /// this call performs **zero heap allocations**.
    #[inline]
    pub fn call(&self, mut store: impl AsContextMut, params: P) -> Result<R> {
        let mut ctx = store.as_context_mut();
        let raw_result = match &self.dispatch {
            TypedCoreDispatch::Direct(typed_fn) => {
                let core_params =
                    params.to_direct_core_params(&mut ctx, &self.opts, self.realloc)?;
                typed_fn
                    .call(&mut ctx, core_params)
                    .map_err(trap_uncaught_wasm_exception)?
            }
            TypedCoreDispatch::SpilledParams { func, align, size } => {
                let ptr = alloc_guest_typed(&mut ctx, &self.opts, self.realloc, *align, *size)?;
                params.store_mem(&mut ctx, &self.opts, self.realloc, ptr)?;
                func.call(&mut ctx, ptr as i32)
                    .map_err(trap_uncaught_wasm_exception)?
            }
            TypedCoreDispatch::FlatCompound(resolved) => {
                let mut flat_args = FlatValBuf::new();
                params.lower_flat(&mut ctx, &self.opts, self.realloc, &mut flat_args)?;
                resolved
                    .call(&mut ctx, flat_args.as_slice())
                    .map_err(trap_uncaught_wasm_exception)?
            }
        };

        let lifted = R::lift_core_result(ctx.as_context(), &self.opts, raw_result)?;
        if let Some(pr) = self.post_return {
            let _may_leave = MayLeaveGuard::enter(self.opts.may_leave.as_ref());
            pr.call(&mut ctx, raw_result)
                .map_err(trap_uncaught_wasm_exception)?;
        }
        Ok(lifted)
    }

    /// Invokes this typed component function asynchronously on a managed, guard-page-protected
    /// guest fiber (`wtime_aot_host::TypedFunc::call_async`).
    ///
    /// Executes `cabi_realloc`, the target component export, and any `post-return` cleanup
    /// asynchronously on managed guest fibers while enforcing `may_leave` and component exception
    /// boundaries.
    ///
    /// Returns a `!Send` [`ComponentCallAsync`] future that cooperatively yields `Poll::Pending`
    /// whenever the guest suspends inside async WASI Preview 2 I/O (`wasi:io/poll`, sockets,
    /// outbound HTTP) or reaches `Store::fuel_async_yield_interval`.
    pub fn call_async<'a, T: Send + 'static>(
        &'a self,
        store: &'a mut Store<T>,
        params: P,
    ) -> ComponentCallAsync<'a, R>
    where
        P: 'a,
        R: 'a,
    {
        ComponentCallAsync::new(async move {
            let mut allocs = Vec::new();
            if let TypedCoreDispatch::SpilledParams { align, size, .. } = &self.dispatch
                && *size > 0
            {
                allocs.push((*align, *size));
            }
            params.collect_guest_allocs(&self.opts, &mut allocs)?;
            let prealloc =
                prealloc_guest_ptrs_async(&mut *store, &self.opts, self.realloc, &allocs).await?;

            let raw_result = match &self.dispatch {
                TypedCoreDispatch::Direct(typed_fn) => {
                    let core_params = {
                        let _prealloc_guard = PreallocGuestGuard::enter(prealloc);
                        let mut ctx = store.as_context_mut();
                        params.to_direct_core_params(&mut ctx, &self.opts, self.realloc)?
                    };
                    typed_fn
                        .call_async(&mut *store, core_params)
                        .await
                        .map_err(trap_uncaught_wasm_exception)?
                }
                TypedCoreDispatch::SpilledParams { func, align, size } => {
                    let ptr = {
                        let _prealloc_guard = PreallocGuestGuard::enter(prealloc);
                        let mut ctx = store.as_context_mut();
                        let p =
                            alloc_guest_typed(&mut ctx, &self.opts, self.realloc, *align, *size)?;
                        params.store_mem(&mut ctx, &self.opts, self.realloc, p)?;
                        p
                    };
                    func.call_async(&mut *store, ptr as i32)
                        .await
                        .map_err(trap_uncaught_wasm_exception)?
                }
                TypedCoreDispatch::FlatCompound(resolved) => {
                    let mut flat_args = FlatValBuf::new();
                    {
                        let _prealloc_guard = PreallocGuestGuard::enter(prealloc);
                        let mut ctx = store.as_context_mut();
                        params.lower_flat(&mut ctx, &self.opts, self.realloc, &mut flat_args)?;
                    }
                    resolved
                        .call_async(&mut *store, flat_args.as_slice())
                        .await
                        .map_err(trap_uncaught_wasm_exception)?
                }
            };

            let lifted = R::lift_core_result(store.as_context(), &self.opts, raw_result)?;
            if let Some(pr) = self.post_return {
                let _may_leave = MayLeaveGuard::enter(self.opts.may_leave.as_ref());
                pr.call_async(&mut *store, raw_result)
                    .await
                    .map_err(trap_uncaught_wasm_exception)?;
            }
            Ok(lifted)
        })
    }
}
