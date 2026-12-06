//! Integration tests for `wtime-bindgen` code generation, Rust 2024 compiler verification via
//! `rustc`, determinism, options handling, and CLI invocation.

use std::fs;
use std::path::PathBuf;
use std::process::Command;
use std::sync::atomic::{AtomicU64, Ordering};

use wtime_bindgen::{
    BindgenError, BindgenOptions, generate_bindings, generate_bindings_from_doc,
    generate_bindings_from_path,
};
use wtime_component::wit::parse_wit;

static TEMP_COUNTER: AtomicU64 = AtomicU64::new(1);

fn fresh_temp_dir(label: &str) -> PathBuf {
    let id = TEMP_COUNTER.fetch_add(1, Ordering::Relaxed);
    let dir = std::env::temp_dir().join(format!(
        "wtime-bindgen-test-{}-{}-{id}",
        std::process::id(),
        label
    ));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).expect("create temp dir");
    dir
}

/// API-accurate `wtime_component_host` shim module used to compile-check and run-check generated
/// bindings with `rustc --edition 2024` while keeping `wtime-bindgen` zero-dependency.
const HOST_SHIM: &str = r#"
#![allow(dead_code, unused_variables)]
use core::future::Future;
use core::marker::PhantomData;
use core::pin::Pin;

    pub type Result<T> = core::result::Result<T, ComponentError>;

    #[derive(Clone, Debug, PartialEq, Eq)]
    pub struct ComponentError(pub String);

    impl ComponentError {
        pub fn canon(msg: impl Into<String>) -> Self {
            Self(msg.into())
        }
    }

    pub fn component_err(err: ComponentError) -> ComponentError {
        err
    }

    #[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
    pub struct ResourceTypeId(pub u32);

    #[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
    pub struct ResourceHandle {
        pub type_id: ResourceTypeId,
        pub rep: u32,
        pub table_id: u32,
        pub owned: bool,
    }

    impl ResourceHandle {
        pub const fn own(type_id: ResourceTypeId, rep: u32, table_id: u32) -> Self {
            Self { type_id, rep, table_id, owned: true }
        }
        pub const fn borrow(type_id: ResourceTypeId, rep: u32, table_id: u32) -> Self {
            Self { type_id, rep, table_id, owned: false }
        }
    }

    #[derive(Clone, Debug, PartialEq, Eq)]
    pub struct VariantCase {
        pub name: String,
        pub ty: Option<ValType>,
    }

    #[derive(Clone, Debug, PartialEq, Eq)]
    pub enum ValType {
        Bool, S8, U8, S16, U16, S32, U32, S64, U64, F32, F64, Char, String,
        Record(Vec<(String, ValType)>),
        Variant(Vec<VariantCase>),
        List(Box<ValType>),
        Tuple(Vec<ValType>),
        Flags(Vec<String>),
        Enum(Vec<String>),
        Option(Box<ValType>),
        Result { ok: Option<Box<ValType>>, err: Option<Box<ValType>> },
        Own(ResourceTypeId),
        Borrow(ResourceTypeId),
        Future(Option<Box<ValType>>),
        Stream(Option<Box<ValType>>),
        ErrorContext,
    }

    impl ValType {
        pub fn list(t: ValType) -> Self { Self::List(Box::new(t)) }
        pub fn option(t: ValType) -> Self { Self::Option(Box::new(t)) }
        pub fn result(ok: Option<ValType>, err: Option<ValType>) -> Self {
            Self::Result { ok: ok.map(Box::new), err: err.map(Box::new) }
        }
        pub fn future(t: Option<ValType>) -> Self { Self::Future(t.map(Box::new)) }
        pub fn stream(t: Option<ValType>) -> Self { Self::Stream(t.map(Box::new)) }
    }

    #[derive(Clone, Debug, PartialEq)]
    pub enum ComponentVal {
        Bool(bool), S8(i8), U8(u8), S16(i16), U16(u16), S32(i32), U32(u32),
        S64(i64), U64(u64), F32(f32), F64(f64), Char(char), String(String),
        List(Vec<ComponentVal>),
        Record(Vec<(String, ComponentVal)>),
        Tuple(Vec<ComponentVal>),
        Variant { discriminant: u32, name: String, payload: Option<Box<ComponentVal>> },
        Enum { discriminant: u32, name: String },
        Option(Option<Box<ComponentVal>>),
        Result(core::result::Result<Option<Box<ComponentVal>>, Option<Box<ComponentVal>>>),
        Flags(Vec<u32>),
        Own(ResourceHandle),
        Borrow(ResourceHandle),
        Future(u32),
        Stream(u32),
        ErrorContext(u32),
    }

    impl ComponentVal {
        pub fn flags_u32(bits: u32) -> Self { Self::Flags(vec![bits]) }
        pub fn bytes(data: &[u8]) -> Self {
            Self::List(data.iter().copied().map(Self::U8).collect())
        }
        pub fn as_bytes(&self) -> Result<Vec<u8>> {
            let Self::List(items) = self else { return Err(ComponentError::canon("expected bytes")); };
            items.iter().map(|v| match v {
                Self::U8(b) => Ok(*b),
                _ => Err(ComponentError::canon("expected u8")),
            }).collect()
        }
        pub fn variant(discriminant: u32, name: impl Into<String>, payload: Option<Self>) -> Self {
            Self::Variant { discriminant, name: name.into(), payload: payload.map(Box::new) }
        }
        pub fn enum_val(discriminant: u32, name: impl Into<String>) -> Self {
            Self::Enum { discriminant, name: name.into() }
        }
        pub fn some(v: Self) -> Self { Self::Option(Some(Box::new(v))) }
        pub fn none() -> Self { Self::Option(None) }
        pub fn ok(v: Option<Self>) -> Self { Self::Result(Ok(v.map(Box::new))) }
        pub fn err(e: Option<Self>) -> Self { Self::Result(Err(e.map(Box::new))) }
    }

    #[derive(Clone, Debug, PartialEq, Eq)]
    pub enum ComponentType {
        Val(ValType),
        Resource(ResourceTypeId),
    }

    pub enum NativeResourceDestructor<T> {
        None,
        _Marker(PhantomData<T>),
    }

    #[derive(Clone, Debug, PartialEq, Eq)]
    pub struct ComponentFuncType {
        pub params: Vec<(String, ValType)>,
        pub result: Option<ValType>,
        pub is_async: bool,
    }

    impl ComponentFuncType {
        pub fn new(params: Vec<(String, ValType)>, result: Option<ValType>) -> Self {
            Self { params, result, is_async: false }
        }
        pub fn new_async(params: Vec<(String, ValType)>, result: Option<ValType>) -> Self {
            Self { params, result, is_async: true }
        }
    }

    pub struct Store<T>(pub T);
    pub struct StoreContext<'a, T>(&'a T);
    impl<T> Clone for StoreContext<'_, T> {
        fn clone(&self) -> Self { *self }
    }
    impl<T> Copy for StoreContext<'_, T> {}
    pub struct StoreContextMut<'a, T>(&'a mut T);
    pub struct NativeCanonOptions;
    pub struct FlatTypeBuf;
    pub struct FlatValBuf;
    #[derive(Clone, Copy)]
    pub struct TypedFunc<P, R>(PhantomData<fn(P) -> R>);

    pub trait ComponentLower: Sized {
        const FLAT_LEN: usize;
        const MEM_ALIGN: u32;
        const MEM_SIZE: u32;
        type FastScalar;
        type DirectCoreParams;
        fn matches_val_type(ty: &ValType) -> bool;
        fn push_flat_types(out: &mut FlatTypeBuf);
        fn lower_flat<T>(
            self,
            store: &mut StoreContextMut<'_, T>,
            opts: &NativeCanonOptions,
            realloc: Option<TypedFunc<(i32, i32, i32, i32), i32>>,
            out: &mut FlatValBuf,
        ) -> Result<()>;
        fn store_mem<T>(
            self,
            store: &mut StoreContextMut<'_, T>,
            opts: &NativeCanonOptions,
            realloc: Option<TypedFunc<(i32, i32, i32, i32), i32>>,
            ptr: u32,
        ) -> Result<()>;
        fn collect_guest_allocs(&self, opts: &NativeCanonOptions, out: &mut Vec<(u32, u32)>) -> Result<()> {
            Ok(())
        }
    }

    pub trait ComponentLift: Sized {
        const FLAT_LEN: usize;
        const MEM_ALIGN: u32;
        const MEM_SIZE: u32;
        type CoreResult: Copy;
        fn matches_val_type(ty: &ValType) -> bool;
        fn lift_core_result<T>(store: StoreContext<'_, T>, opts: &NativeCanonOptions, raw: Self::CoreResult) -> Result<Self>;
        fn load_mem<T>(store: StoreContext<'_, T>, opts: &NativeCanonOptions, ptr: u32) -> Result<Self>;
    }

    macro_rules! impl_shim_ty {
        ($t:ty, $core:ty, $vt:pat) => {
            impl ComponentLower for $t {
                const FLAT_LEN: usize = 1;
                const MEM_ALIGN: u32 = 4;
                const MEM_SIZE: u32 = 4;
                type FastScalar = i32;
                type DirectCoreParams = ();
                fn matches_val_type(ty: &ValType) -> bool { matches!(ty, $vt) }
                fn push_flat_types(_: &mut FlatTypeBuf) {}
                fn lower_flat<T>(self, _: &mut StoreContextMut<'_, T>, _: &NativeCanonOptions, _: Option<TypedFunc<(i32, i32, i32, i32), i32>>, _: &mut FlatValBuf) -> Result<()> { Ok(()) }
                fn store_mem<T>(self, _: &mut StoreContextMut<'_, T>, _: &NativeCanonOptions, _: Option<TypedFunc<(i32, i32, i32, i32), i32>>, _: u32) -> Result<()> { Ok(()) }
            }
            impl ComponentLift for $t {
                const FLAT_LEN: usize = 1;
                const MEM_ALIGN: u32 = 4;
                const MEM_SIZE: u32 = 4;
                type CoreResult = $core;
                fn matches_val_type(ty: &ValType) -> bool { matches!(ty, $vt) }
                fn lift_core_result<T>(_: StoreContext<'_, T>, _: &NativeCanonOptions, _: Self::CoreResult) -> Result<Self> { unreachable!() }
                fn load_mem<T>(_: StoreContext<'_, T>, _: &NativeCanonOptions, _: u32) -> Result<Self> { unreachable!() }
            }
        };
    }

    impl_shim_ty!((), (), _);
    impl_shim_ty!(bool, i32, ValType::Bool);
    impl_shim_ty!(i8, i32, ValType::S8);
    impl_shim_ty!(u8, i32, ValType::U8);
    impl_shim_ty!(i16, i32, ValType::S16);
    impl_shim_ty!(u16, i32, ValType::U16);
    impl_shim_ty!(i32, i32, ValType::S32);
    impl_shim_ty!(u32, i32, ValType::U32);
    impl_shim_ty!(i64, i64, ValType::S64);
    impl_shim_ty!(u64, i64, ValType::U64);
    impl_shim_ty!(f32, f32, ValType::F32);
    impl_shim_ty!(f64, f64, ValType::F64);
    impl_shim_ty!(char, i32, ValType::Char);
    impl_shim_ty!(String, i32, ValType::String);
    impl_shim_ty!(Vec<u8>, i32, ValType::List(_));

    impl<V: ComponentLower> ComponentLower for Option<V> {
        const FLAT_LEN: usize = 1 + V::FLAT_LEN;
        const MEM_ALIGN: u32 = 4;
        const MEM_SIZE: u32 = 8;
        type FastScalar = i32;
        type DirectCoreParams = ();
        fn matches_val_type(ty: &ValType) -> bool { matches!(ty, ValType::Option(i) if V::matches_val_type(i)) }
        fn push_flat_types(_: &mut FlatTypeBuf) {}
        fn lower_flat<T>(self, _: &mut StoreContextMut<'_, T>, _: &NativeCanonOptions, _: Option<TypedFunc<(i32, i32, i32, i32), i32>>, _: &mut FlatValBuf) -> Result<()> { Ok(()) }
        fn store_mem<T>(self, _: &mut StoreContextMut<'_, T>, _: &NativeCanonOptions, _: Option<TypedFunc<(i32, i32, i32, i32), i32>>, _: u32) -> Result<()> { Ok(()) }
    }
    impl<V: ComponentLift> ComponentLift for Option<V> {
        const FLAT_LEN: usize = 1 + V::FLAT_LEN;
        const MEM_ALIGN: u32 = 4;
        const MEM_SIZE: u32 = 8;
        type CoreResult = i32;
        fn matches_val_type(ty: &ValType) -> bool { matches!(ty, ValType::Option(i) if V::matches_val_type(i)) }
        fn lift_core_result<T>(_: StoreContext<'_, T>, _: &NativeCanonOptions, _: i32) -> Result<Self> { unreachable!() }
        fn load_mem<T>(_: StoreContext<'_, T>, _: &NativeCanonOptions, _: u32) -> Result<Self> { unreachable!() }
    }
    impl<O: ComponentLower, E: ComponentLower> ComponentLower for core::result::Result<O, E> {
        const FLAT_LEN: usize = 2;
        const MEM_ALIGN: u32 = 4;
        const MEM_SIZE: u32 = 8;
        type FastScalar = i32;
        type DirectCoreParams = ();
        fn matches_val_type(ty: &ValType) -> bool { matches!(ty, ValType::Result { .. }) }
        fn push_flat_types(_: &mut FlatTypeBuf) {}
        fn lower_flat<T>(self, _: &mut StoreContextMut<'_, T>, _: &NativeCanonOptions, _: Option<TypedFunc<(i32, i32, i32, i32), i32>>, _: &mut FlatValBuf) -> Result<()> { Ok(()) }
        fn store_mem<T>(self, _: &mut StoreContextMut<'_, T>, _: &NativeCanonOptions, _: Option<TypedFunc<(i32, i32, i32, i32), i32>>, _: u32) -> Result<()> { Ok(()) }
    }
    impl<O: ComponentLift, E: ComponentLift> ComponentLift for core::result::Result<O, E> {
        const FLAT_LEN: usize = 2;
        const MEM_ALIGN: u32 = 4;
        const MEM_SIZE: u32 = 8;
        type CoreResult = i32;
        fn matches_val_type(ty: &ValType) -> bool { matches!(ty, ValType::Result { .. }) }
        fn lift_core_result<T>(_: StoreContext<'_, T>, _: &NativeCanonOptions, _: i32) -> Result<Self> { unreachable!() }
        fn load_mem<T>(_: StoreContext<'_, T>, _: &NativeCanonOptions, _: u32) -> Result<Self> { unreachable!() }
    }
    macro_rules! impl_shim_tuple {
        ($($t:ident),+) => {
            impl<$($t: ComponentLower),+> ComponentLower for ($($t,)+) {
                const FLAT_LEN: usize = 2;
                const MEM_ALIGN: u32 = 4;
                const MEM_SIZE: u32 = 8;
                type FastScalar = i32;
                type DirectCoreParams = ();
                fn matches_val_type(ty: &ValType) -> bool { matches!(ty, ValType::Tuple(_)) }
                fn push_flat_types(_: &mut FlatTypeBuf) {}
                fn lower_flat<T>(self, _: &mut StoreContextMut<'_, T>, _: &NativeCanonOptions, _: Option<TypedFunc<(i32, i32, i32, i32), i32>>, _: &mut FlatValBuf) -> Result<()> { Ok(()) }
                fn store_mem<T>(self, _: &mut StoreContextMut<'_, T>, _: &NativeCanonOptions, _: Option<TypedFunc<(i32, i32, i32, i32), i32>>, _: u32) -> Result<()> { Ok(()) }
            }
            impl<$($t: ComponentLift),+> ComponentLift for ($($t,)+) {
                const FLAT_LEN: usize = 2;
                const MEM_ALIGN: u32 = 4;
                const MEM_SIZE: u32 = 8;
                type CoreResult = i32;
                fn matches_val_type(ty: &ValType) -> bool { matches!(ty, ValType::Tuple(_)) }
                fn lift_core_result<T>(_: StoreContext<'_, T>, _: &NativeCanonOptions, _: i32) -> Result<Self> { unreachable!() }
                fn load_mem<T>(_: StoreContext<'_, T>, _: &NativeCanonOptions, _: u32) -> Result<Self> { unreachable!() }
            }
        };
    }
    impl_shim_tuple!(A);
    impl_shim_tuple!(A, B);
    impl_shim_tuple!(A, B, C);
    impl_shim_tuple!(A, B, C, D);

    pub struct ComponentCallAsync<'a, R>(Pin<Box<dyn Future<Output = Result<R>> + 'a>>);
    impl<R> Future for ComponentCallAsync<'_, R> {
        type Output = Result<R>;
        fn poll(mut self: Pin<&mut Self>, cx: &mut core::task::Context<'_>) -> core::task::Poll<Self::Output> {
            self.0.as_mut().poll(cx)
        }
    }

    pub struct TypedComponentFunc<P: ComponentLower, R: ComponentLift>(PhantomData<fn(P) -> R>);
    impl<P: ComponentLower, R: ComponentLift> TypedComponentFunc<P, R> {
        pub fn call<T>(&self, _store: &mut Store<T>, _params: P) -> Result<R> { unreachable!() }
        pub fn call_async<'a, T: Send + 'static>(&'a self, _store: &'a mut Store<T>, _params: P) -> ComponentCallAsync<'a, R>
        where P: 'a, R: 'a {
            ComponentCallAsync(Box::pin(async { unreachable!() }))
        }
    }

    pub struct NativeComponent;
    pub struct NativeComponentInstance<T>(PhantomData<T>);
    impl<T> NativeComponentInstance<T> {
        pub fn get_typed_func<P: ComponentLower, R: ComponentLift>(&self, _store: &Store<T>, _name: &str) -> Result<TypedComponentFunc<P, R>> {
            Ok(TypedComponentFunc(PhantomData))
        }
        pub fn get_interface_typed_func<P: ComponentLower, R: ComponentLift>(&self, _store: &Store<T>, _iface: &str, _name: &str) -> Result<TypedComponentFunc<P, R>> {
            Ok(TypedComponentFunc(PhantomData))
        }
        pub fn call(&self, _store: &mut Store<T>, _name: &str, _args: &[ComponentVal]) -> Result<Option<ComponentVal>> {
            Ok(None)
        }
        pub fn call_async<'a>(&self, _store: &'a mut Store<T>, _name: &str, _args: &[ComponentVal]) -> ComponentCallAsync<'a, Option<ComponentVal>>
        where T: Send + 'static {
            ComponentCallAsync(Box::pin(async { Ok(None) }))
        }
        pub fn call_interface(&self, _store: &mut Store<T>, _iface: &str, _name: &str, _args: &[ComponentVal]) -> Result<Option<ComponentVal>> {
            Ok(None)
        }
        pub fn call_interface_async<'a>(&self, _store: &'a mut Store<T>, _iface: &str, _name: &str, _args: &[ComponentVal]) -> ComponentCallAsync<'a, Option<ComponentVal>>
        where T: Send + 'static {
            ComponentCallAsync(Box::pin(async { Ok(None) }))
        }
    }

    pub struct NativeHostCallContext<'a, T>(&'a mut T);
    impl<'a, T> NativeHostCallContext<'a, T> {
        pub fn data_mut(&mut self) -> &mut T { self.0 }
    }

    pub struct NativeAsyncHostCallContext<'a, T>(&'a mut T);
    impl<'a, T> NativeAsyncHostCallContext<'a, T> {
        pub fn data_mut(&mut self) -> &mut T { self.0 }
    }

    pub struct NativeHostInstance<T> {
        pub registered_types: Vec<String>,
        pub registered_resources: Vec<(String, ResourceTypeId)>,
        pub registered_funcs: Vec<String>,
        _marker: PhantomData<T>,
    }
    impl<T> NativeHostInstance<T> {
        fn new() -> Self {
            Self {
                registered_types: Vec::new(),
                registered_resources: Vec::new(),
                registered_funcs: Vec::new(),
                _marker: PhantomData,
            }
        }
        pub fn ty(&mut self, name: impl Into<String>, _ty: ComponentType) -> &mut Self {
            self.registered_types.push(name.into());
            self
        }
        pub fn resource(&mut self, name: impl Into<String>, id: ResourceTypeId, _dtor: NativeResourceDestructor<T>) -> Result<&mut Self> {
            self.registered_resources.push((name.into(), id));
            Ok(self)
        }
        pub fn func<F>(&mut self, name: impl Into<String>, _ty: ComponentFuncType, _cb: F) -> Result<&mut Self>
        where F: Fn(&mut NativeHostCallContext<'_, T>, &[ComponentVal]) -> Result<Option<ComponentVal>> + Send + Sync + 'static {
            self.registered_funcs.push(name.into());
            Ok(self)
        }
        pub fn func_async<F>(&mut self, name: impl Into<String>, _ty: ComponentFuncType, _cb: F) -> Result<&mut Self>
        where
            T: Send + 'static,
            F: for<'a> Fn(NativeAsyncHostCallContext<'a, T>, Vec<ComponentVal>) -> Pin<Box<dyn Future<Output = Result<(NativeAsyncHostCallContext<'a, T>, Option<ComponentVal>)>> + Send + 'a>> + Send + Sync + 'static,
        {
            self.registered_funcs.push(name.into());
            Ok(self)
        }
    }

    pub struct NativeComponentLinker<T> {
        pub root: NativeHostInstance<T>,
        pub instances: std::collections::BTreeMap<String, NativeHostInstance<T>>,
    }
    impl<T> NativeComponentLinker<T> {
        pub fn new() -> Self {
            Self {
                root: NativeHostInstance::new(),
                instances: std::collections::BTreeMap::new(),
            }
        }
        pub fn instance(&mut self, name: impl Into<String>) -> &mut NativeHostInstance<T> {
            self.instances.entry(name.into()).or_insert_with(NativeHostInstance::new)
        }
        pub fn ty(&mut self, name: impl Into<String>, ty: ComponentType) -> &mut Self {
            self.root.ty(name, ty);
            self
        }
        pub fn resource(&mut self, name: impl Into<String>, id: ResourceTypeId, dtor: NativeResourceDestructor<T>) -> Result<&mut Self> {
            self.root.resource(name, id, dtor)?;
            Ok(self)
        }
        pub fn func<F>(&mut self, name: impl Into<String>, ty: ComponentFuncType, cb: F) -> Result<&mut Self>
        where F: Fn(&mut NativeHostCallContext<'_, T>, &[ComponentVal]) -> Result<Option<ComponentVal>> + Send + Sync + 'static {
            self.root.func(name, ty, cb)?;
            Ok(self)
        }
        pub fn func_async<F>(&mut self, name: impl Into<String>, ty: ComponentFuncType, cb: F) -> Result<&mut Self>
        where
            T: Send + 'static,
            F: for<'a> Fn(NativeAsyncHostCallContext<'a, T>, Vec<ComponentVal>) -> Pin<Box<dyn Future<Output = Result<(NativeAsyncHostCallContext<'a, T>, Option<ComponentVal>)>> + Send + 'a>> + Send + Sync + 'static,
        {
            self.root.func_async(name, ty, cb)?;
            Ok(self)
        }
        pub fn instantiate(&self, _store: &mut Store<T>, _component: &NativeComponent) -> Result<NativeComponentInstance<T>> {
            Ok(NativeComponentInstance(PhantomData))
        }
    }
"#;

fn compile_and_run_generated(label: &str, generated: &str, test_snippet: &str) {
    let dir = fresh_temp_dir(label);
    let shim_src = dir.join("wtime_component_host.rs");
    let shim_rlib = dir.join("libwtime_component_host.rlib");
    let src_path = dir.join("bindings_check.rs");
    let bin_path = dir.join("bindings_check_bin");

    fs::write(&shim_src, HOST_SHIM).expect("write host shim");
    let shim_out = Command::new("rustc")
        .arg("--edition=2024")
        .arg("--crate-type=lib")
        .arg("--crate-name=wtime_component_host")
        .arg(&shim_src)
        .arg("-o")
        .arg(&shim_rlib)
        .output()
        .expect("compile host shim");
    assert!(
        shim_out.status.success(),
        "failed to compile host shim:\n{}",
        String::from_utf8_lossy(&shim_out.stderr)
    );

    let full_source = format!(
        "#![forbid(unsafe_code)]\n{generated}\n#[test]\nfn generated_bindings_runtime_checks() {{\n{test_snippet}\n}}\n"
    );
    fs::write(&src_path, &full_source).expect("write generated source");

    let output = Command::new("rustc")
        .arg("--edition=2024")
        .arg("--test")
        .arg("-D")
        .arg("warnings")
        .arg("--extern")
        .arg(format!("wtime_component_host={}", shim_rlib.display()))
        .arg(&src_path)
        .arg("-o")
        .arg(&bin_path)
        .output()
        .expect("spawn rustc");

    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        let _ = fs::remove_dir_all(&dir);
        panic!(
            "rustc failed to compile generated bindings:\n{stderr}\n--- GENERATED ---\n{generated}"
        );
    }

    let run = Command::new(&bin_path)
        .output()
        .expect("run compiled test binary");
    let _ = fs::remove_dir_all(&dir);

    assert!(
        run.status.success(),
        "generated bindings runtime check failed:\nstdout: {}\nstderr: {}",
        String::from_utf8_lossy(&run.stdout),
        String::from_utf8_lossy(&run.stderr)
    );
}

#[test]
fn complex_multi_interface_wasi_03_wit_generates_and_compiles_cleanly() {
    let wit = r#"
        package acme:service@0.3.0;

        interface types {
            record point {
                x: u32,
                y: u32,
            }

            record envelope {
                origin: point,
                %type: string,
                %match: list<u8>,
                tag: option<u64>,
            }

            enum status {
                ok,
                not-found,
                timeout,
            }

            flags perms {
                read,
                write,
                execute,
            }

            variant event {
                moved(point),
                bytes(list<u8>),
                closed,
                failed(status),
            }

            resource channel {
                constructor(cap: u32);
                send: func(data: list<u8>) -> result<u32, status>;
                recv: async func() -> result<event, error-context>;
                open: static async func(name: string) -> result<channel, error-context>;
            }

            type alias-bytes = list<u8>;
        }

        interface ops {
            use types.{point, envelope, status, perms, event, channel};

            add: func(a: u32, b: u32) -> u32;
            echo: func(msg: string) -> string;
            transform: func(env: envelope, p: perms) -> result<event, status>;
            stream-copy: async func(src: stream<u8>, dst: stream<u8>, done: future) -> future<result<u64, error-context>>;
            inspect-chan: func(ch: borrow<channel>) -> u32;
        }

        world full-service {
            use types.{point, status, perms, event};

            import types;
            import ops;
            import %match: func(%type: string, %async: bool, %self: u32) -> option<u32>;
            import fetch: async func(url: string) -> future<result<string, error-context>>;

            export ops;
            export fast-add: func(a: u32, b: u32) -> u32;
            export fast-tuple: func(a: u32, b: string, c: list<u8>, d: option<u64>) -> result<tuple<u32, bool>, u32>;
            export fast-async: async func(name: string) -> string;
            export complex-op: func(p: point, f: perms, items: list<point>) -> result<event, status>;
            export async-stream: async func(body: stream<u8>) -> future<result<u32, error-context>>;
        }
    "#;

    let opts = BindgenOptions {
        world: Some("full-service".to_owned()),
        async_exports: true,
        async_imports: true,
        derive_serde: false,
        module_prefix: "wtime_component_host".to_owned(),
        guest: false,
    };

    let code = generate_bindings(wit, &opts).expect("generate bindings");

    // Verify deterministic output
    let code2 = generate_bindings(wit, &opts).expect("second generate bindings");
    assert_eq!(code, code2, "bindgen output must be 100% deterministic");

    // Verify key generated items
    assert!(code.contains("pub struct FutureHandle<T = ()>"));
    assert!(code.contains("pub struct StreamHandle<T = ()>"));
    assert!(code.contains("pub struct ErrorContextHandle(pub u32)"));
    assert!(code.contains("pub struct Point"));
    assert!(code.contains("impl wtime_component_host::ComponentLower for Point"));
    assert!(code.contains("impl wtime_component_host::ComponentLift for Point"));
    assert!(code.contains("pub r#type: ::std::string::String"));
    assert!(code.contains("pub r#match: ::std::vec::Vec<u8>"));
    assert!(code.contains("pub enum Status"));
    assert!(code.contains("pub struct Perms(pub u32)"));
    assert!(code.contains("pub const READ: Self = Self(1u32 << 0)"));
    assert!(code.contains("pub enum Event"));
    assert!(code.contains("pub struct Channel(pub u32)"));
    assert!(code.contains("pub trait Host"));
    assert!(code.contains("pub trait AsyncHost: ::core::marker::Send"));
    assert!(code.contains("pub fn add_to_linker<T, F>"));
    assert!(code.contains("pub fn add_to_linker_async<T, F>"));
    assert!(code.contains("pub struct FullService<T>"));
    assert!(code.contains("Option<wtime_component_host::TypedComponentFunc<(u32, u32), u32>>"));
    assert!(code.contains("Option<wtime_component_host::TypedComponentFunc<::std::string::String, ::std::string::String>>"));
    assert!(!code.contains("fn_fast_async:"));
    assert!(code.contains("pub async fn fast_add_async"));
    assert!(code.contains("pub async fn complex_op_async"));
    assert!(code.contains(
        "fn r#match(&mut self, r#type: ::std::string::String, r#async: bool, self_: u32)"
    ));
    assert!(code.contains("pub const INTERFACE_NAME: &str = \"acme:service/ops@0.3.0\";"));
    assert!(code.contains("pub const INTERFACE_NAME: &str = \"acme:service/types@0.3.0\";"));

    // Compile the ENTIRE generated module with rustc --edition=2024 -D warnings AND run roundtrip checks!
    compile_and_run_generated(
        "full_service",
        &code,
        r#"
            use wtime_component_host::ComponentVal;

            let p = types::Point { x: 10, y: 20 };
            let pv = ComponentVal::from(p.clone());
            assert_eq!(types::Point::try_from(pv).unwrap(), p);

            let env = types::Envelope {
                origin: p.clone(),
                r#type: "msg".into(),
                r#match: vec![1, 2, 3],
                tag: Some(42),
            };
            let ev_val = ComponentVal::from(env.clone());
            assert_eq!(types::Envelope::try_from(ev_val).unwrap(), env);

            let mut perms = types::Perms::READ | types::Perms::EXECUTE;
            assert!(perms.contains(types::Perms::READ));
            assert!(!perms.contains(types::Perms::WRITE));
            perms.insert(types::Perms::WRITE);
            assert!(perms.contains(types::Perms::WRITE));
            let fv = ComponentVal::from(perms);
            assert_eq!(types::Perms::try_from(fv).unwrap(), perms);

            let ev = types::Event::Moved(p);
            assert_eq!(types::Event::try_from(ComponentVal::from(ev.clone())).unwrap(), ev);

            let st = types::Status::NotFound;
            assert_eq!(types::Status::try_from(ComponentVal::from(st)).unwrap(), st);

            let fh: FutureHandle<u32> = FutureHandle::new(7);
            assert_eq!(FutureHandle::<u32>::try_from(ComponentVal::from(fh)).unwrap(), fh);

            let sh: StreamHandle<u8> = StreamHandle::new(9);
            assert_eq!(StreamHandle::<u8>::try_from(ComponentVal::from(sh)).unwrap(), sh);

            let ec = ErrorContextHandle::new(11);
            assert_eq!(ErrorContextHandle::try_from(ComponentVal::from(ec)).unwrap(), ec);

            struct MyHost;
            impl ops::Host for MyHost {
                fn add(&mut self, a: u32, b: u32) -> u32 { a + b }
                fn echo(&mut self, msg: String) -> String { msg }
                fn inspect_chan(&mut self, ch: ops::Channel) -> u32 { ch.raw() }
                fn stream_copy(
                    &mut self,
                    _src: StreamHandle<u8>,
                    _dst: StreamHandle<u8>,
                    _done: FutureHandle<()>,
                ) -> FutureHandle<core::result::Result<u64, ErrorContextHandle>> {
                    FutureHandle::new(1)
                }
                fn transform(
                    &mut self,
                    _env: ops::Envelope,
                    _p: ops::Perms,
                ) -> core::result::Result<ops::Event, ops::Status> {
                    Ok(ops::Event::Closed)
                }
            }
            impl ops::AsyncHost for MyHost {
                fn add<'a>(&'a mut self, a: u32, b: u32) -> core::pin::Pin<Box<dyn core::future::Future<Output = u32> + Send + 'a>> {
                    Box::pin(async move { a + b })
                }
                fn echo<'a>(&'a mut self, msg: String) -> core::pin::Pin<Box<dyn core::future::Future<Output = String> + Send + 'a>> {
                    Box::pin(async move { msg })
                }
                fn inspect_chan<'a>(&'a mut self, ch: ops::Channel) -> core::pin::Pin<Box<dyn core::future::Future<Output = u32> + Send + 'a>> {
                    Box::pin(async move { ch.raw() })
                }
                fn stream_copy<'a>(
                    &'a mut self,
                    _src: StreamHandle<u8>,
                    _dst: StreamHandle<u8>,
                    _done: FutureHandle<()>,
                ) -> core::pin::Pin<Box<dyn core::future::Future<Output = FutureHandle<core::result::Result<u64, ErrorContextHandle>>> + Send + 'a>> {
                    Box::pin(async move { FutureHandle::new(1) })
                }
                fn transform<'a>(
                    &'a mut self,
                    _env: ops::Envelope,
                    _p: ops::Perms,
                ) -> core::pin::Pin<Box<dyn core::future::Future<Output = core::result::Result<ops::Event, ops::Status>> + Send + 'a>> {
                    Box::pin(async move { Ok(ops::Event::Closed) })
                }
            }
            impl full_service_imports::Host for MyHost {
                fn fetch(&mut self, _url: String) -> FutureHandle<core::result::Result<String, ErrorContextHandle>> {
                    FutureHandle::new(2)
                }
                fn r#match(&mut self, _type: String, _async: bool, self_: u32) -> Option<u32> {
                    Some(self_)
                }
            }

            let mut store = wtime_component_host::Store(MyHost);
            let mut linker = wtime_component_host::NativeComponentLinker::new();
            ops::add_to_linker(&mut linker, |h: &mut MyHost| h).unwrap();
            ops::add_to_linker_async(&mut linker, |h: &mut MyHost| h).unwrap();
            full_service_imports::add_to_linker(&mut linker, |h: &mut MyHost| h).unwrap();
            assert!(linker.instances.contains_key("acme:service/ops@0.3.0"));
            assert!(linker.instances["acme:service/ops@0.3.0"].registered_types.contains(&"point".to_owned()));
            assert!(linker.instances["acme:service/ops@0.3.0"].registered_resources.iter().any(|(n, _)| n == "channel"));
            let svc = FullService::instantiate(&mut store, &wtime_component_host::NativeComponent, &linker).unwrap();
            let _ops_exports = svc.ops();
        "#,
    );
}

