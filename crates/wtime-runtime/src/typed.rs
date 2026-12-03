use std::{
    fmt,
    hash::{Hash, Hasher},
    marker::PhantomData,
    ops::{Deref, DerefMut},
};

use super::*;

mod sealed {
    pub trait Sealed {}
}

/// A single WebAssembly scalar or vector value with a fixed [`ValType`].
///
/// Implemented for `i32`, `u32`, `i64`, `u64`, `f32`, `f64`, and [`V128`].
/// This trait is sealed so signature encodings remain sound across minor releases.
pub trait WasmTy: sealed::Sealed + Copy + 'static {
    /// The static WebAssembly [`ValType`] represented by `Self`.
    const VAL_TYPE: ValType;

    /// Converts `self` into a runtime [`Value`].
    fn into_value(self) -> Value;

    /// Decodes `Self` from a runtime [`Value`], returning an [`ErrorKind::Host`] error on mismatch.
    fn from_value(value: Value) -> Result<Self>;
}

macro_rules! impl_wasm_ty {
    ($ty:ty, $val_type:expr, $into:expr, $pat:pat => $from:expr, $name:literal) => {
        impl sealed::Sealed for $ty {}

        impl WasmTy for $ty {
            const VAL_TYPE: ValType = $val_type;

            #[inline]
            fn into_value(self) -> Value {
                let convert: fn($ty) -> Value = $into;
                convert(self)
            }

            #[inline]
            fn from_value(value: Value) -> Result<Self> {
                match value {
                    $pat => Ok($from),
                    other => Err(err(
                        ErrorKind::Host,
                        format!("expected WebAssembly {} value, got {:?}", $name, other.ty()),
                    )),
                }
            }
        }
    };
}

impl_wasm_ty!(i32, ValType::I32, Value::I32, Value::I32(v) => v, "i32");
impl_wasm_ty!(u32, ValType::I32, |v: u32| Value::I32(v as i32), Value::I32(v) => v as u32, "i32");
impl_wasm_ty!(i64, ValType::I64, Value::I64, Value::I64(v) => v, "i64");
impl_wasm_ty!(u64, ValType::I64, |v: u64| Value::I64(v as i64), Value::I64(v) => v as u64, "i64");
impl_wasm_ty!(
    f32,
    ValType::F32,
    |v: f32| Value::F32(v.to_bits()),
    Value::F32(bits) => f32::from_bits(bits),
    "f32"
);
impl_wasm_ty!(
    f64,
    ValType::F64,
    |v: f64| Value::F64(v.to_bits()),
    Value::F64(bits) => f64::from_bits(bits),
    "f64"
);
impl_wasm_ty!(V128, ValType::V128, Value::V128, Value::V128(v) => v, "v128");

/// A static WebAssembly parameter list: `()`, a single [`WasmTy`], or a tuple of up to 8 [`WasmTy`] values.
///
/// Used by [`TypedFunc`] and typed host function constructors to validate signatures ahead of time
/// and marshal arguments without intermediate heap allocations.
pub trait WasmParams: sealed::Sealed + 'static {
    /// Number of WebAssembly parameter values encoded by `Self`.
    const ARITY: usize;

    /// Returns the static WebAssembly parameter types in declaration order.
    fn val_types() -> Vec<ValType>;

    /// Returns `true` if `types` matches the exact parameter signature of `Self`.
    fn matches_types(types: &[ValType]) -> bool;

    /// Marshals `self` onto a stack slice of [`Value`]s and invokes `f`.
    fn with_values<R>(self, f: impl FnOnce(&[Value]) -> R) -> R;

    /// Decodes `Self` from a slice of runtime [`Value`]s.
    fn from_values(values: &[Value]) -> Result<Self>
    where
        Self: Sized;
}

/// A static WebAssembly result list: `()`, a single [`WasmTy`], or a tuple of up to 8 [`WasmTy`] values.
///
/// Used by [`TypedFunc`] and typed host function constructors to validate signatures ahead of time
/// and convert multi-value results cleanly into native Rust values.
pub trait WasmResults: sealed::Sealed + 'static {
    /// Number of WebAssembly result values encoded by `Self`.
    const ARITY: usize;

    /// Returns the static WebAssembly result types in declaration order.
    fn val_types() -> Vec<ValType>;

    /// Returns `true` if `types` matches the exact result signature of `Self`.
    fn matches_types(types: &[ValType]) -> bool;

    /// Encodes `self` into a vector of runtime [`Value`]s.
    fn into_values(self) -> Vec<Value>;

    /// Decodes `Self` from a slice of runtime [`Value`]s.
    fn from_values(values: &[Value]) -> Result<Self>
    where
        Self: Sized;
}

impl sealed::Sealed for () {}

impl WasmParams for () {
    const ARITY: usize = 0;

    fn val_types() -> Vec<ValType> {
        Vec::new()
    }

    #[inline]
    fn matches_types(types: &[ValType]) -> bool {
        types.is_empty()
    }

    #[inline]
    fn with_values<R>(self, f: impl FnOnce(&[Value]) -> R) -> R {
        f(&[])
    }

    #[inline]
    fn from_values(values: &[Value]) -> Result<Self> {
        if !values.is_empty() {
            return Err(err(
                ErrorKind::Host,
                format!("expected 0 parameters, got {}", values.len()),
            ));
        }
        Ok(())
    }
}

impl WasmResults for () {
    const ARITY: usize = 0;

    fn val_types() -> Vec<ValType> {
        Vec::new()
    }

    #[inline]
    fn matches_types(types: &[ValType]) -> bool {
        types.is_empty()
    }

    #[inline]
    fn into_values(self) -> Vec<Value> {
        Vec::new()
    }

    #[inline]
    fn from_values(values: &[Value]) -> Result<Self> {
        if !values.is_empty() {
            return Err(err(
                ErrorKind::Host,
                format!("expected 0 results, got {}", values.len()),
            ));
        }
        Ok(())
    }
}

