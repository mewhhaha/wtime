//! GC value conversions and object field storage.

use super::{
    AnyRef, ArrayRef, ContRef, EqRef, ExnRef, ExternRef, I31, Rooted, StructRef, Val, ValRaw,
};

use crate::error::{Error, Result};
use crate::store::StoreInner;
use crate::types::{CanonComposite, CanonTypeInfo, HeapType, ValType};

use wtime_types::{HeapType as WH, RefType as WR, TypeIdx, ValType as WV};

use wtime_aot::x64::module::{
    GC_HDR_KIND_ARRAY, GC_HDR_KIND_INTERNAL_EXTERN, GC_HDR_KIND_STRUCT, GcStorageKind,
};

impl I31 {
    pub const fn wrapping_i32(v: i32) -> Self {
        Self((v as u32) & 0x7fff_ffff)
    }

    pub const fn wrapping_u32(v: u32) -> Self {
        Self(v & 0x7fff_ffff)
    }

    pub const fn new_i32(v: i32) -> Option<Self> {
        if v >= -(1 << 30) && v < (1 << 30) {
            Some(Self((v as u32) & 0x7fff_ffff))
        } else {
            None
        }
    }

    pub const fn new_u32(v: u32) -> Option<Self> {
        if v < (1 << 31) { Some(Self(v)) } else { None }
    }

    pub const fn get_i32(self) -> i32 {
        ((self.0 << 1) as i32) >> 1
    }

    pub const fn get_u32(self) -> u32 {
        self.0
    }

    #[inline]
    pub(crate) const fn to_abi_word(self) -> u64 {
        (((self.0 as u64) << 1) | 1) & 0xffff_ffff
    }

    #[inline]
    pub(crate) const fn from_abi_word(w: u64) -> Option<Self> {
        if w <= u32::MAX as u64 && (w & 1) != 0 {
            Some(Self(((w as u32) >> 1) & 0x7fff_ffff))
        } else {
            None
        }
    }
}

impl ValRaw {
    pub const fn i32(v: i32) -> Self {
        Self { i32: v }
    }
    pub const fn i64(v: i64) -> Self {
        Self { i64: v }
    }
    pub const fn f32(bits: u32) -> Self {
        Self { f32: bits }
    }
    pub const fn f64(bits: u64) -> Self {
        Self { f64: bits }
    }
    pub const fn v128(v: u128) -> Self {
        Self { v128: v }
    }
    pub const fn anyref(raw: u32) -> Self {
        Self { anyref: raw }
    }
    pub const fn externref(raw: u32) -> Self {
        Self { externref: raw }
    }
    pub const fn null() -> Self {
        Self { raw_u64: 0 }
    }
    pub fn get_i32(&self) -> i32 {
        unsafe { self.i32 }
    }
    pub fn get_i64(&self) -> i64 {
        unsafe { self.i64 }
    }
    pub fn get_f32(&self) -> u32 {
        unsafe { self.f32 }
    }
    pub fn get_f64(&self) -> u64 {
        unsafe { self.f64 }
    }
    pub fn get_v128(&self) -> u128 {
        unsafe { self.v128 }
    }
    pub fn get_anyref(&self) -> u32 {
        unsafe { self.anyref }
    }
    pub fn get_externref(&self) -> u32 {
        unsafe { self.externref }
    }
    pub fn get_u64(&self) -> u64 {
        unsafe { self.raw_u64 }
    }
}

impl From<Rooted<AnyRef>> for Val {
    fn from(r: Rooted<AnyRef>) -> Self {
        Self::AnyRef(Some(r))
    }
}
impl From<Rooted<EqRef>> for Val {
    fn from(r: Rooted<EqRef>) -> Self {
        Self::AnyRef(Some(r.to_anyref()))
    }
}
impl From<Rooted<StructRef>> for Val {
    fn from(r: Rooted<StructRef>) -> Self {
        Self::AnyRef(Some(r.to_anyref()))
    }
}
impl From<Rooted<ArrayRef>> for Val {
    fn from(r: Rooted<ArrayRef>) -> Self {
        Self::AnyRef(Some(r.to_anyref()))
    }
}
impl From<Rooted<ExternRef>> for Val {
    fn from(r: Rooted<ExternRef>) -> Self {
        Self::ExternRef(Some(r))
    }
}
impl From<Rooted<ExnRef>> for Val {
    fn from(r: Rooted<ExnRef>) -> Self {
        Self::ExnRef(Some(r))
    }
}
impl From<crate::instance::Func> for Val {
    fn from(f: crate::instance::Func) -> Self {
        Self::FuncRef(Some(f))
    }
}
impl From<ContRef> for Val {
    fn from(c: ContRef) -> Self {
        Self::ContRef(Some(c))
    }
}

