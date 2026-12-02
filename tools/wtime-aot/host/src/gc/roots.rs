//! Root scopes, owned roots, and reference conversions.

use super::{
    AnyRef, ArrayRef, EqRef, ExnRef, ExternRef, GcRefType, I31, OwnedRootToken, OwnedRooted,
    RootScope, Rooted, RootedRef, StructRef, gc_bump_alloc,
};

use crate::error::{Error, Result};
use crate::store::{AsContext, AsContextMut, StoreInner};
use crate::types::{ArrayType, StructType};

use std::any::Any;
use std::marker::PhantomData;
use std::sync::Arc;

use wtime_aot::x64::module::{
    GC_EXT_I31_TAG_HI, GC_HDR_KIND_ARRAY, GC_HDR_KIND_INTERNAL_EXTERN, GC_HDR_KIND_STRUCT,
};

impl GcRefType for AnyRef {}
impl GcRefType for EqRef {}
impl GcRefType for StructRef {}
impl GcRefType for ArrayRef {}
impl GcRefType for ExternRef {}
impl GcRefType for ExnRef {}

impl<T: GcRefType> Clone for Rooted<T> {
    fn clone(&self) -> Self {
        *self
    }
}
impl<T: GcRefType> Copy for Rooted<T> {}

impl Drop for OwnedRootToken {
    fn drop(&mut self) {
        self.cleanup
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .push((self.slot_idx, self.generation));
    }
}

impl<T: GcRefType> Clone for OwnedRooted<T> {
    fn clone(&self) -> Self {
        Self {
            store_id: self.store_id,
            token: Arc::clone(&self.token),
            _marker: PhantomData,
        }
    }
}

impl<T: GcRefType> std::fmt::Debug for OwnedRooted<T> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("OwnedRooted")
            .field("store_id", &self.store_id)
            .field("slot_idx", &self.token.slot_idx)
            .field("generation", &self.token.generation)
            .finish()
    }
}

impl<T: GcRefType> OwnedRooted<T> {
    pub(crate) fn from_abi_word(
        store: &mut StoreInner,
        word: u64,
        is_extern: bool,
        is_exn: bool,
    ) -> Self {
        let (idx, gen_id) = store.gc.alloc_host_root(word, is_extern, is_exn, true);
        Self {
            store_id: store.id,
            token: Arc::new(OwnedRootToken {
                slot_idx: idx,
                generation: gen_id,
                cleanup: Arc::clone(&store.dropped_owned_roots),
            }),
            _marker: PhantomData,
        }
    }

    pub fn to_rooted(&self, mut store: impl AsContextMut) -> Rooted<T> {
        let inner = store.as_store_inner_mut();
        let stale_handle = Rooted {
            store_id: self.store_id,
            slot_idx: self.token.slot_idx,
            generation: self.token.generation,
            _marker: PhantomData,
        };
        let Ok(val) = stale_handle.read_abi_word(inner) else {
            return stale_handle;
        };
        let slot = &inner.gc.host_roots[self.token.slot_idx as usize];
        let (is_ext, is_exn) = (slot.is_extern, slot.is_exn);
        let (idx, gen_id) = inner.gc.alloc_host_root(val, is_ext, is_exn, false);
        Rooted {
            store_id: self.store_id,
            slot_idx: idx,
            generation: gen_id,
            _marker: PhantomData,
        }
    }

    pub fn to_raw(&self, mut store: impl AsContextMut) -> Result<u32> {
        let inner = store.as_store_inner_mut();
        if inner.id != self.store_id {
            return Err(Error::msg("OwnedRooted belongs to another Store"));
        }
        let val = inner
            .gc
            .read_host_root(self.token.slot_idx, self.token.generation)?;
        Ok(inner.gc.abi_word_to_raw_u32(val))
    }
}

impl<T: GcRefType> RootedRef<T> for Rooted<T> {
    fn root_handle(&self) -> (u64, u32, u32) {
        (self.store_id, self.slot_idx, self.generation)
    }
}