macro_rules! impl_single_wasm_io {
    ($($ty:ty),+ $(,)?) => {
        $(
            impl WasmParams for $ty {
                const ARITY: usize = 1;

                fn val_types() -> Vec<ValType> {
                    vec![<$ty as WasmTy>::VAL_TYPE]
                }

                #[inline]
                fn matches_types(types: &[ValType]) -> bool {
                    types == [<$ty as WasmTy>::VAL_TYPE]
                }

                #[inline]
                fn with_values<R>(self, f: impl FnOnce(&[Value]) -> R) -> R {
                    let values = [self.into_value()];
                    f(&values)
                }

                #[inline]
                fn from_values(values: &[Value]) -> Result<Self> {
                    let [v] = values else {
                        return Err(err(
                            ErrorKind::Host,
                            format!("expected 1 parameter, got {}", values.len()),
                        ));
                    };
                    <$ty as WasmTy>::from_value(*v)
                }
            }

            impl WasmResults for $ty {
                const ARITY: usize = 1;

                fn val_types() -> Vec<ValType> {
                    vec![<$ty as WasmTy>::VAL_TYPE]
                }

                #[inline]
                fn matches_types(types: &[ValType]) -> bool {
                    types == [<$ty as WasmTy>::VAL_TYPE]
                }

                #[inline]
                fn into_values(self) -> Vec<Value> {
                    vec![self.into_value()]
                }

                #[inline]
                fn from_values(values: &[Value]) -> Result<Self> {
                    let [v] = values else {
                        return Err(err(
                            ErrorKind::Host,
                            format!("expected 1 result, got {}", values.len()),
                        ));
                    };
                    <$ty as WasmTy>::from_value(*v)
                }
            }
        )+
    };
}

impl_single_wasm_io!(i32, u32, i64, u64, f32, f64, V128);

macro_rules! impl_tuple_wasm_io {
    ($arity:expr; $(($idx:tt, $name:ident, $var:ident)),+ $(,)?) => {
        impl<$($name: WasmTy),+> sealed::Sealed for ($($name,)+) {}

        impl<$($name: WasmTy),+> WasmParams for ($($name,)+) {
            const ARITY: usize = $arity;

            fn val_types() -> Vec<ValType> {
                vec![$($name::VAL_TYPE),+]
            }

            #[inline]
            fn matches_types(types: &[ValType]) -> bool {
                types == [$($name::VAL_TYPE),+]
            }

            #[inline]
            fn with_values<R>(self, f: impl FnOnce(&[Value]) -> R) -> R {
                let values = [$(self.$idx.into_value()),+];
                f(&values)
            }

            #[inline]
            fn from_values(values: &[Value]) -> Result<Self> {
                let [$($var),+] = values else {
                    return Err(err(
                        ErrorKind::Host,
                        format!("expected {} parameters, got {}", $arity, values.len()),
                    ));
                };
                Ok(($($name::from_value(*$var)?,)+))
            }
        }

        impl<$($name: WasmTy),+> WasmResults for ($($name,)+) {
            const ARITY: usize = $arity;

            fn val_types() -> Vec<ValType> {
                vec![$($name::VAL_TYPE),+]
            }

            #[inline]
            fn matches_types(types: &[ValType]) -> bool {
                types == [$($name::VAL_TYPE),+]
            }

            #[inline]
            fn into_values(self) -> Vec<Value> {
                vec![$(self.$idx.into_value()),+]
            }

            #[inline]
            fn from_values(values: &[Value]) -> Result<Self> {
                let [$($var),+] = values else {
                    return Err(err(
                        ErrorKind::Host,
                        format!("expected {} results, got {}", $arity, values.len()),
                    ));
                };
                Ok(($($name::from_value(*$var)?,)+))
            }
        }
    };
}

impl_tuple_wasm_io!(1; (0, A, v0));
impl_tuple_wasm_io!(2; (0, A, v0), (1, B, v1));
impl_tuple_wasm_io!(3; (0, A, v0), (1, B, v1), (2, C, v2));
impl_tuple_wasm_io!(4; (0, A, v0), (1, B, v1), (2, C, v2), (3, D, v3));
impl_tuple_wasm_io!(5; (0, A, v0), (1, B, v1), (2, C, v2), (3, D, v3), (4, E, v4));
impl_tuple_wasm_io!(6; (0, A, v0), (1, B, v1), (2, C, v2), (3, D, v3), (4, E, v4), (5, F, v5));
impl_tuple_wasm_io!(7; (0, A, v0), (1, B, v1), (2, C, v2), (3, D, v3), (4, E, v4), (5, F, v5), (6, G, v6));
impl_tuple_wasm_io!(8; (0, A, v0), (1, B, v1), (2, C, v2), (3, D, v3), (4, E, v4), (5, F, v5), (6, G, v6), (7, H, v7));

/// A statically typed handle to a store-bound WebAssembly or host function.
///
/// Created via [`Store::typed_func`], [`Store::exported_typed_func`], or [`Instance::typed_func`],
/// which validate the function's exact WebAssembly signature against `(P) -> R` up front.
///
/// # Example
///
/// ```
/// use wtime_runtime::{Config, Engine, Linker, Store};
///
/// // (module (func (export "add") (param i32 i32) (result i32)
/// //   local.get 0 local.get 1 i32.add))
/// let wasm = [
///     0x00, 0x61, 0x73, 0x6d, 0x01, 0x00, 0x00, 0x00,
///     0x01, 0x07, 0x01, 0x60, 0x02, 0x7f, 0x7f, 0x01, 0x7f,
///     0x03, 0x02, 0x01, 0x00,
///     0x07, 0x07, 0x01, 0x03, b'a', b'd', b'd', 0x00, 0x00,
///     0x0a, 0x09, 0x01, 0x07, 0x00, 0x20, 0x00, 0x20, 0x01, 0x6a, 0x0b,
/// ];
///
/// let engine = Engine::new(Config::default())?;
/// let module = engine.compile(&wasm)?;
/// let mut store = Store::new(&engine);
/// let instance = Linker::new(&engine).instantiate(&mut store, &module)?;
/// let add = store.exported_typed_func::<(i32, i32), i32>(instance, "add")?;
/// assert_eq!(add.call(&mut store, (20, 22))?, 42);
/// # Ok::<(), wtime_runtime::Error>(())
/// ```
pub struct TypedFunc<P, R> {
    func: Func,
    _marker: PhantomData<fn(P) -> R>,
}

impl<P, R> Clone for TypedFunc<P, R> {
    fn clone(&self) -> Self {
        *self
    }
}