#[test]
fn generate_from_doc_handles_interface_only_and_errors() {
    let wit = r#"
        package demo:only-ifaces@0.1.0;
        interface math {
            square: func(n: s64) -> s64;
        }
    "#;
    let doc = parse_wit(wit).unwrap();
    let code = generate_bindings_from_doc(&doc, &BindgenOptions::default()).unwrap();
    assert!(code.contains("pub mod math"));
    assert!(code.contains("fn square(&mut self, n: i64) -> i64;"));

    compile_and_run_generated("only_ifaces", &code, "");

    // Unknown world produces clear BindgenError::UnknownWorld
    let err = generate_bindings_from_doc(
        &doc,
        &BindgenOptions {
            world: Some("missing".to_owned()),
            ..BindgenOptions::default()
        },
    )
    .unwrap_err();
    assert!(matches!(err, BindgenError::UnknownWorld { .. }));
    assert!(err.to_string().contains("missing"));

    // Empty module prefix fails cleanly
    let err = generate_bindings_from_doc(
        &doc,
        &BindgenOptions {
            module_prefix: "   ".to_owned(),
            ..BindgenOptions::default()
        },
    )
    .unwrap_err();
    assert!(matches!(err, BindgenError::InvalidOption(_)));
}

#[test]
fn derive_serde_option_and_custom_module_prefix() {
    let wit = r#"
        interface data {
            record item { id: u32, name: string }
            enum kind { a, b }
            flags bits { one, two }
        }
    "#;
    let code = generate_bindings(
        wit,
        &BindgenOptions {
            derive_serde: true,
            module_prefix: "my_custom_host".to_owned(),
            ..BindgenOptions::default()
        },
    )
    .unwrap();
    assert!(code.contains("serde::Serialize, serde::Deserialize"));
    assert!(code.contains("my_custom_host::ComponentVal"));
}