impl<T: GcRefType> RootedRef<T> for OwnedRooted<T> {
    fn root_handle(&self) -> (u64, u32, u32) {
        (self.store_id, self.token.slot_idx, self.token.generation)
    }
}

impl<T: GcRefType, R: RootedRef<T> + ?Sized> RootedRef<T> for &R {
    fn root_handle(&self) -> (u64, u32, u32) {
        (**self).root_handle()
    }
}

impl<'a, S: AsContextMut> RootScope<'a, S> {
    pub fn new(store: &'a mut S) -> Self {
        store.as_store_inner_mut().gc.push_root_scope();
        Self { store }
    }
}

impl<S: AsContextMut> Drop for RootScope<'_, S> {
    fn drop(&mut self) {
        let inner = self.store.as_store_inner_mut();
        inner.gc.pop_root_scope();
    }
}

impl<S: AsContextMut> AsContext for RootScope<'_, S> {
    type Data = S::Data;
    fn as_context(&self) -> crate::store::StoreContext<'_, Self::Data> {
        self.store.as_context()
    }
    fn as_store_inner(&self) -> &StoreInner {
        self.store.as_store_inner()
    }
}

impl<S: AsContextMut> AsContextMut for RootScope<'_, S> {
    fn as_context_mut(&mut self) -> crate::store::StoreContextMut<'_, Self::Data> {
        self.store.as_context_mut()
    }
    fn as_store_inner_mut(&mut self) -> &mut StoreInner {
        self.store.as_store_inner_mut()
    }
}

impl<T: GcRefType> Rooted<T> {
    pub fn ref_eq(
        store: impl AsContext,
        a: &impl RootedRef<T>,
        b: &impl RootedRef<T>,
    ) -> Result<bool> {
        let inner = store.as_store_inner();
        let (sid_a, idx_a, gen_a) = a.root_handle();
        let (sid_b, idx_b, gen_b) = b.root_handle();
        if sid_a != inner.id || sid_b != inner.id {
            return Err(Error::msg(
                "Rooted::ref_eq called with handle from another Store",
            ));
        }
        let va = inner.gc.read_host_root(idx_a, gen_a)?;
        let vb = inner.gc.read_host_root(idx_b, gen_b)?;
        Ok(va == vb)
    }

    pub fn to_owned_rooted(&self, mut store: impl AsContextMut) -> Result<OwnedRooted<T>> {
        let inner = store.as_store_inner_mut();
        if inner.id != self.store_id {
            return Err(Error::msg("Rooted belongs to another Store"));
        }
        let val = inner.gc.read_host_root(self.slot_idx, self.generation)?;
        let slot = &inner.gc.host_roots[self.slot_idx as usize];
        let (is_ext, is_exn) = (slot.is_extern, slot.is_exn);
        let (idx, gen_id) = inner.gc.alloc_host_root(val, is_ext, is_exn, true);
        Ok(OwnedRooted {
            store_id: self.store_id,
            token: Arc::new(OwnedRootToken {
                slot_idx: idx,
                generation: gen_id,
                cleanup: Arc::clone(&inner.dropped_owned_roots),
            }),
            _marker: PhantomData,
        })
    }

    pub fn to_raw(&self, mut store: impl AsContextMut) -> Result<u32> {
        let inner = store.as_store_inner_mut();
        if inner.id != self.store_id {
            return Err(Error::msg("Rooted belongs to another Store"));
        }
        let val = inner.gc.read_host_root(self.slot_idx, self.generation)?;
        Ok(inner.gc.abi_word_to_raw_u32(val))
    }

    pub(crate) fn read_abi_word(&self, store: &StoreInner) -> Result<u64> {
        if store.id != self.store_id {
            return Err(Error::msg("Rooted belongs to another Store"));
        }
        store.gc.read_host_root(self.slot_idx, self.generation)
    }

    pub(crate) fn from_abi_word(
        store: &mut StoreInner,
        word: u64,
        is_extern: bool,
        is_exn: bool,
    ) -> Self {
        let (idx, gen_id) = store.gc.alloc_host_root(word, is_extern, is_exn, false);
        Self {
            store_id: store.id,
            slot_idx: idx,
            generation: gen_id,
            _marker: PhantomData,
        }
    }
}

