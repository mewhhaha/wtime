//! GC value conversions and object field storage.

use super::{AnyRef, ArrayRef, EqRef, ExnRef, ExternRef, I31, Rooted, StructRef, Val, ValRaw};

use crate::error::{Error, Result};
use crate::store::StoreInner;
use crate::types::CanonComposite;

use wtime_aot::x64::module::GcStorageKind;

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
        if (w & 1) != 0 {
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

    pub(crate) fn to_abi_word(self, store: &StoreInner) -> Result<u64> {
        match &self {
            Self::I32(v) => Ok(u64::from(*v as u32)),
            Self::I64(v) => Ok(*v as u64),
            Self::F32(b) => Ok(u64::from(*b)),
            Self::F64(b) => Ok(*b),
            Self::V128(v) => Ok(*v as u64),
            Self::FuncRef(None) => Ok(0),
            Self::FuncRef(Some(f)) => {
                if f.store_id != store.id {
                    return Err(Error::msg("Func belongs to another Store"));
                }
                Ok(f.func_ref_ptr as u64)
            }
            Self::ExternRef(None) => Ok(0),
            Self::ExternRef(Some(r)) => r.read_abi_word(store),
            Self::AnyRef(None) => Ok(0),
            Self::AnyRef(Some(r)) => r.read_abi_word(store),
            Self::ExnRef(None) => Ok(0),
            Self::ExnRef(Some(r)) => r.read_abi_word(store),
        }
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
                    WH::Defined(idx) | WH::ExactDefined(idx) => {
                        let is_func = matches!(
                            store.ensure_type_info(idx.0).composite,
                            CanonComposite::Func { .. }
                        );
                        if is_func {
                            Ok(Self::FuncRef(if w == 0 {
                                None
                            } else {
                                Some(crate::instance::Func::from_raw_ptr(
                                    store.id,
                                    w as *const crate::abi::StoreFuncRef,
                                ))
                            }))
                        } else {
                            Ok(Self::AnyRef(if w == 0 {
                                None
                            } else {
                                Some(Rooted::from_abi_word(store, w, false, false))
                            }))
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
) -> Result<Val> {
    unsafe {
        match sk {
            GcStorageKind::I8 => Ok(Val::I32(i32::from(*ptr))),
            GcStorageKind::I16 => Ok(Val::I32(i32::from(*(ptr as *const u16)))),
            GcStorageKind::I32 => Ok(Val::I32(*(ptr as *const i32))),
            GcStorageKind::I64 => Ok(Val::I64(*(ptr as *const i64))),
            GcStorageKind::F32 => Ok(Val::F32(*(ptr as *const u32))),
            GcStorageKind::F64 => Ok(Val::F64(*(ptr as *const u64))),
            GcStorageKind::V128 => Ok(Val::V128(*(ptr as *const u128))),
            GcStorageKind::GcRef => {
                let w = *(ptr as *const u64);
                Ok(Val::AnyRef(if w == 0 {
                    None
                } else {
                    Some(Rooted::from_abi_word(store, w, false, false))
                }))
            }
            GcStorageKind::ExternRef => {
                let w = *(ptr as *const u64);
                Ok(Val::ExternRef(if w == 0 {
                    None
                } else {
                    Some(Rooted::from_abi_word(store, w, true, false))
                }))
            }
            GcStorageKind::OtherRef => {
                let w = *(ptr as *const u64);
                Ok(Val::FuncRef(if w == 0 {
                    None
                } else {
                    Some(crate::instance::Func::from_raw_ptr(
                        store.id,
                        w as *const crate::abi::StoreFuncRef,
                    ))
                }))
            }
        }
    }
}

pub(super) unsafe fn write_gc_storage(
    store: &StoreInner,
    obj_ptr: u64,
    ptr: *mut u8,
    sk: GcStorageKind,
    val: &Val,
) -> Result<()> {
    unsafe {
        match sk {
            GcStorageKind::I8 => {
                let Val::I32(v) = *val else {
                    return Err(Error::msg("expected I32 for i8 GC storage"));
                };
                *ptr = v as u8;
            }
            GcStorageKind::I16 => {
                let Val::I32(v) = *val else {
                    return Err(Error::msg("expected I32 for i16 GC storage"));
                };
                *(ptr as *mut u16) = v as u16;
            }
            GcStorageKind::I32 => {
                let Val::I32(v) = *val else {
                    return Err(Error::msg("expected I32 for i32 GC storage"));
                };
                *(ptr as *mut i32) = v;
            }
            GcStorageKind::I64 => {
                let Val::I64(v) = *val else {
                    return Err(Error::msg("expected I64 for i64 GC storage"));
                };
                *(ptr as *mut i64) = v;
            }
            GcStorageKind::F32 => {
                let Val::F32(b) = *val else {
                    return Err(Error::msg("expected F32 for f32 GC storage"));
                };
                *(ptr as *mut u32) = b;
            }
            GcStorageKind::F64 => {
                let Val::F64(b) = *val else {
                    return Err(Error::msg("expected F64 for f64 GC storage"));
                };
                *(ptr as *mut u64) = b;
            }
            GcStorageKind::V128 => {
                let Val::V128(v) = *val else {
                    return Err(Error::msg("expected V128 for v128 GC storage"));
                };
                *(ptr as *mut u128) = v;
            }
            GcStorageKind::GcRef | GcStorageKind::ExternRef => {
                let word = val.to_abi_word(store)?;
                *(ptr as *mut u64) = word;
                store.gc.write_barrier(obj_ptr, word);
            }
            GcStorageKind::OtherRef => {
                *(ptr as *mut u64) = val.to_abi_word(store)?;
            }
        }
    }
    Ok(())
}