pub(crate) fn host_type_to_wasm(store: &StoreInner, ty: &ValType) -> Result<WV> {
    if let ValType::Ref(rt) = ty {
        let engine = match rt.heap_type() {
            HeapType::ConcreteFunc(ty) => &ty.engine,
            HeapType::ConcreteStruct(ty) => &ty.engine,
            HeapType::ConcreteArray(ty) => &ty.engine,
            HeapType::ConcreteCont(ty) => &ty.engine,
            _ => return Ok(ty.to_wasm()),
        };
        if engine.id != store.engine.inner.id {
            return Err(Error::msg("reference type belongs to another Engine"));
        }
    }
    Ok(ty.to_wasm())
}

pub(crate) fn heap_family(types: &[CanonTypeInfo], heap: WH) -> Option<WH> {
    match heap {
        WH::Defined(idx) | WH::ExactDefined(idx) => match &types.get(idx.0 as usize)?.composite {
            CanonComposite::Func { .. } => Some(WH::Func),
            CanonComposite::Struct { .. } => Some(WH::Struct),
            CanonComposite::Array { .. } => Some(WH::Array),
            CanonComposite::Cont { .. } => Some(WH::Cont),
        },
        _ => Some(heap),
    }
}

pub(crate) fn ref_type_matches(types: &[CanonTypeInfo], sub: WR, sup: WR) -> bool {
    if sub.nullable && !sup.nullable {
        return false;
    }
    let Some(sub_family) = heap_family(types, sub.heap) else {
        return false;
    };
    let Some(sup_family) = heap_family(types, sup.heap) else {
        return false;
    };
    if sub.heap == sup.heap {
        return true;
    }
    match (sub.heap, sup.heap) {
        (WH::ExactDefined(a), WH::ExactDefined(b)) => a == b,
        (WH::Defined(a) | WH::ExactDefined(a), WH::Defined(b)) => {
            let sub = &types[a.0 as usize];
            let sup = &types[b.0 as usize];
            let depth = sup.depth as usize;
            sub.depth >= sup.depth
                && sub
                    .display
                    .get(depth)
                    .or_else(|| sub.supertypes_all.get(depth))
                    == Some(&b.0)
        }
        (_, WH::Defined(_) | WH::ExactDefined(_)) => matches!(
            (sub.heap, sup_family),
            (WH::NoFunc, WH::Func) | (WH::NoCont, WH::Cont) | (WH::None, WH::Struct | WH::Array)
        ),
        _ => {
            matches!(
                (sub_family, sup_family),
                (
                    WH::None,
                    WH::Any | WH::Eq | WH::I31 | WH::Struct | WH::Array
                ) | (WH::NoFunc, WH::Func)
                    | (WH::NoExtern, WH::Extern)
                    | (WH::NoExn, WH::Exn)
                    | (WH::NoCont, WH::Cont)
                    | (WH::Eq, WH::Any)
                    | (WH::I31 | WH::Struct | WH::Array, WH::Any | WH::Eq)
            ) || sub_family == sup_family
        }
    }
}