impl<P, R> Copy for TypedFunc<P, R> {}

impl<P, R> PartialEq for TypedFunc<P, R> {
    fn eq(&self, other: &Self) -> bool {
        self.func == other.func
    }
}

impl<P, R> Eq for TypedFunc<P, R> {}

impl<P, R> Hash for TypedFunc<P, R> {
    fn hash<H: Hasher>(&self, state: &mut H) {
        self.func.hash(state);
    }
}

impl<P, R> fmt::Debug for TypedFunc<P, R> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("TypedFunc")
            .field("func", &self.func)
            .finish()
    }
}

impl<P, R> TypedFunc<P, R> {
    /// Returns the underlying untyped [`Func`] handle.
    #[inline]
    pub fn func(&self) -> Func {
        self.func
    }
}

impl<P: WasmParams, R: WasmResults> TypedFunc<P, R> {
    /// Invokes the underlying function with typed parameters and decodes its return values.
    ///
    /// Guest traps, fuel exhaustion, and cancellation propagate with their structured [`Error`].
    /// Uncaught WebAssembly exceptions and unhandled stack-switching suspensions are returned as
    /// [`ErrorKind::Host`] errors; use [`Store::invoke`] with [`TypedFunc::func`] when you need to
    /// inspect [`RunOutcome::Exception`] or [`RunOutcome::Suspended`].
    pub fn call(&self, store: &mut Store, params: P) -> Result<R> {
        let outcome = params.with_values(|args| store.invoke(self.func, args))?;
        match outcome {
            RunOutcome::Returned(values) => R::from_values(&values),
            RunOutcome::Exception(_) => Err(err(
                ErrorKind::Host,
                "uncaught WebAssembly exception; use Store::invoke to inspect RunOutcome::Exception",
            )),
            RunOutcome::Suspended { .. } => Err(err(
                ErrorKind::Host,
                "unhandled WebAssembly suspension; use Store::invoke to inspect RunOutcome::Suspended",
            )),
        }
    }
}

impl Store {
    /// Validates that `func` belongs to this store and has the exact WebAssembly signature `(P) -> R`,
    /// returning a [`TypedFunc<P, R>`].
    pub fn typed_func<P: WasmParams, R: WasmResults>(&self, func: Func) -> Result<TypedFunc<P, R>> {
        let index = self.check(func.0, &self.funcs)?;
        let ty = &self.funcs[index].ty;
        if !P::matches_types(&ty.params) || !R::matches_types(&ty.results) {
            return Err(err(
                ErrorKind::Host,
                format!(
                    "typed function signature mismatch: expected ({:?}) -> {:?}, got ({:?}) -> {:?}",
                    P::val_types(),
                    R::val_types(),
                    ty.params,
                    ty.results,
                ),
            ));
        }
        Ok(TypedFunc {
            func,
            _marker: PhantomData,
        })
    }

    /// Looks up exported function `name` on `instance`, validates its exact signature `(P) -> R`,
    /// and returns a [`TypedFunc<P, R>`].
    pub fn exported_typed_func<P: WasmParams, R: WasmResults>(
        &self,
        instance: Instance,
        name: &str,
    ) -> Result<TypedFunc<P, R>> {
        match instance.export(self, name)? {
            External::Func(func) => self.typed_func::<P, R>(func),
            _ => Err(err(
                ErrorKind::Link,
                format!("export `{name}` is not a function"),
            )),
        }
    }

    /// Creates a host function from a statically typed Rust closure.
    ///
    /// The WebAssembly [`FuncType`] is derived automatically from `P` and `R`.
    pub fn wrap_host_func<P, R, F>(&mut self, callback: F) -> Result<Func>
    where
        P: WasmParams,
        R: WasmResults,
        F: Fn(P) -> Result<R> + Send + Sync + 'static,
    {
        let ty = FuncType::new(P::val_types(), R::val_types());
        self.create_host_func(ty, move |args| {
            let params = P::from_values(args)?;
            let results = callback(params)?;
            Ok(results.into_values())
        })
    }