// ---- Reference conversions & downcasts ----

impl Rooted<EqRef> {
    pub fn to_anyref(self) -> Rooted<AnyRef> {
        Rooted {
            store_id: self.store_id,
            slot_idx: self.slot_idx,
            generation: self.generation,
            _marker: PhantomData,
        }
    }

    pub fn ty(&self, store: impl AsContext) -> Result<crate::types::HeapType> {
        self.to_anyref().ty(store)
    }

    pub fn matches_ty(
        &self,
        store: impl AsContext,
        expected: &crate::types::HeapType,
    ) -> Result<bool> {
        Ok(self.ty(store)?.matches(expected))
    }

    pub fn as_struct(&self, store: impl AsContext) -> Result<Option<Rooted<StructRef>>> {
        self.to_anyref().as_struct(store)
    }

    pub fn as_array(&self, store: impl AsContext) -> Result<Option<Rooted<ArrayRef>>> {
        self.to_anyref().as_array(store)
    }

    pub fn as_i31(&self, store: impl AsContext) -> Result<Option<I31>> {
        self.to_anyref().as_i31(store)
    }
}

impl Rooted<AnyRef> {
    pub fn ty(&self, store: impl AsContext) -> Result<crate::types::HeapType> {
        let inner = store.as_store_inner();
        let word = self.read_abi_word(inner)?;
        if word == 0 {
            return Ok(crate::types::HeapType::None);
        }
        if (word & 1) != 0 {
            return Ok(crate::types::HeapType::I31);
        }
        let hdr = unsafe { *(word as *const u64) };
        let kind = hdr as u32 & 6;
        let cid = (hdr as u32) >> 3;
        match kind {
            GC_HDR_KIND_STRUCT => Ok(crate::types::HeapType::ConcreteStruct(
                StructType::from_canon(Arc::clone(&inner.engine.inner), cid),
            )),
            GC_HDR_KIND_ARRAY => Ok(crate::types::HeapType::ConcreteArray(
                ArrayType::from_canon(Arc::clone(&inner.engine.inner), cid),
            )),
            _ => Ok(crate::types::HeapType::Any),
        }
    }

    pub fn matches_ty(
        &self,
        store: impl AsContext,
        expected: &crate::types::HeapType,
    ) -> Result<bool> {
        Ok(self.ty(store)?.matches(expected))
    }

    pub fn as_i31(&self, store: impl AsContext) -> Result<Option<I31>> {
        let inner = store.as_store_inner();
        let word = self.read_abi_word(inner)?;
        Ok(I31::from_abi_word(word))
    }

    pub fn as_eqref(&self, store: impl AsContext) -> Result<Option<Rooted<EqRef>>> {
        let inner = store.as_store_inner();
        let word = self.read_abi_word(inner)?;
        if word == 0 {
            return Ok(None);
        }
        if (word & 1) != 0 {
            return Ok(Some(Rooted {
                store_id: self.store_id,
                slot_idx: self.slot_idx,
                generation: self.generation,
                _marker: PhantomData,
            }));
        }
        let hdr = unsafe { *(word as *const u64) };
        if (hdr as u32 & 6) == GC_HDR_KIND_INTERNAL_EXTERN {
            Ok(None)
        } else {
            Ok(Some(Rooted {
                store_id: self.store_id,
                slot_idx: self.slot_idx,
                generation: self.generation,
                _marker: PhantomData,
            }))
        }
    }

    pub fn as_struct(&self, store: impl AsContext) -> Result<Option<Rooted<StructRef>>> {
        let inner = store.as_store_inner();
        let word = self.read_abi_word(inner)?;
        if word == 0 || (word & 1) != 0 {
            return Ok(None);
        }
        let hdr = unsafe { *(word as *const u64) };
        if (hdr as u32 & 6) == GC_HDR_KIND_STRUCT {
            Ok(Some(Rooted {
                store_id: self.store_id,
                slot_idx: self.slot_idx,
                generation: self.generation,
                _marker: PhantomData,
            }))
        } else {
            Ok(None)
        }
    }