impl Val {
    pub fn unwrap_i32(&self) -> i32 {
        match *self {
            Self::I32(v) => v,
            _ => panic!("Val is not I32"),
        }
    }
    pub fn unwrap_i64(&self) -> i64 {
        match *self {
            Self::I64(v) => v,
            _ => panic!("Val is not I64"),
        }
    }
    pub fn unwrap_f32(&self) -> f32 {
        match *self {
            Self::F32(b) => f32::from_bits(b),
            _ => panic!("Val is not F32"),
        }
    }
    pub fn unwrap_f64(&self) -> f64 {
        match *self {
            Self::F64(b) => f64::from_bits(b),
            _ => panic!("Val is not F64"),
        }
    }
    pub fn unwrap_anyref(&self) -> Option<Rooted<AnyRef>> {
        match *self {
            Self::AnyRef(r) => r,
            _ => panic!("Val is not AnyRef"),
        }
    }
    pub fn unwrap_externref(&self) -> Option<Rooted<ExternRef>> {
        match *self {
            Self::ExternRef(r) => r,
            _ => panic!("Val is not ExternRef"),
        }
    }
    pub fn unwrap_funcref(&self) -> Option<crate::instance::Func> {
        match *self {
            Self::FuncRef(f) => f,
            _ => panic!("Val is not FuncRef"),
        }
    }
    /// Unwraps a [`Val::ContRef`], panicking if this value is not a continuation reference.
    pub fn unwrap_contref(&self) -> Option<ContRef> {
        match *self {
            Self::ContRef(c) => c,
            _ => panic!("Val is not ContRef"),
        }
    }
    pub fn i32(&self) -> Option<i32> {
        match *self {
            Self::I32(v) => Some(v),
            _ => None,
        }
    }
    pub fn i64(&self) -> Option<i64> {
        match *self {
            Self::I64(v) => Some(v),
            _ => None,
        }
    }
    pub fn f32(&self) -> Option<f32> {
        match *self {
            Self::F32(b) => Some(f32::from_bits(b)),
            _ => None,
        }
    }
    pub fn f64(&self) -> Option<f64> {
        match *self {
            Self::F64(b) => Some(f64::from_bits(b)),
            _ => None,
        }
    }
    pub fn anyref(&self) -> Option<Option<Rooted<AnyRef>>> {
        match *self {
            Self::AnyRef(r) => Some(r),
            _ => None,
        }
    }
    pub fn externref(&self) -> Option<Option<Rooted<ExternRef>>> {
        match *self {
            Self::ExternRef(r) => Some(r),
            _ => None,
        }
    }
    /// Returns the inner optional [`ContRef`] if this value is [`Val::ContRef`].
    pub fn contref(&self) -> Option<Option<ContRef>> {
        match *self {
            Self::ContRef(c) => Some(c),
            _ => None,
        }
    }

    pub(crate) fn encode(self, store: &StoreInner, ty: WV) -> Result<[u64; 2]> {
        let mismatch = || Error::msg("host value does not match the Wasm type");
        let word = match (self, ty) {
            (Self::I32(v), WV::I32) => u64::from(v as u32),
            (Self::I64(v), WV::I64) => v as u64,
            (Self::F32(v), WV::F32) => u64::from(v),
            (Self::F64(v), WV::F64) => v,
            (Self::V128(v), WV::V128) => return Ok([v as u64, (v >> 64) as u64]),
            (val, WV::Ref(expected)) => {
                let (word, heap) = match val {
                    Self::FuncRef(Some(f)) => {
                        if f.store_id != store.id {
                            return Err(Error::msg("Func belongs to another Store"));
                        }
                        let cid = unsafe { (*f.func_ref_ptr).canon_type_id };
                        (f.func_ref_ptr as u64, WH::ExactDefined(TypeIdx(cid)))
                    }
                    Self::FuncRef(None) => (0, WH::NoFunc),
                    Self::ExternRef(r) => {
                        let word = r.map(|r| r.read_abi_word(store)).transpose()?.unwrap_or(0);
                        (word, if word == 0 { WH::NoExtern } else { WH::Extern })
                    }
                    Self::ExnRef(r) => {
                        let word = r.map(|r| r.read_abi_word(store)).transpose()?.unwrap_or(0);
                        (word, if word == 0 { WH::NoExn } else { WH::Exn })
                    }
                    Self::ContRef(None) => (0, WH::NoCont),
                    Self::ContRef(Some(cr)) => {
                        if cr.store_id != store.id {
                            return Err(Error::msg("ContRef belongs to another Store"));
                        }
                        let heap = if cr.cont_cid == u32::MAX {
                            WH::Cont
                        } else {
                            WH::ExactDefined(TypeIdx(cr.cont_cid))
                        };
                        (cr.handle, heap)
                    }
                    Self::AnyRef(r) => {
                        let word = r.map(|r| r.read_abi_word(store)).transpose()?.unwrap_or(0);
                        let heap = if word == 0 {
                            WH::None
                        } else if I31::from_abi_word(word).is_some() {
                            WH::I31
                        } else if store.gc.is_valid_active_heap_ptr(word, &store.state) {
                            let hdr = unsafe { *(word as *const u32) };
                            match hdr & 7 {
                                GC_HDR_KIND_STRUCT | GC_HDR_KIND_ARRAY => {
                                    WH::ExactDefined(TypeIdx(hdr >> 3))
                                }
                                GC_HDR_KIND_INTERNAL_EXTERN => WH::Any,
                                _ => return Err(mismatch()),
                            }
                        } else {
                            return Err(mismatch());
                        };
                        (word, heap)
                    }
                    _ => return Err(mismatch()),
                };
                let registry = store
                    .engine
                    .inner
                    .types
                    .read()
                    .unwrap_or_else(|e| e.into_inner());
                if !ref_type_matches(&registry.infos, WR::new(word == 0, heap), expected) {
                    return Err(mismatch());
                }
                word
            }
            _ => return Err(mismatch()),
        };
        Ok([word, 0])
    }