    /// Creates a host function from a statically typed Rust closure that also receives a [`Caller`].
    pub fn wrap_host_func_with_caller<P, R, F>(&mut self, callback: F) -> Result<Func>
    where
        P: WasmParams,
        R: WasmResults,
        F: Fn(&mut Caller<'_>, P) -> Result<R> + Send + Sync + 'static,
    {
        let ty = FuncType::new(P::val_types(), R::val_types());
        self.create_host_func_with_caller(ty, move |caller, args| {
            let params = P::from_values(args)?;
            let results = callback(caller, params)?;
            Ok(results.into_values())
        })
    }

    /// Creates a statically typed host function in this store and registers it on `linker`
    /// under `(module, name)`.
    ///
    /// Fails before allocating a function handle if `linker` belongs to a different [`Engine`] or
    /// if `(module, name)` is already defined on `linker`.
    pub fn register_typed_host_func<P, R, F>(
        &mut self,
        linker: &mut Linker,
        module: &str,
        name: &str,
        callback: F,
    ) -> Result<Func>
    where
        P: WasmParams,
        R: WasmResults,
        F: Fn(P) -> Result<R> + Send + Sync + 'static,
    {
        linker.check_can_define(self, module, name)?;
        let func = self.wrap_host_func(callback)?;
        linker.define(module, name, External::Func(func))?;
        Ok(func)
    }

    /// Creates a statically typed [`Caller`]-aware host function in this store and registers it on
    /// `linker` under `(module, name)`.
    pub fn register_typed_host_func_with_caller<P, R, F>(
        &mut self,
        linker: &mut Linker,
        module: &str,
        name: &str,
        callback: F,
    ) -> Result<Func>
    where
        P: WasmParams,
        R: WasmResults,
        F: Fn(&mut Caller<'_>, P) -> Result<R> + Send + Sync + 'static,
    {
        linker.check_can_define(self, module, name)?;
        let func = self.wrap_host_func_with_caller(callback)?;
        linker.define(module, name, External::Func(func))?;
        Ok(func)
    }
}

impl Instance {
    /// Looks up exported function `name` on this instance and validates its exact signature `(P) -> R`.
    pub fn typed_func<P: WasmParams, R: WasmResults>(
        self,
        store: &Store,
        name: &str,
    ) -> Result<TypedFunc<P, R>> {
        store.exported_typed_func(self, name)
    }
}

impl Linker {
    pub(crate) fn check_can_define(&self, store: &Store, module: &str, name: &str) -> Result<()> {
        if self.engine != store.engine.id {
            return Err(err(ErrorKind::Link, "engine mismatch"));
        }
        if self.defs.contains_key(&(module.into(), name.into())) {
            return Err(err(ErrorKind::Link, "duplicate definition"));
        }
        Ok(())
    }

    /// Creates a statically typed host function in `store` and registers it under `(module, name)`.
    pub fn define_typed_func<P, R, F>(
        &mut self,
        store: &mut Store,
        module: &str,
        name: &str,
        callback: F,
    ) -> Result<Func>
    where
        P: WasmParams,
        R: WasmResults,
        F: Fn(P) -> Result<R> + Send + Sync + 'static,
    {
        store.register_typed_host_func(self, module, name, callback)
    }

    /// Creates a statically typed [`Caller`]-aware host function in `store` and registers it under
    /// `(module, name)`.
    pub fn define_typed_func_with_caller<P, R, F>(
        &mut self,
        store: &mut Store,
        module: &str,
        name: &str,
        callback: F,
    ) -> Result<Func>
    where
        P: WasmParams,
        R: WasmResults,
        F: Fn(&mut Caller<'_>, P) -> Result<R> + Send + Sync + 'static,
    {
        store.register_typed_host_func_with_caller(self, module, name, callback)
    }
}

/// Host-callback context granting mutable access to both the typed host state `T` and the active
/// [`Store`] during a [`TypedStore<T>`] host function call.
pub struct TypedCaller<'a, T: Send + Sync + 'static> {
    store: &'a mut Store,
    _marker: PhantomData<T>,
}

impl<T: Send + Sync + 'static> TypedCaller<'_, T> {
    /// Returns a shared reference to the host state `T` owned by the active store.
    ///
    /// # Panics
    ///
    /// Panics if the underlying [`Store`] was replaced via [`TypedCaller::store`].
    pub fn data(&self) -> &T {
        self.store
            .host_data
            .as_deref()
            .and_then(|d| d.downcast_ref::<T>())
            .expect("TypedCaller host state missing (underlying Store was replaced)")
    }

    /// Returns a mutable reference to the host state `T` owned by the active store.
    ///
    /// # Panics
    ///
    /// Panics if the underlying [`Store`] was replaced via [`TypedCaller::store`].
    pub fn data_mut(&mut self) -> &mut T {
        self.store
            .host_data
            .as_deref_mut()
            .and_then(|d| d.downcast_mut::<T>())
            .expect("TypedCaller host state missing (underlying Store was replaced)")
    }

    /// Returns a shared reference to the active [`Store`].
    pub fn store_ref(&self) -> &Store {
        self.store
    }

    /// Returns mutable access to the active [`Store`].
    pub fn store(&mut self) -> &mut Store {
        self.store
    }

    /// Reentrantly invokes a WebAssembly or host function inside the active store.
    pub fn invoke(&mut self, func: Func, args: &[Value]) -> Result<RunOutcome> {
        self.store.invoke(func, args)
    }

    /// Reentrantly invokes a [`TypedFunc`] inside the active store.
    pub fn call<P: WasmParams, R: WasmResults>(
        &mut self,
        func: &TypedFunc<P, R>,
        params: P,
    ) -> Result<R> {
        func.call(self.store, params)
    }

    /// Triggers a garbage-collection cycle while keeping active call arguments rooted.
    pub fn collect(&mut self) -> Result<CollectionStats> {
        self.store.collect()
    }
}

/// An ergonomic wrapper pairing a [`Store`] with owned, strongly typed host state `T`.
///
/// `TypedStore<T>` implements [`Deref<Target = Store>`] and [`DerefMut`], so it can be passed
/// directly to [`Linker::instantiate`], [`TypedFunc::call`], and every existing [`Store`] method.
/// Host callbacks registered through [`TypedStore::define_host_func`] or
/// [`TypedStore::define_host_func_with_caller`] receive direct `&mut T` (or [`TypedCaller<T>`])
/// access with zero locks and zero `unsafe` code, including across reentrant calls and module
/// `start` functions.
///
/// # Example
///
/// ```
/// use wtime_runtime::{Config, Engine, Linker, TypedStore};
///
/// #[derive(Default)]
/// struct HostState {
///     calls: u32,
///     total: i32,
/// }
///
/// // (module
/// //   (import "env" "record" (func $rec (param i32) (result i32)))
/// //   (func (export "run") (param i32) (result i32)
/// //     local.get 0 call $rec))
/// let wasm = [
///     0x00, 0x61, 0x73, 0x6d, 0x01, 0x00, 0x00, 0x00,
///     0x01, 0x06, 0x01, 0x60, 0x01, 0x7f, 0x01, 0x7f,
///     0x02, 0x0e, 0x01, 0x03, b'e', b'n', b'v', 0x06, b'r', b'e', b'c', b'o', b'r', b'd', 0x00, 0x00,
///     0x03, 0x02, 0x01, 0x00,
///     0x07, 0x07, 0x01, 0x03, b'r', b'u', b'n', 0x00, 0x01,
///     0x0a, 0x08, 0x01, 0x06, 0x00, 0x20, 0x00, 0x10, 0x00, 0x0b,
/// ];
///
/// let engine = Engine::new(Config::default())?;
/// let module = engine.compile(&wasm)?;
/// let mut store = TypedStore::new(&engine, HostState::default());
/// let mut linker = Linker::new(&engine);
/// store.define_host_func(&mut linker, "env", "record", |state, x: i32| {
///     state.calls += 1;
///     state.total = state.total.wrapping_add(x);
///     Ok(state.total)
/// })?;
///
/// let instance = linker.instantiate(&mut store, &module)?;
/// let run = store.exported_typed_func::<i32, i32>(instance, "run")?;
/// assert_eq!(run.call(&mut store, 10)?, 10);
/// assert_eq!(run.call(&mut store, 32)?, 42);
/// assert_eq!(store.data().calls, 2);
///
/// let (_raw_store, final_state) = store.into_inner();
/// assert_eq!(final_state.total, 42);
/// # Ok::<(), wtime_runtime::Error>(())
/// ```
pub struct TypedStore<T: Send + Sync + 'static> {
    store: Store,
    _marker: PhantomData<T>,
}

impl<T: Send + Sync + 'static> TypedStore<T> {
    /// Creates a new [`TypedStore<T>`] bound to `engine` and initialized with host state `data`.
    pub fn new(engine: &Engine, data: T) -> Self {
        Self::from_store(Store::new(engine), data)
    }

    /// Attaches host state `data` to an existing [`Store`].
    pub fn from_store(mut store: Store, data: T) -> Self {
        store.host_data = Some(Box::new(data));
        Self {
            store,
            _marker: PhantomData,
        }
    }

    /// Returns a shared reference to the owned host state `T`.
    ///
    /// # Panics
    ///
    /// Panics if the underlying [`Store`] was overwritten via [`DerefMut`].
    pub fn data(&self) -> &T {
        self.store
            .host_data
            .as_deref()
            .and_then(|d| d.downcast_ref::<T>())
            .expect("TypedStore host state missing (underlying Store was replaced)")
    }

    /// Returns a mutable reference to the owned host state `T`.
    ///
    /// # Panics
    ///
    /// Panics if the underlying [`Store`] was overwritten via [`DerefMut`].
    pub fn data_mut(&mut self) -> &mut T {
        self.store
            .host_data
            .as_deref_mut()
            .and_then(|d| d.downcast_mut::<T>())
            .expect("TypedStore host state missing (underlying Store was replaced)")
    }

    /// Unwraps the [`TypedStore<T>`], returning the underlying [`Store`] and owned host state `T`.
    ///
    /// Any stateful host functions previously registered on this store will cleanly return an
    /// [`ErrorKind::Host`] error if invoked on the detached [`Store`] without reattaching a `T`.
    ///
    /// # Panics
    ///
    /// Panics if the underlying [`Store`] was overwritten via [`DerefMut`].
    pub fn into_inner(mut self) -> (Store, T) {
        let data = self
            .store
            .host_data
            .take()
            .and_then(|boxed| boxed.downcast::<T>().ok())
            .map(|boxed| *boxed)
            .expect("TypedStore host state missing (underlying Store was replaced)");
        (self.store, data)
    }

    /// Creates a statically typed stateful host function receiving `&mut T` and `P`.
    pub fn create_stateful_host_func<P, R, F>(&mut self, callback: F) -> Result<Func>
    where
        P: WasmParams,
        R: WasmResults,
        F: Fn(&mut T, P) -> Result<R> + Send + Sync + 'static,
    {
        let ty = FuncType::new(P::val_types(), R::val_types());
        self.store
            .create_host_func_with_caller(ty, move |caller, args| {
                let params = P::from_values(args)?;
                let data = caller
                    .store()
                    .host_data
                    .as_deref_mut()
                    .and_then(|d| d.downcast_mut::<T>())
                    .ok_or_else(|| {
                        err(
                            ErrorKind::Host,
                            "typed store host state is missing or has mismatched type",
                        )
                    })?;
                let results = callback(data, params)?;
                Ok(results.into_values())
            })
    }

    /// Creates a statically typed stateful host function receiving `&mut TypedCaller<'_, T>` and `P`.
    pub fn create_stateful_host_func_with_caller<P, R, F>(&mut self, callback: F) -> Result<Func>
    where
        P: WasmParams,
        R: WasmResults,
        F: Fn(&mut TypedCaller<'_, T>, P) -> Result<R> + Send + Sync + 'static,
    {
        let ty = FuncType::new(P::val_types(), R::val_types());
        self.store
            .create_host_func_with_caller(ty, move |caller, args| {
                let params = P::from_values(args)?;
                let store = caller.store();
                if store
                    .host_data
                    .as_deref()
                    .and_then(|d| d.downcast_ref::<T>())
                    .is_none()
                {
                    return Err(err(
                        ErrorKind::Host,
                        "typed store host state is missing or has mismatched type",
                    ));
                }
                let mut typed_caller = TypedCaller {
                    store,
                    _marker: PhantomData,
                };
                let results = callback(&mut typed_caller, params)?;
                Ok(results.into_values())
            })
    }

    /// Creates a statically typed stateful host function receiving `&mut T` and `P`, and registers
    /// it on `linker` under `(module, name)`.
    pub fn define_host_func<P, R, F>(
        &mut self,
        linker: &mut Linker,
        module: &str,
        name: &str,
        callback: F,
    ) -> Result<Func>
    where
        P: WasmParams,
        R: WasmResults,
        F: Fn(&mut T, P) -> Result<R> + Send + Sync + 'static,
    {
        linker.check_can_define(&self.store, module, name)?;
        let func = self.create_stateful_host_func(callback)?;
        linker.define(module, name, External::Func(func))?;
        Ok(func)
    }

    /// Creates a statically typed stateful host function receiving `&mut TypedCaller<'_, T>` and
    /// `P`, and registers it on `linker` under `(module, name)`.
    pub fn define_host_func_with_caller<P, R, F>(
        &mut self,
        linker: &mut Linker,
        module: &str,
        name: &str,
        callback: F,
    ) -> Result<Func>
    where
        P: WasmParams,
        R: WasmResults,
        F: Fn(&mut TypedCaller<'_, T>, P) -> Result<R> + Send + Sync + 'static,
    {
        linker.check_can_define(&self.store, module, name)?;
        let func = self.create_stateful_host_func_with_caller(callback)?;
        linker.define(module, name, External::Func(func))?;
        Ok(func)
    }
}

impl<T: Send + Sync + 'static> Deref for TypedStore<T> {
    type Target = Store;

    #[inline]
    fn deref(&self) -> &Self::Target {
        &self.store
    }
}

impl<T: Send + Sync + 'static> DerefMut for TypedStore<T> {
    /// Provides mutable access to the underlying [`Store`].
    ///
    /// Do not overwrite `*typed_store` with a different [`Store`], as doing so drops the attached
    /// host state `T`.
    #[inline]
    fn deref_mut(&mut self) -> &mut Self::Target {
        &mut self.store
    }
}

impl<T: Send + Sync + fmt::Debug + 'static> fmt::Debug for TypedStore<T> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("TypedStore")
            .field("id", &self.store.id)
            .field(
                "data",
                &self
                    .store
                    .host_data
                    .as_deref()
                    .and_then(|d| d.downcast_ref::<T>()),
            )
            .finish()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn leb(out: &mut Vec<u8>, mut n: usize) {
        loop {
            let b = (n & 0x7f) as u8;
            n >>= 7;
            if n == 0 {
                out.push(b);
                break;
            }
            out.push(b | 0x80);
        }
    }