#[test]
fn cli_binary_supports_help_version_stdout_output_file_and_error_exit_codes() {
    let bin = env!("CARGO_BIN_EXE_wtime-bindgen");

    // --help -> exit 0
    let help = Command::new(bin).arg("--help").output().unwrap();
    assert!(help.status.success());
    assert!(String::from_utf8_lossy(&help.stdout).contains("Usage: wtime-bindgen"));

    // --version -> exit 0
    let ver = Command::new(bin).arg("--version").output().unwrap();
    assert!(ver.status.success());
    assert!(
        String::from_utf8_lossy(&ver.stdout)
            .contains(concat!("wtime-bindgen ", env!("CARGO_PKG_VERSION")))
    );

    // Missing args -> exit 2
    let no_args = Command::new(bin).output().unwrap();
    assert_eq!(no_args.status.code(), Some(2));

    // Unknown flag -> exit 2
    let bad_flag = Command::new(bin).arg("--bogus").output().unwrap();
    assert_eq!(bad_flag.status.code(), Some(2));

    // Nonexistent input -> exit 1
    let missing = Command::new(bin)
        .arg("/nonexistent/path/to/does-not-exist.wit")
        .output()
        .unwrap();
    assert_eq!(missing.status.code(), Some(1));

    // Real WIT file -> stdout and `-o <output.rs>`
    let dir = fresh_temp_dir("cli");
    let wit_path = dir.join("demo.wit");
    let out_path = dir.join("generated.rs");
    fs::write(
        &wit_path,
        r#"
            package demo:cli@0.1.0;
            world cli-world {
                export greet: func(name: string) -> string;
            }
        "#,
    )
    .unwrap();

    let to_stdout = Command::new(bin)
        .arg(&wit_path)
        .arg("--world")
        .arg("cli-world")
        .arg("--async-exports")
        .output()
        .unwrap();
    assert!(to_stdout.status.success());
    let stdout_str = String::from_utf8(to_stdout.stdout).unwrap();
    assert!(stdout_str.contains("pub struct CliWorld<T>"));
    assert!(stdout_str.contains("pub async fn greet_async"));

    let to_file = Command::new(bin)
        .arg(&wit_path)
        .arg("-o")
        .arg(&out_path)
        .arg("--world")
        .arg("cli-world")
        .arg("--async-exports")
        .output()
        .unwrap();
    assert!(to_file.status.success());
    let file_str = fs::read_to_string(&out_path).unwrap();
    assert_eq!(file_str, stdout_str);

    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn remediation_bindgen_collisions_shadowing_enum_error_and_canonical_ids_compile_cleanly() {
    let wit = r#"
        package demo:api@0.3.0;

        interface types-only {
            record %string {
                val: u32,
                iter: u32,
                fields: u32,
                ptr: u32,
                store: u32,
                out: u32,
            }
            record %vec { x: u32 }
            record %option { x: u32 }
            record %result { x: u32 }
            record %box { x: u32 }
            enum status { ok, error }
            variant outcome {
                ok(u32),
                error(string),
                some(u32),
                none,
            }
            resource token;
        }

        interface ops {
            use types-only.{status, outcome, token};
            request: async func(store: u32, args: string, raw-ret: u32) -> result<outcome, status>;
            request-async: func(store: u32) -> u32;
            use-token: func(t: borrow<token>) -> u32;
        }

        world edge-world {
            import types-only;
            import ops;
            import ops: interface {
                inline-call: func(store: u32) -> string;
            }

            export ops;
            export instance: func(store: u32) -> u32;
            export instantiate: func() -> u32;
            export request: async func(store: u32, args: string, raw-ret: u32) -> string;
            export request-async: func(store: u32) -> u32;
        }
    "#;

    let opts = BindgenOptions {
        world: Some("edge-world".to_owned()),
        async_exports: true,
        async_imports: true,
        derive_serde: false,
        module_prefix: "wtime_component_host".to_owned(),
        guest: false,
    };
    let code = generate_bindings(wit, &opts).expect("generate bindings for edge-world");

    // Package interfaces keep canonical IDs while colliding inline interface gets a distinct module.
    assert!(code.contains("pub const INTERFACE_NAME: &str = \"demo:api/types-only@0.3.0\";"));
    assert!(code.contains("pub const INTERFACE_NAME: &str = \"demo:api/ops@0.3.0\";"));
    assert!(code.contains("pub const INTERFACE_NAME: &str = \"ops\";"));

    // Async exports are NOT eagerly bound as TypedComponentFunc.
    assert!(!code.contains("fn_request:"));

    // TryFrom return type never uses `Self::Error` (which collides with `Status::Error` and `Outcome::Error`).
    assert!(!code.contains("Result<Self, Self::Error>"));

    compile_and_run_generated(
        "edge_world",
        &code,
        r#"
            use wtime_component_host::ComponentVal;

            let s = types_only::String { val: 1, iter: 2, fields: 3, ptr: 4, store: 5, out: 6 };
            assert_eq!(types_only::String::try_from(ComponentVal::from(s.clone())).unwrap(), s);

            let st = types_only::Status::Error;
            assert_eq!(types_only::Status::try_from(ComponentVal::from(st)).unwrap(), st);

            let oc = types_only::Outcome::Error("boom".to_owned());
            assert_eq!(types_only::Outcome::try_from(ComponentVal::from(oc.clone())).unwrap(), oc);

            struct HostImpl;
            impl ops::Host for HostImpl {
                fn request(&mut self, _store: u32, _args: String, _raw_ret: u32) -> core::result::Result<ops::Outcome, ops::Status> {
                    Ok(ops::Outcome::Ok(7))
                }
                fn request_async(&mut self, store: u32) -> u32 { store + 1 }
                fn use_token(&mut self, t: ops::Token) -> u32 { t.raw() }
            }
            impl edge_world_ops::Host for HostImpl {
                fn inline_call(&mut self, store: u32) -> String { format!("{store}") }
            }

            let mut linker = wtime_component_host::NativeComponentLinker::new();
            types_only::add_to_linker(&mut linker).unwrap();
            ops::add_to_linker(&mut linker, |h: &mut HostImpl| h).unwrap();
            edge_world_ops::add_to_linker(&mut linker, |h: &mut HostImpl| h).unwrap();

            assert!(linker.instances.contains_key("demo:api/types-only@0.3.0"));
            assert!(linker.instances.contains_key("demo:api/ops@0.3.0"));
            assert!(linker.instances.contains_key("ops"));
            assert!(linker.instances["demo:api/types-only@0.3.0"].registered_resources.iter().any(|(n, _)| n == "token"));
            assert!(linker.instances["demo:api/ops@0.3.0"].registered_resources.iter().any(|(n, _)| n == "token"));

            let mut store = wtime_component_host::Store(HostImpl);
            let world = EdgeWorld::instantiate(&mut store, &wtime_component_host::NativeComponent, &linker).unwrap();
            let _ = world.instance();
            let _ = world.ops();
        "#,
    );
}

#[test]
fn guest_bindings_compile_cleanly_on_wasm32_and_align_with_host_types() {
    let wit = r#"
        package demo:guest@0.1.0;

        interface types {
            record point { x: u32, y: u32 }
            record payload {
                title: string,
                points: list<point>,
                raw: list<u8>,
                tag: option<u64>,
            }
            enum mode { fast, accurate, strict }
            flags caps { read, write, admin }
            variant action {
                noop,
                move-to(point),
                send(string),
                scale(f64),
            }
        }

        interface host-api {
            use types.{point, payload, mode, caps, action};

            add: func(a: u32, b: u32) -> u32;
            echo: func(msg: string) -> string;
            transform: func(p: payload, m: mode, c: caps) -> result<action, string>;
            many-params: func(
                a0: u32, a1: u32, a2: u32, a3: u32,
                a4: u32, a5: u32, a6: u32, a7: u32,
                a8: u32, a9: u32, a10: u32, a11: u32,
                a12: u32, a13: u32, a14: u32, a15: u32,
                a16: u32
            ) -> point;
        }

        interface worker {
            use types.{point, payload, action};
            process: func(p: payload) -> result<action, string>;
            distance-sq: func(a: point, b: point) -> u64;
        }

        world my-guest {
            use types.{point, payload, mode, caps, action};
            import host-api;
            import log: func(msg: string);
            export worker;
            export greet: func(name: string) -> string;
            export sum-points: func(items: list<point>) -> point;
            export spilled-export: func(
                a0: u32, a1: u32, a2: u32, a3: u32,
                a4: u32, a5: u32, a6: u32, a7: u32,
                a8: u32, a9: u32, a10: u32, a11: u32,
                a12: u32, a13: u32, a14: u32, a15: u32,
                a16: u32
            ) -> u32;
        }
    "#;

    let guest_opts = BindgenOptions {
        world: Some("my-guest".to_owned()),
        guest: true,
        ..BindgenOptions::default()
    };
    let guest_code = generate_bindings(wit, &guest_opts).expect("generate guest bindings");
    let guest_code2 = generate_bindings(wit, &guest_opts).expect("deterministic guest bindings");
    assert_eq!(guest_code, guest_code2);

    // Host and guest generate identical Rust type definitions and field names.
    let host_code = generate_bindings(
        wit,
        &BindgenOptions {
            world: Some("my-guest".to_owned()),
            guest: false,
            ..BindgenOptions::default()
        },
    )
    .expect("generate host bindings");
    for shared_item in [
        "pub struct Point",
        "pub struct Payload",
        "pub enum Mode",
        "pub struct Caps(pub u32)",
        "pub const READ: Self = Self(1u32 << 0);",
        "pub enum Action",
        "pub const INTERFACE_NAME: &str = \"demo:guest/host-api@0.1.0\";",
        "pub const INTERFACE_NAME: &str = \"demo:guest/worker@0.1.0\";",
    ] {
        assert!(
            host_code.contains(shared_item),
            "host missing {shared_item}"
        );
        assert!(
            guest_code.contains(shared_item),
            "guest missing {shared_item}"
        );
    }

    // Guest bindings expose safe imports, Guest traits, export! macro, cabi_realloc, cabi_post_*.
    assert!(guest_code.contains("wasm_import_module = \"demo:guest/host-api@0.1.0\""));
    assert!(guest_code.contains("wasm_import_module = \"$root\""));
    assert!(guest_code.contains("pub trait Guest"));
    assert!(guest_code.contains("macro_rules! export"));
    assert!(guest_code.contains("macro_rules! export_my_guest"));
    assert!(guest_code.contains("export_name = \"cabi_realloc\""));
    assert!(guest_code.contains("export_name = \"cabi_post_greet\""));
    assert!(guest_code.contains("export_name = \"demo:guest/worker@0.1.0#process\""));
    assert!(guest_code.contains("export_name = \"cabi_post_demo:guest/worker@0.1.0#process\""));

    // Compile the generated guest bindings + an implementation struct with
    // `rustc --edition=2024 --crate-type=cdylib --target=wasm32-unknown-unknown -D warnings`!
    let dir = fresh_temp_dir("guest_wasm32");
    let src_path = dir.join("guest_lib.rs");
    let wasm_out = dir.join("guest_lib.wasm");
    let full_guest = format!(
        r#"
{guest_code}

struct MyImpl;

impl Guest for MyImpl {{
    fn greet(name: String) -> String {{
        log(format!("greeting {{name}}"));
        let echoed = host_api::echo(name);
        let _ = host_api::add(1, 2);
        let _ = host_api::many_params(1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12, 13, 14, 15, 16, 17);
        format!("hello {{echoed}}")
    }}

    fn sum_points(items: Vec<types::Point>) -> types::Point {{
        let mut x = 0u32;
        let mut y = 0u32;
        for p in items {{
            x = x.wrapping_add(p.x);
            y = y.wrapping_add(p.y);
        }}
        types::Point {{ x, y }}
    }}

    fn spilled_export(
        a0: u32, a1: u32, a2: u32, a3: u32,
        a4: u32, a5: u32, a6: u32, a7: u32,
        a8: u32, a9: u32, a10: u32, a11: u32,
        a12: u32, a13: u32, a14: u32, a15: u32,
        a16: u32,
    ) -> u32 {{
        a0 + a1 + a2 + a3 + a4 + a5 + a6 + a7 + a8 + a9 + a10 + a11 + a12 + a13 + a14 + a15 + a16
    }}
}}

impl worker::Guest for MyImpl {{
    fn process(p: types::Payload) -> Result<types::Action, String> {{
        host_api::transform(p, types::Mode::Accurate, types::Caps::READ | types::Caps::WRITE)
    }}

    fn distance_sq(a: types::Point, b: types::Point) -> u64 {{
        let dx = i64::from(a.x) - i64::from(b.x);
        let dy = i64::from(a.y) - i64::from(b.y);
        (dx * dx + dy * dy) as u64
    }}
}}

export!(MyImpl);
"#
    );
    fs::write(&src_path, &full_guest).expect("write guest_lib.rs");

    let output = Command::new("rustc")
        .arg("--edition=2024")
        .arg("--crate-type=cdylib")
        .arg("--target=wasm32-unknown-unknown")
        .arg("-D")
        .arg("warnings")
        .arg(&src_path)
        .arg("-o")
        .arg(&wasm_out)
        .output()
        .expect("spawn rustc wasm32-unknown-unknown");
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        let _ = fs::remove_dir_all(&dir);
        panic!(
            "rustc --target wasm32-unknown-unknown failed on generated guest bindings:\n{stderr}\n--- GENERATED ---\n{guest_code}"
        );
    }
    let wasm_bytes = fs::read(&wasm_out).expect("read compiled wasm");
    assert!(
        wasm_bytes.starts_with(&[0x00, 0x61, 0x73, 0x6d, 0x01, 0x00, 0x00, 0x00]),
        "expected valid core Wasm binary output"
    );
    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn multi_file_wit_dir_and_deps_bindgen_and_cli_guest_flag() {
    let dir = fresh_temp_dir("multi_dir");
    let wit_dir = dir.join("wit");
    let deps_dir = wit_dir.join("deps").join("acme-common-0.2.0");
    fs::create_dir_all(&deps_dir).expect("create deps dir");

    let dep_file = deps_dir.join("types.wit");
    let root_types = wit_dir.join("types.wit");
    let root_world = wit_dir.join("world.wit");

    fs::write(
        &dep_file,
        r#"
            package acme:common@0.2.0;
            interface shared {
                record id { value: u64 }
            }
        "#,
    )
    .unwrap();
    fs::write(
        &root_types,
        r#"
            package acme:app@0.1.0;
            interface api {
                use acme:common/shared@0.2.0.{id};
                lookup: func(key: id) -> option<string>;
            }
        "#,
    )
    .unwrap();
    fs::write(
        &root_world,
        r#"
            package acme:app@0.1.0;
            world app {
                import api;
                export ping: func() -> string;
            }
        "#,
    )
    .unwrap();

    let host_out = generate_bindings_from_path(&wit_dir, &BindgenOptions::default())
        .expect("generate host bindings from directory");
    assert_eq!(host_out.source_files.len(), 3);
    assert!(host_out.source_files.contains(&dep_file));
    assert!(host_out.source_files.contains(&root_types));
    assert!(host_out.source_files.contains(&root_world));
    assert!(host_out.code.contains("pub struct Id"));
    assert!(host_out.code.contains("pub struct App<T>"));

    let bin = env!("CARGO_BIN_EXE_wtime-bindgen");
    let cli_guest = Command::new(bin)
        .arg(&wit_dir)
        .arg("--guest")
        .arg("--world")
        .arg("app")
        .output()
        .expect("run wtime-bindgen --guest on directory");
    assert!(
        cli_guest.status.success(),
        "cli failed: {}",
        String::from_utf8_lossy(&cli_guest.stderr)
    );
    let cli_code = String::from_utf8(cli_guest.stdout).unwrap();
    assert!(cli_code.contains("pub struct Id"));
    assert!(cli_code.contains("pub trait Guest"));
    assert!(cli_code.contains("macro_rules! export"));

    let _ = fs::remove_dir_all(&dir);
}