    pub(crate) fn from_abi_words(
        store: &mut StoreInner,
        vt: wtime_types::ValType,
        words: &[u64],
    ) -> Result<Self> {
        use wtime_types::{HeapType as WH, ValType as WV};
        match vt {
            WV::I32 => Ok(Self::I32(words[0] as i32)),
            WV::I64 => Ok(Self::I64(words[0] as i64)),
            WV::F32 => Ok(Self::F32(words[0] as u32)),
            WV::F64 => Ok(Self::F64(words[0])),
            WV::V128 => Ok(Self::V128(
                u128::from(words[0]) | (u128::from(words[1]) << 64),
            )),
            WV::Ref(rt) => {
                let w = words[0];
                match rt.heap {
                    WH::Extern | WH::NoExtern => Ok(Self::ExternRef(if w == 0 {
                        None
                    } else {
                        Some(Rooted::from_abi_word(store, w, true, false))
                    })),
                    WH::Func | WH::NoFunc => Ok(Self::FuncRef(if w == 0 {
                        None
                    } else {
                        Some(crate::instance::Func::from_raw_ptr(
                            store.id,
                            w as *const crate::abi::StoreFuncRef,
                        ))
                    })),
                    WH::Exn | WH::NoExn => Ok(Self::ExnRef(if w == 0 {
                        None
                    } else {
                        Some(Rooted::from_abi_word(store, w, false, true))
                    })),
                    WH::Cont | WH::NoCont => Ok(Self::ContRef(if w == 0 {
                        None
                    } else {
                        let cont_cid = store
                            .conts
                            .cont_type_of_including_consumed(w)
                            .unwrap_or(u32::MAX);
                        Some(ContRef {
                            store_id: store.id,
                            handle: w,
                            cont_cid,
                        })
                    })),
                    WH::Defined(idx) | WH::ExactDefined(idx) => {
                        match store.ensure_type_info(idx.0).composite {
                            CanonComposite::Func { .. } => Ok(Self::FuncRef(if w == 0 {
                                None
                            } else {
                                Some(crate::instance::Func::from_raw_ptr(
                                    store.id,
                                    w as *const crate::abi::StoreFuncRef,
                                ))
                            })),
                            CanonComposite::Cont { .. } => Ok(Self::ContRef(if w == 0 {
                                None
                            } else {
                                let cont_cid = store
                                    .conts
                                    .cont_type_of_including_consumed(w)
                                    .filter(|&cid| cid != u32::MAX)
                                    .unwrap_or(idx.0);
                                Some(ContRef {
                                    store_id: store.id,
                                    handle: w,
                                    cont_cid,
                                })
                            })),
                            _ => Ok(Self::AnyRef(if w == 0 {
                                None
                            } else {
                                Some(Rooted::from_abi_word(store, w, false, false))
                            })),
                        }
                    }
                    _ => Ok(Self::AnyRef(if w == 0 {
                        None
                    } else {
                        Some(Rooted::from_abi_word(store, w, false, false))
                    })),
                }
            }
        }
    }
}