    fn sec(out: &mut Vec<u8>, id: u8, payload: &[u8]) {
        out.push(id);
        leb(out, payload.len());
        out.extend_from_slice(payload);
    }

    fn simple_module(params: &[u8], results: &[u8], body: &[u8]) -> Vec<u8> {
        let mut out = b"\0asm\x01\0\0\0".to_vec();
        let mut ty = vec![1, 0x60, params.len() as u8];
        ty.extend_from_slice(params);
        ty.push(results.len() as u8);
        ty.extend_from_slice(results);
        sec(&mut out, 1, &ty);
        sec(&mut out, 3, &[1, 0]);
        sec(&mut out, 7, &[1, 1, b'f', 0, 0]);
        let mut code = vec![1];
        leb(&mut code, body.len() + 1);
        code.push(0); // 0 local decls
        code.extend_from_slice(body);
        sec(&mut out, 10, &code);
        out
    }

    #[test]
    fn typed_func_supports_unit_scalars_v128_and_tuples_up_to_8() {
        let engine = Engine::new(Config::default()).unwrap();
        let mut store = Store::new(&engine);

        // () -> ()
        let unit_f = store.wrap_host_func(|()| Ok(())).unwrap();
        let unit_typed = store.typed_func::<(), ()>(unit_f).unwrap();
        unit_typed.call(&mut store, ()).unwrap();

        // Single scalar types & V128
        let f_i32 = store
            .wrap_host_func(|x: i32| Ok(x.wrapping_mul(3)))
            .unwrap();
        assert_eq!(
            store
                .typed_func::<i32, i32>(f_i32)
                .unwrap()
                .call(&mut store, -7)
                .unwrap(),
            -21
        );

        let f_u32 = store
            .wrap_host_func(|x: u32| Ok(x.wrapping_add(1)))
            .unwrap();
        assert_eq!(
            store
                .typed_func::<u32, u32>(f_u32)
                .unwrap()
                .call(&mut store, u32::MAX)
                .unwrap(),
            0
        );

        let f_i64 = store.wrap_host_func(|x: i64| Ok(x ^ 0x5555)).unwrap();
        assert_eq!(
            store
                .typed_func::<i64, i64>(f_i64)
                .unwrap()
                .call(&mut store, 0x1234)
                .unwrap(),
            0x1234 ^ 0x5555
        );

        let f_u64 = store.wrap_host_func(|x: u64| Ok(x.rotate_left(7))).unwrap();
        assert_eq!(
            store
                .typed_func::<u64, u64>(f_u64)
                .unwrap()
                .call(&mut store, 0x0102_0304_0506_0708)
                .unwrap(),
            0x0102_0304_0506_0708u64.rotate_left(7)
        );

        // Float bit fidelity (-0.0, inf, quiet NaN)
        let f_f32 = store.wrap_host_func(|x: f32| Ok(x)).unwrap();
        let t_f32 = store.typed_func::<f32, f32>(f_f32).unwrap();
        assert_eq!(
            t_f32.call(&mut store, -0.0f32).unwrap().to_bits(),
            (-0.0f32).to_bits()
        );
        let qnan32 = f32::from_bits(0x7fc1_2345);
        assert_eq!(
            t_f32.call(&mut store, qnan32).unwrap().to_bits(),
            qnan32.to_bits()
        );

        let f_f64 = store.wrap_host_func(|x: f64| Ok(x)).unwrap();
        let t_f64 = store.typed_func::<f64, f64>(f_f64).unwrap();
        assert_eq!(
            t_f64.call(&mut store, -0.0f64).unwrap().to_bits(),
            (-0.0f64).to_bits()
        );
        let qnan64 = f64::from_bits(0x7ff8_0000_0000_abcd);
        assert_eq!(
            t_f64.call(&mut store, qnan64).unwrap().to_bits(),
            qnan64.to_bits()
        );

        let f_v128 = store
            .wrap_host_func(|v: V128| Ok(V128::from_u128(v.to_u128().wrapping_add(1))))
            .unwrap();
        let v_in = V128::from_u128(0x0123_4567_89ab_cdef_fedc_ba98_7654_3210);
        assert_eq!(
            store
                .typed_func::<V128, V128>(f_v128)
                .unwrap()
                .call(&mut store, v_in)
                .unwrap(),
            V128::from_u128(v_in.to_u128().wrapping_add(1))
        );

        // 1-tuple through 8-tuple round-trips (including multi-value returns)
        let t1 = store.wrap_host_func(|(a,): (i32,)| Ok((a + 1,))).unwrap();
        assert_eq!(
            store
                .typed_func::<(i32,), (i32,)>(t1)
                .unwrap()
                .call(&mut store, (9,))
                .unwrap(),
            (10,)
        );

        let t2 = store
            .wrap_host_func(|(a, b): (i32, i64)| Ok((b, a)))
            .unwrap();
        assert_eq!(
            store
                .typed_func::<(i32, i64), (i64, i32)>(t2)
                .unwrap()
                .call(&mut store, (1, 2))
                .unwrap(),
            (2, 1)
        );

        let t8 = store
            .wrap_host_func(
                |(a, b, c, d, e, f, g, h): (i32, u32, i64, u64, f32, f64, V128, i32)| {
                    Ok((h, g, f, e, d, c, b, a))
                },
            )
            .unwrap();
        let typed8 = store
            .typed_func::<
                (i32, u32, i64, u64, f32, f64, V128, i32),
                (i32, V128, f64, f32, u64, i64, u32, i32),
            >(t8)
            .unwrap();
        let out8 = typed8
            .call(&mut store, (-1, 2, -3, 4, 5.5, 6.25, v_in, 8))
            .unwrap();
        assert_eq!(out8, (8, v_in, 6.25, 5.5, 4, -3, 2, -1));
    }