    pub fn as_array(&self, store: impl AsContext) -> Result<Option<Rooted<ArrayRef>>> {
        let inner = store.as_store_inner();
        let word = self.read_abi_word(inner)?;
        if word == 0 || (word & 1) != 0 {
            return Ok(None);
        }
        let hdr = unsafe { *(word as *const u64) };
        if (hdr as u32 & 6) == GC_HDR_KIND_ARRAY {
            Ok(Some(Rooted {
                store_id: self.store_id,
                slot_idx: self.slot_idx,
                generation: self.generation,
                _marker: PhantomData,
            }))
        } else {
            Ok(None)
        }
    }
}

impl AnyRef {
    pub fn from_i31(mut store: impl AsContextMut, val: I31) -> Rooted<AnyRef> {
        let inner = store.as_store_inner_mut();
        Rooted::from_abi_word(inner, val.to_abi_word(), false, false)
    }

    pub fn convert_extern(
        mut store: impl AsContextMut,
        extern_ref: Rooted<ExternRef>,
    ) -> Result<Rooted<AnyRef>> {
        let inner = store.as_store_inner_mut();
        let word = extern_ref.read_abi_word(inner)?;
        if word == 0 {
            return Err(Error::msg(
                "null externref cannot be converted to non-null anyref",
            ));
        }
        if (word & 0xffff_ffff_0000_0000) == GC_EXT_I31_TAG_HI {
            return Ok(Rooted::from_abi_word(
                inner,
                word & 0xffff_ffff,
                false,
                false,
            ));
        }
        if inner.gc.is_in_gc_arena(word) {
            return Ok(Rooted::from_abi_word(inner, word, false, false));
        }
        // Box host externref into a 16-byte `InternalExternBox` on the GC heap!
        let box_ptr = unsafe { gc_bump_alloc(inner, 16) }.map_err(Error::from)?;
        // Re-read `extern_ref` in case `gc_bump_alloc` collected (host externref word doesn't move,
        // and its slot stays marked live because `extern_ref` is rooted in `host_roots`).
        let word = extern_ref.read_abi_word(inner)?;
        unsafe {
            *(box_ptr as *mut u64) = u64::from(GC_HDR_KIND_INTERNAL_EXTERN);
            *((box_ptr + 8) as *mut u64) = word;
        }
        Ok(Rooted::from_abi_word(inner, box_ptr, false, false))
    }
}

impl ExternRef {
    pub fn new<T: Any + Send + Sync + 'static>(
        mut store: impl AsContextMut,
        data: T,
    ) -> Result<Rooted<ExternRef>> {
        let inner = store.as_store_inner_mut();
        let word = inner.gc.alloc_extern_data(Box::new(data));
        Ok(Rooted::from_abi_word(inner, word, true, false))
    }

    pub fn convert_any(
        mut store: impl AsContextMut,
        any_ref: Rooted<AnyRef>,
    ) -> Result<Rooted<ExternRef>> {
        let inner = store.as_store_inner_mut();
        let word = any_ref.read_abi_word(inner)?;
        let ext_word = if word == 0 {
            0
        } else if (word & 1) != 0 {
            GC_EXT_I31_TAG_HI | (word & 0xffff_ffff)
        } else {
            let hdr = unsafe { *(word as *const u64) };
            if (hdr as u32 & 6) == GC_HDR_KIND_INTERNAL_EXTERN {
                unsafe { *((word + 8) as *const u64) }
            } else {
                word
            }
        };
        Ok(Rooted::from_abi_word(inner, ext_word, true, false))
    }
}

impl Rooted<ExternRef> {
    /// Returns a reference to the host payload stored inside this `ExternRef`.
    pub fn data<'a, T: 'static>(
        &self,
        store: impl Into<crate::store::StoreContext<'a, T>>,
    ) -> Result<Option<&'a (dyn Any + Send + Sync)>> {
        let ctx: crate::store::StoreContext<'a, T> = store.into();
        let word = self.read_abi_word(ctx.inner)?;
        Ok(ctx.inner.gc.get_extern_data(word))
    }
}