pub(super) unsafe fn read_gc_storage(
    store: &mut StoreInner,
    ptr: *const u8,
    sk: GcStorageKind,
    ty: wtime_types::StorageType,
) -> Result<Val> {
    let arena_base = store.gc.arena_base as u64;
    let words = unsafe {
        match sk {
            GcStorageKind::I8 => [u64::from(*ptr), 0],
            GcStorageKind::I16 => [u64::from(ptr.cast::<u16>().read()), 0],
            GcStorageKind::I32 | GcStorageKind::F32 => [u64::from(ptr.cast::<u32>().read()), 0],
            GcStorageKind::GcRef => [
                super::decode_heap_gc_ref(arena_base, ptr.cast::<u32>().read()),
                0,
            ],
            GcStorageKind::ExternRef => [
                super::decode_heap_extern_ref(arena_base, ptr.cast::<u32>().read()),
                0,
            ],
            GcStorageKind::V128 => {
                let v = ptr.cast::<u128>().read_unaligned();
                [v as u64, (v >> 64) as u64]
            }
            _ => [ptr.cast::<u64>().read(), 0],
        }
    };
    Val::from_abi_words(store, ty.unpacked(), &words)
}

/// Writes an initial field/element value into a freshly allocated GC object without reading
/// uninitialized or recycled storage bytes into the SATB deletion buffer.
pub(super) unsafe fn init_gc_storage(
    store: &mut StoreInner,
    obj_ptr: u64,
    ptr: *mut u8,
    sk: GcStorageKind,
    [lo, hi]: [u64; 2],
) {
    if store.gc.mark_phase_active && obj_ptr != 0 && obj_ptr < store.gc.nursery_base() {
        let field_len = sk.store_byte_size() as usize;
        store.gc.prepare_old_write_for_incremental(obj_ptr, 8);
        store
            .gc
            .prepare_old_write_for_incremental(ptr as u64, field_len);
    }
    unsafe {
        match sk {
            GcStorageKind::I8 => ptr.write(lo as u8),
            GcStorageKind::I16 => ptr.cast::<u16>().write(lo as u16),
            GcStorageKind::I32 | GcStorageKind::F32 => ptr.cast::<u32>().write(lo as u32),
            GcStorageKind::V128 => {
                ptr.cast::<u128>()
                    .write_unaligned(u128::from(lo) | (u128::from(hi) << 64));
            }
            GcStorageKind::GcRef | GcStorageKind::ExternRef => {
                ptr.cast::<u32>()
                    .write(super::encode_heap_ref(store.gc.arena_base as u64, lo));
                store.gc.write_barrier(obj_ptr, lo);
            }
            _ => ptr.cast::<u64>().write(lo),
        }
    }
}

pub(super) unsafe fn write_gc_storage(
    store: &mut StoreInner,
    obj_ptr: u64,
    ptr: *mut u8,
    sk: GcStorageKind,
    [lo, hi]: [u64; 2],
) {
    let arena_base = store.gc.arena_base as u64;
    if store.gc.mark_phase_active {
        if obj_ptr != 0 && obj_ptr < store.gc.nursery_base() {
            let field_len = sk.store_byte_size() as usize;
            store.gc.prepare_old_write_for_incremental(obj_ptr, 8);
            store
                .gc
                .prepare_old_write_for_incremental(ptr as u64, field_len);
        }
        if matches!(sk, GcStorageKind::GcRef | GcStorageKind::ExternRef) {
            let raw = unsafe { ptr.cast::<u32>().read() };
            let prev = if sk == GcStorageKind::ExternRef {
                super::decode_heap_extern_ref(arena_base, raw)
            } else {
                super::decode_heap_gc_ref(arena_base, raw)
            };
            store.gc.record_satb_old_val(prev);
        }
    }
    unsafe {
        match sk {
            GcStorageKind::I8 => ptr.write(lo as u8),
            GcStorageKind::I16 => ptr.cast::<u16>().write(lo as u16),
            GcStorageKind::I32 | GcStorageKind::F32 => ptr.cast::<u32>().write(lo as u32),
            GcStorageKind::V128 => {
                ptr.cast::<u128>()
                    .write_unaligned(u128::from(lo) | (u128::from(hi) << 64));
            }
            GcStorageKind::GcRef | GcStorageKind::ExternRef => {
                ptr.cast::<u32>()
                    .write(super::encode_heap_ref(arena_base, lo));
                store.gc.write_barrier(obj_ptr, lo);
            }
            _ => ptr.cast::<u64>().write(lo),
        }
    }
}