    #[test]
    fn typed_func_validates_signature_and_store_ownership_up_front() {
        let engine = Engine::new(Config::default()).unwrap();
        // (param i32 i64) (result f64)
        let wasm = simple_module(
            &[0x7f, 0x7e],
            &[0x7c],
            &[0x44, 0, 0, 0, 0, 0, 0, 0xf0, 0x3f, 0x0b],
        );
        let module = engine.compile(&wasm).unwrap();
        let mut store = Store::new(&engine);
        let instance = Linker::new(&engine)
            .instantiate(&mut store, &module)
            .unwrap();

        let good = instance.typed_func::<(i32, i64), f64>(&store, "f").unwrap();
        assert_eq!(good.call(&mut store, (1, 2)).unwrap(), 1.0);

        // Wrong parameter type
        let err = store
            .exported_typed_func::<(i32, i32), f64>(instance, "f")
            .unwrap_err();
        assert_eq!(err.kind, ErrorKind::Host);

        // Wrong result type
        let err = store
            .exported_typed_func::<(i32, i64), i32>(instance, "f")
            .unwrap_err();
        assert_eq!(err.kind, ErrorKind::Host);

        // Wrong parameter count
        let err = store
            .exported_typed_func::<i32, f64>(instance, "f")
            .unwrap_err();
        assert_eq!(err.kind, ErrorKind::Host);

        // Unknown export
        let err = store
            .exported_typed_func::<(i32, i64), f64>(instance, "missing")
            .unwrap_err();
        assert_eq!(err.kind, ErrorKind::Link);

        // Foreign store handle
        let other_store = Store::new(&engine);
        let err = other_store
            .typed_func::<(i32, i64), f64>(good.func())
            .unwrap_err();
        assert_eq!(err.kind, ErrorKind::Host);

        // Non-function export (memory)
        let mut mem_wasm = b"\0asm\x01\0\0\0".to_vec();
        sec(&mut mem_wasm, 5, &[1, 0, 1]);
        sec(&mut mem_wasm, 7, &[1, 3, b'm', b'e', b'm', 2, 0]);
        let mem_mod = engine.compile(&mem_wasm).unwrap();
        let mem_inst = Linker::new(&engine)
            .instantiate(&mut store, &mem_mod)
            .unwrap();
        let err = store
            .exported_typed_func::<(), ()>(mem_inst, "mem")
            .unwrap_err();
        assert_eq!(err.kind, ErrorKind::Link);
    }

    #[test]
    fn typed_func_propagates_traps_fuel_and_non_return_outcomes() {
        let mut cfg = Config::default();
        cfg.limits.fuel = Some(5);
        let engine = Engine::new(cfg).unwrap();

        // Trap: unreachable
        let trap_mod = engine
            .compile(&simple_module(&[], &[], &[0x00, 0x0b]))
            .unwrap();
        let mut store = Store::new(&engine);
        let inst = Linker::new(&engine)
            .instantiate(&mut store, &trap_mod)
            .unwrap();
        let f = store.exported_typed_func::<(), ()>(inst, "f").unwrap();
        let err = f.call(&mut store, ()).unwrap_err();
        assert_eq!(err.kind, ErrorKind::Trap);
        assert_eq!(err.trap_code, Some(TrapCode::Unreachable));

        // Fuel exhaustion: (loop br 0 end)
        let loop_mod = engine
            .compile(&simple_module(
                &[],
                &[],
                &[0x03, 0x40, 0x0c, 0x00, 0x0b, 0x0b],
            ))
            .unwrap();
        let inst = Linker::new(&engine)
            .instantiate(&mut store, &loop_mod)
            .unwrap();
        let f = store.exported_typed_func::<(), ()>(inst, "f").unwrap();
        let err = f.call(&mut store, ()).unwrap_err();
        assert_eq!(err.kind, ErrorKind::ResourceLimit);

        // Uncaught exception -> ErrorKind::Host (distinct from trap)
        let tag = store.create_tag(FuncType::default()).unwrap();
        let exn_fn = store
            .create_host_func_with_outcome(FuncType::default(), move |caller, _| {
                let ex = caller.store().create_exception(tag, &[])?;
                Ok(RunOutcome::Exception(ex))
            })
            .unwrap();
        let typed_exn = store.typed_func::<(), ()>(exn_fn).unwrap();
        let err = typed_exn.call(&mut store, ()).unwrap_err();
        assert_eq!(err.kind, ErrorKind::Host);
    }

    #[test]
    fn typed_store_stateful_host_callbacks_reentrancy_start_and_into_inner() {
        #[derive(Debug, Default)]
        struct State {
            log: Vec<i32>,
            accum: i32,
        }

        // Module imports:
        //   env.push(i32) -> i32  (func 0, type 0)
        //   env.reenter(i32) -> i32 (func 1, type 0)
        // Defines:
        //   func 2 ("double"): local.get 0, i32.const 2, i32.mul
        //   func 3 ("start"): i32.const 10, call 0 (env.push), drop
        //   func 4 ("run"): local.get 0, call 1 (env.reenter)
        let mut wasm = b"\0asm\x01\0\0\0".to_vec();
        // Type 0: (i32) -> (i32), Type 1: () -> ()
        sec(&mut wasm, 1, &[2, 0x60, 1, 0x7f, 1, 0x7f, 0x60, 0, 0]);
        // Imports
        let mut imports = vec![2];
        imports.extend_from_slice(&[3, b'e', b'n', b'v', 4, b'p', b'u', b's', b'h', 0, 0]);
        imports.extend_from_slice(&[
            3, b'e', b'n', b'v', 7, b'r', b'e', b'e', b'n', b't', b'e', b'r', 0, 0,
        ]);
        sec(&mut wasm, 2, &imports);
        // Functions: double (type 0), start (type 1), run (type 0)
        sec(&mut wasm, 3, &[3, 0, 1, 0]);
        // Exports: "double" -> 2, "run" -> 4
        sec(
            &mut wasm,
            7,
            &[
                2, 6, b'd', b'o', b'u', b'b', b'l', b'e', 0, 2, 3, b'r', b'u', b'n', 0, 4,
            ],
        );
        // Start: func 3
        sec(&mut wasm, 8, &[3]);
        // Code: 3 bodies
        let b_double = [0, 0x20, 0, 0x41, 2, 0x6c, 0x0b];
        let b_start = [0, 0x41, 10, 0x10, 0, 0x1a, 0x0b];
        let b_run = [0, 0x20, 0, 0x10, 1, 0x0b];
        let mut code = vec![3];
        for body in [&b_double[..], &b_start[..], &b_run[..]] {
            leb(&mut code, body.len());
            code.extend_from_slice(body);
        }
        sec(&mut wasm, 10, &code);

        let engine = Engine::new(Config::default()).unwrap();
        let module = engine.compile(&wasm).unwrap();
        let mut store = TypedStore::new(&engine, State::default());
        let mut linker = Linker::new(&engine);

        let push_func = store
            .define_host_func(&mut linker, "env", "push", |state, x: i32| {
                state.log.push(x);
                state.accum += x;
                Ok(state.accum)
            })
            .unwrap();

        let double_slot: Arc<std::sync::Mutex<Option<TypedFunc<i32, i32>>>> =
            Arc::new(std::sync::Mutex::new(None));
        let double_slot_cb = double_slot.clone();
        store
            .define_host_func_with_caller(&mut linker, "env", "reenter", move |caller, x: i32| {
                caller.data_mut().log.push(x);
                let dbl = double_slot_cb.lock().unwrap().unwrap();
                let doubled = caller.call(&dbl, x)?;
                caller.data_mut().accum += doubled;
                Ok(caller.data().accum)
            })
            .unwrap();

        // Instantiation runs `start`, which invokes `env.push(10)` via DerefMut.
        let instance = linker.instantiate(&mut store, &module).unwrap();
        assert_eq!(store.data().log, vec![10]);
        assert_eq!(store.data().accum, 10);

        let double_fn = store
            .exported_typed_func::<i32, i32>(instance, "double")
            .unwrap();
        *double_slot.lock().unwrap() = Some(double_fn);

        let run_fn = store
            .exported_typed_func::<i32, i32>(instance, "run")
            .unwrap();
        assert_eq!(run_fn.call(&mut store, 16).unwrap(), 42);
        assert_eq!(store.data().log, vec![10, 16]);
        assert_eq!(store.data().accum, 42);

        // Direct mutable data access
        store.data_mut().accum += 8;
        assert_eq!(store.data().accum, 50);

        // Unwrap store + owned state cleanly
        let (mut raw_store, state) = store.into_inner();
        assert_eq!(state.accum, 50);
        assert_eq!(state.log, vec![10, 16]);

        // Calling a stateful host function after into_inner returns a clean Host error, never panics
        let err = raw_store.invoke(push_func, &[Value::I32(1)]).unwrap_err();
        assert_eq!(err.kind, ErrorKind::Host);

        // Reattaching a different state type also fails safely with Host error
        let mut wrong_store = TypedStore::from_store(raw_store, String::from("wrong"));
        let err = wrong_store.invoke(push_func, &[Value::I32(1)]).unwrap_err();
        assert_eq!(err.kind, ErrorKind::Host);
    }

    #[test]
    fn register_typed_host_func_rejects_duplicates_and_engine_mismatch_without_leaking() {
        let engine_a = Engine::new(Config::default()).unwrap();
        let engine_b = Engine::new(Config::default()).unwrap();
        let mut store = Store::new(&engine_a);
        let mut linker_a = Linker::new(&engine_a);
        let mut linker_b = Linker::new(&engine_b);

        let err = store
            .register_typed_host_func(&mut linker_b, "env", "f", |x: i32| Ok(x))
            .unwrap_err();
        assert_eq!(err.kind, ErrorKind::Link);
        assert_eq!(store.funcs.live_len(), 0);

        let f = linker_a
            .define_typed_func(&mut store, "env", "f", |(a, b): (i32, i32)| Ok(a + b))
            .unwrap();
        assert_eq!(store.funcs.live_len(), 1);
        assert_eq!(
            store
                .typed_func::<(i32, i32), i32>(f)
                .unwrap()
                .call(&mut store, (20, 22))
                .unwrap(),
            42
        );

        let err = store
            .register_typed_host_func(&mut linker_a, "env", "f", |x: i32| Ok(x))
            .unwrap_err();
        assert_eq!(err.kind, ErrorKind::Link);
        assert_eq!(store.funcs.live_len(), 1);
    }

    #[cfg(not(any(
        feature = "performance-counters",
        all(feature = "register-executor", feature = "execution-reference")
    )))]
    #[test]
    fn typed_store_and_typed_func_are_send_and_sync() {
        fn assert_send_sync<T: Send + Sync>() {}
        assert_send_sync::<TypedStore<Vec<u8>>>();
        assert_send_sync::<TypedFunc<(i32, f64), (u64, V128)>>();
    }

    #[cfg(feature = "register-executor")]
    #[test]
    fn typed_store_and_typed_func_work_under_register_executor() {
        let engine =
            Engine::with_execution_policy(Config::default(), ExecutionPolicy::Register).unwrap();
        let mut wasm = b"\0asm\x01\0\0\0".to_vec();
        sec(&mut wasm, 1, &[1, 0x60, 2, 0x7f, 0x7f, 1, 0x7f]);
        sec(
            &mut wasm,
            2,
            &[1, 3, b'e', b'n', b'v', 3, b'a', b'd', b'd', 0, 0],
        );
        sec(&mut wasm, 3, &[1, 0]);
        sec(&mut wasm, 7, &[1, 3, b'r', b'u', b'n', 0, 1]);
        sec(&mut wasm, 10, &[1, 8, 0, 0x20, 0, 0x20, 1, 0x10, 0, 0x0b]);

        let module = engine.compile(&wasm).unwrap();
        let mut store = TypedStore::new(&engine, 0u32);
        let mut linker = Linker::new(&engine);
        store
            .define_host_func(&mut linker, "env", "add", |count, (a, b): (i32, i32)| {
                *count += 1;
                Ok(a.wrapping_add(b))
            })
            .unwrap();
        let instance = linker.instantiate(&mut store, &module).unwrap();
        let run = store
            .exported_typed_func::<(i32, i32), i32>(instance, "run")
            .unwrap();
        assert_eq!(run.call(&mut store, (19, 23)).unwrap(), 42);
        assert_eq!(*store.data(), 1);
    }
}
