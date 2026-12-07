//! Struct, array, and exception allocation and access.

use super::values::{init_gc_storage, read_gc_storage, write_gc_storage};
use super::{
    AnyRef, ArrayRef, ArrayRefPre, EqRef, ExnRef, ExnRefPre, Rooted, StoreExnBox, StructRef,
    StructRefPre, Val, gc_alloc_object, gc_bump_alloc, page_extent,
};

use crate::error::{Error, GcHeapOutOfMemory, Result, Trap};
use crate::store::{AsContext, AsContextMut};
use crate::types::{ArrayType, CanonComposite, ExnType, StructType, ValType};

use std::marker::PhantomData;
use std::sync::Arc;

use wtime_aot::x64::module::{GC_HDR_KIND_ARRAY, GC_HDR_KIND_STRUCT, GcStorageKind};

impl Rooted<StructRef> {
    pub fn to_anyref(self) -> Rooted<AnyRef> {
        Rooted {
            store_id: self.store_id,
            slot_idx: self.slot_idx,
            generation: self.generation,
            _marker: PhantomData,
        }
    }

    pub fn to_eqref(self) -> Rooted<EqRef> {
        Rooted {
            store_id: self.store_id,
            slot_idx: self.slot_idx,
            generation: self.generation,
            _marker: PhantomData,
        }
    }

    pub fn ty(&self, store: impl AsContext) -> Result<StructType> {
        let inner = store.as_store_inner();
        let word = self.read_abi_word(inner)?;
        if word == 0 || (word & 1) != 0 {
            return Err(Error::msg("StructRef is null or i31"));
        }
        let hdr = unsafe { *(word as *const u64) };
        if (hdr as u32 & 6) != GC_HDR_KIND_STRUCT {
            return Err(Error::msg("GC object is not a struct"));
        }
        let cid = (hdr as u32) >> 3;
        Ok(StructType::from_canon(Arc::clone(&inner.engine.inner), cid))
    }

    pub fn matches_ty(&self, store: impl AsContext, expected: &StructType) -> Result<bool> {
        Ok(self.ty(store)?.matches(expected))
    }

    pub fn field(&self, mut store: impl AsContextMut, index: usize) -> Result<Val> {
        let inner = store.as_store_inner_mut();
        let word = self.read_abi_word(inner)?;
        if word == 0 || (word & 1) != 0 {
            return Err(Error::msg("StructRef is null or i31"));
        }
        let hdr = unsafe { *(word as *const u64) };
        let cid = (hdr as u32) >> 3;
        let (offset, storage, ty) = {
            let CanonComposite::Struct { fields, .. } = &inner.ensure_type_info(cid).composite
            else {
                return Err(Error::msg("GC object is not a struct"));
            };
            let f = fields
                .get(index)
                .ok_or_else(|| Error::msg("struct field index out of bounds"))?;
            (f.offset, f.storage, f.wasm_storage)
        };
        unsafe { read_gc_storage(inner, (word + u64::from(offset)) as *const u8, storage, ty) }
    }

    pub fn set_field(&self, mut store: impl AsContextMut, index: usize, val: Val) -> Result<()> {
        let inner = store.as_store_inner_mut();
        let word = self.read_abi_word(inner)?;
        if word == 0 || (word & 1) != 0 {
            return Err(Error::msg("StructRef is null or i31"));
        }
        let hdr = unsafe { *(word as *const u64) };
        let cid = (hdr as u32) >> 3;
        let (offset, storage, mutable, ty) = {
            let CanonComposite::Struct { fields, .. } = &inner.ensure_type_info(cid).composite
            else {
                return Err(Error::msg("GC object is not a struct"));
            };
            let f = fields
                .get(index)
                .ok_or_else(|| Error::msg("struct field index out of bounds"))?;
            (f.offset, f.storage, f.mutable, f.wasm_storage)
        };
        if !mutable {
            return Err(Error::msg("cannot mutate immutable struct field"));
        }
        let encoded = val.encode(inner, ty.unpacked())?;
        unsafe {
            write_gc_storage(
                inner,
                word,
                (word + u64::from(offset)) as *mut u8,
                storage,
                encoded,
            )
        };
        Ok(())
    }
}

impl Rooted<ArrayRef> {
    pub fn to_anyref(self) -> Rooted<AnyRef> {
        Rooted {
            store_id: self.store_id,
            slot_idx: self.slot_idx,
            generation: self.generation,
            _marker: PhantomData,
        }
    }

    pub fn to_eqref(self) -> Rooted<EqRef> {
        Rooted {
            store_id: self.store_id,
            slot_idx: self.slot_idx,
            generation: self.generation,
            _marker: PhantomData,
        }
    }

    pub fn ty(&self, store: impl AsContext) -> Result<ArrayType> {
        let inner = store.as_store_inner();
        let word = self.read_abi_word(inner)?;
        let hdr = unsafe { *(word as *const u64) };
        if (hdr as u32 & 6) != GC_HDR_KIND_ARRAY {
            return Err(Error::msg("GC object is not an array"));
        }
        let cid = (hdr as u32) >> 3;
        Ok(ArrayType::from_canon(Arc::clone(&inner.engine.inner), cid))
    }

    pub fn matches_ty(&self, store: impl AsContext, expected: &ArrayType) -> Result<bool> {
        Ok(self.ty(store)?.matches(expected))
    }

    pub fn elems(&self, mut store: impl AsContextMut) -> Result<std::vec::IntoIter<Val>> {
        let inner = store.as_store_inner_mut();
        let word = self.read_abi_word(inner)?;
        let len = unsafe { *((word + 4) as *const u32) };
        let hdr = unsafe { *(word as *const u64) };
        let cid = (hdr as u32) >> 3;
        let CanonComposite::Array {
            elem, wasm_storage, ..
        } = &inner.ensure_type_info(cid).composite
        else {
            return Err(Error::msg("GC object is not an array"));
        };
        let (elem, ty) = (*elem, *wasm_storage);
        let elem_sz = u64::from(elem.store_byte_size());
        let mut out = Vec::with_capacity(len as usize);
        for i in 0..len {
            let off = 8u64 + u64::from(i) * elem_sz;
            out.push(unsafe { read_gc_storage(inner, (word + off) as *const u8, elem, ty)? });
        }
        Ok(out.into_iter())
    }

    pub fn len(&self, store: impl AsContext) -> Result<u32> {
        let inner = store.as_store_inner();
        let word = self.read_abi_word(inner)?;
        Ok(unsafe { *((word + 4) as *const u32) })
    }

    pub fn is_empty(&self, store: impl AsContext) -> Result<bool> {
        Ok(self.len(store)? == 0)
    }

    pub fn get(&self, mut store: impl AsContextMut, index: u32) -> Result<Val> {
        let inner = store.as_store_inner_mut();
        let word = self.read_abi_word(inner)?;
        let len = unsafe { *((word + 4) as *const u32) };
        if index >= len {
            return Err(Trap::ArrayOutOfBounds.into());
        }
        let hdr = unsafe { *(word as *const u64) };
        let cid = (hdr as u32) >> 3;
        let CanonComposite::Array {
            elem, wasm_storage, ..
        } = &inner.ensure_type_info(cid).composite
        else {
            return Err(Error::msg("GC object is not an array"));
        };
        let (elem, ty) = (*elem, *wasm_storage);
        let off = 8u64 + u64::from(index) * u64::from(elem.store_byte_size());
        unsafe { read_gc_storage(inner, (word + off) as *const u8, elem, ty) }
    }

    pub fn set(&self, mut store: impl AsContextMut, index: u32, val: Val) -> Result<()> {
        let inner = store.as_store_inner_mut();
        let word = self.read_abi_word(inner)?;
        let len = unsafe { *((word + 4) as *const u32) };
        if index >= len {
            return Err(Trap::ArrayOutOfBounds.into());
        }
        let hdr = unsafe { *(word as *const u64) };
        let cid = (hdr as u32) >> 3;
        let CanonComposite::Array {
            elem,
            mutable,
            wasm_storage,
        } = &inner.ensure_type_info(cid).composite
        else {
            return Err(Error::msg("GC object is not an array"));
        };
        let (elem, mutable, ty) = (*elem, *mutable, *wasm_storage);
        if !mutable {
            return Err(Error::msg("cannot mutate immutable array element"));
        }
        let off = 8u64 + u64::from(index) * u64::from(elem.store_byte_size());
        let encoded = val.encode(inner, ty.unpacked())?;
        unsafe { write_gc_storage(inner, word, (word + off) as *mut u8, elem, encoded) };
        Ok(())
    }

    /// Bulk-copies `[start..start + dst.len()]` of an `i8`-packed GC array into `dst`.
    pub fn copy_i8_range_to_slice(
        &self,
        mut store: impl AsContextMut,
        start: u32,
        dst: &mut [u8],
    ) -> Result<()> {
        let inner = store.as_store_inner_mut();
        let word = self.read_abi_word(inner)?;
        let hdr = unsafe { *(word as *const u64) };
        let cid = (hdr as u32) >> 3;
        let is_i8 = matches!(
            &inner.ensure_type_info(cid).composite,
            CanonComposite::Array {
                elem: GcStorageKind::I8,
                ..
            }
        );
        if !is_i8 {
            return Err(Error::msg("copy_i8_range_to_slice requires an i8 array"));
        }
        let len = unsafe { *((word + 4) as *const u32) } as usize;
        let start = start as usize;
        let end = start
            .checked_add(dst.len())
            .filter(|&e| e <= len)
            .ok_or(Trap::ArrayOutOfBounds)?;
        let _ = end;
        if !dst.is_empty() {
            unsafe {
                std::ptr::copy_nonoverlapping(
                    (word + 8 + start as u64) as *const u8,
                    dst.as_mut_ptr(),
                    dst.len(),
                );
            }
        }
        Ok(())
    }

    /// Bulk-copies all bytes of an `i8`-packed GC array directly into `dst` (zero per-element overhead!).
    pub fn copy_to_i8_slice(&self, mut store: impl AsContextMut, dst: &mut [u8]) -> Result<()> {
        let inner = store.as_store_inner_mut();
        let word = self.read_abi_word(inner)?;
        let hdr = unsafe { *(word as *const u64) };
        let cid = (hdr as u32) >> 3;
        let is_i8 = matches!(
            &inner.ensure_type_info(cid).composite,
            CanonComposite::Array {
                elem: GcStorageKind::I8,
                ..
            }
        );
        if !is_i8 {
            return Err(Error::msg("copy_to_i8_slice requires an i8 array"));
        }
        let len = unsafe { *((word + 4) as *const u32) } as usize;
        if dst.len() != len {
            return Err(Trap::ArrayOutOfBounds.into());
        }
        if len > 0 {
            unsafe {
                std::ptr::copy_nonoverlapping((word + 8) as *const u8, dst.as_mut_ptr(), len);
            }
        }
        Ok(())
    }

    /// Reads the packed code units of an `i16` array without copying.
    ///
    /// The temporary slice is valid only inside `read`. An exclusive Store
    /// borrow prevents guest execution, mutation, and moving collection.
    pub fn with_i16_slice<T>(
        &self,
        mut store: impl AsContextMut,
        read: impl FnOnce(&[u16]) -> T,
    ) -> Result<T> {
        let inner = store.as_store_inner_mut();
        let word = self.read_abi_word(inner)?;
        let hdr = unsafe { *(word as *const u64) };
        let cid = (hdr as u32) >> 3;
        let is_i16 = matches!(
            &inner.ensure_type_info(cid).composite,
            CanonComposite::Array {
                elem: GcStorageKind::I16,
                ..
            }
        );
        if !is_i16 {
            return Err(Error::msg("with_i16_slice requires an i16 array"));
        }
        let len = unsafe { *((word + 4) as *const u32) } as usize;
        if len > (isize::MAX as usize) / size_of::<u16>() {
            return Err(Error::msg("i16 array exceeds the maximum slice size"));
        }
        // SAFETY: The Store owns this checked, rooted i16 array. The aligned
        // eight-byte header is followed by `len` initialized packed elements.
        // The exclusive Store borrow stays alive until `read` returns and the
        // callback's output lifetime is independent of that of the slice.
        let units = unsafe { std::slice::from_raw_parts((word + 8) as *const u16, len) };
        Ok(read(units))
    }

    /// Bulk-copies all UTF-16 code units of an `i16`-packed GC array directly into `dst`.
    pub fn copy_to_i16_slice(&self, store: impl AsContextMut, dst: &mut [u16]) -> Result<()> {
        self.with_i16_slice(store, |units| {
            if dst.len() != units.len() {
                return Err(Trap::ArrayOutOfBounds.into());
            }
            dst.copy_from_slice(units);
            Ok(())
        })?
    }
}

impl StructRefPre {
    pub fn new(_store: impl AsContext, ty: StructType) -> Self {
        let (fields, total_bytes, descriptor_cid) = {
            let registry = ty.engine.types.read().unwrap_or_else(|e| e.into_inner());
            let CanonComposite::Struct {
                fields,
                total_bytes,
                descriptor_cid,
                ..
            } = &registry.infos[ty.canon_id as usize].composite
            else {
                unreachable!("StructType refers to a canonical struct");
            };
            (
                fields
                    .iter()
                    .map(|field| (field.offset, field.storage, field.wasm_storage))
                    .collect(),
                *total_bytes,
                *descriptor_cid,
            )
        };
        Self {
            ty,
            fields,
            total_bytes,
            descriptor_cid,
        }
    }
}

impl StructRef {
    pub fn new(
        mut store: impl AsContextMut,
        pre: &StructRefPre,
        fields: &[Val],
    ) -> Result<Rooted<StructRef>> {
        let inner = store.as_store_inner_mut();
        if inner.engine.inner.id != pre.ty.engine.id {
            return Err(Error::msg("StructRefPre belongs to another Engine"));
        }
        if pre.descriptor_cid.is_some() {
            return Err(Error::msg(
                "StructRef::new cannot construct a described struct without a custom descriptor",
            ));
        }
        if fields.len() != pre.fields.len() {
            return Err(Error::msg("StructRef::new field count mismatch"));
        }
        let cid = pre.ty.canon_id;
        // A prevalidated layout may come from another Store on this Engine.
        inner.ensure_type_info(cid);
        for (&(_, _, ty), val) in pre.fields.iter().zip(fields) {
            val.encode(inner, ty.unpacked())?;
        }
        let ptr =
            unsafe { gc_bump_alloc(inner, u64::from(pre.total_bytes)) }.map_err(Error::from)?;
        let hdr = u64::from((cid << 3) | GC_HDR_KIND_STRUCT);
        unsafe {
            std::ptr::write_bytes(ptr as *mut u8, 0, pre.total_bytes as usize);
            *(ptr as *mut u64) = hdr;
        }
        // Values are already rooted. Read the fields after allocation so a
        // collection during allocation can move references safely.
        for (&(off, sk, ty), val) in pre.fields.iter().zip(fields) {
            let encoded = val.encode(inner, ty.unpacked())?;
            unsafe { init_gc_storage(inner, ptr, (ptr + u64::from(off)) as *mut u8, sk, encoded) };
        }
        Ok(Rooted::from_abi_word(inner, ptr, false, false))
    }
}

impl ArrayRefPre {
    pub fn new(_store: impl AsContext, ty: ArrayType) -> Self {
        Self { ty }
    }
}

impl ArrayRef {
    pub fn new(
        mut store: impl AsContextMut,
        pre: &ArrayRefPre,
        init: &Val,
        len: u32,
    ) -> Result<Rooted<ArrayRef>> {
        let inner = store.as_store_inner_mut();
        if pre.ty.engine.id != inner.engine.inner.id {
            return Err(Error::msg("ArrayRefPre belongs to another Engine"));
        }
        let cid = pre.ty.canon_id;
        let (elem, ty) = {
            let CanonComposite::Array {
                elem, wasm_storage, ..
            } = &inner.ensure_type_info(cid).composite
            else {
                return Err(Error::msg("ArrayRefPre is not an array type"));
            };
            (*elem, wasm_storage.unpacked())
        };
        let elem_sz = u64::from(elem.store_byte_size());
        let data_bytes = u64::from(len)
            .checked_mul(elem_sz)
            .ok_or_else(|| Error::from(GcHeapOutOfMemory::new((), u64::MAX)))?;
        let total_bytes = 8u64
            .checked_add(data_bytes)
            .and_then(|v| v.checked_add(7))
            .map(|v| v & !7)
            .ok_or_else(|| Error::from(GcHeapOutOfMemory::new((), u64::MAX)))?;

        let encoded = init.encode(inner, ty)?;
        let (ptr, dirty_end_addr) =
            unsafe { gc_alloc_object(inner, total_bytes) }.map_err(Error::from)?;
        let hdr_u32 = (cid << 3) | GC_HDR_KIND_ARRAY;
        unsafe {
            *(ptr as *mut u32) = hdr_u32;
            *((ptr + 4) as *mut u32) = len;
        }
        if len > 0 {
            // Fast path for zero-filled byte/scalar arrays.
            if encoded == [0, 0] {
                let data_start = ptr + 8;
                // Zero any bytes overlapping the current partial page OR this space's
                // warm-reuse dirty watermark (or full reused free-list block); pages strictly
                // beyond both are freshly committed / discarded anonymous memory guaranteed
                // OS-zeroed (avoiding faulting multi-GiB zero arrays while remaining sound
                // across warm reuse and free-list reuse).
                let first_page_end = page_extent(data_start as usize) as u64;
                let must_zero_end = first_page_end
                    .max(dirty_end_addr)
                    .min(data_start + data_bytes);
                let zero_len = must_zero_end.saturating_sub(data_start);
                if zero_len > 0 {
                    unsafe {
                        std::ptr::write_bytes(data_start as *mut u8, 0, zero_len as usize);
                    }
                }
            } else {
                let encoded = init.encode(inner, ty)?;
                for i in 0..len {
                    let off = 8u64 + u64::from(i) * elem_sz;
                    unsafe { init_gc_storage(inner, ptr, (ptr + off) as *mut u8, elem, encoded) };
                }
            }
        }
        Ok(Rooted::from_abi_word(inner, ptr, false, false))
    }

    /// Allocates a GC array initialized with the given slice of element values.
    pub fn new_fixed(
        mut store: impl AsContextMut,
        pre: &ArrayRefPre,
        elems: &[Val],
    ) -> Result<Rooted<ArrayRef>> {
        let len = u32::try_from(elems.len())
            .map_err(|_| Error::from(GcHeapOutOfMemory::new((), elems.len() as u64)))?;
        let inner = store.as_store_inner_mut();
        if pre.ty.engine.id != inner.engine.inner.id {
            return Err(Error::msg("ArrayRefPre belongs to another Engine"));
        }
        let cid = pre.ty.canon_id;
        let (elem, ty) = {
            let CanonComposite::Array {
                elem, wasm_storage, ..
            } = &inner.ensure_type_info(cid).composite
            else {
                return Err(Error::msg("ArrayRefPre is not an array type"));
            };
            (*elem, wasm_storage.unpacked())
        };
        let elem_sz = u64::from(elem.store_byte_size());
        let data_bytes = u64::from(len)
            .checked_mul(elem_sz)
            .ok_or_else(|| Error::from(GcHeapOutOfMemory::new((), u64::MAX)))?;
        let total_bytes = 8u64
            .checked_add(data_bytes)
            .and_then(|v| v.checked_add(7))
            .map(|v| v & !7)
            .ok_or_else(|| Error::from(GcHeapOutOfMemory::new((), u64::MAX)))?;

        for val in elems {
            val.encode(inner, ty)?;
        }
        let ptr = unsafe { gc_bump_alloc(inner, total_bytes) }.map_err(Error::from)?;
        let hdr_u32 = (cid << 3) | GC_HDR_KIND_ARRAY;
        unsafe {
            *(ptr as *mut u32) = hdr_u32;
            *((ptr + 4) as *mut u32) = len;
        }
        for (i, val) in elems.iter().enumerate() {
            let off = 8u64 + (i as u64) * elem_sz;
            let encoded = match val.encode(inner, ty) {
                Ok(v) => v,
                Err(err) => {
                    // Leave no uninitialized reference slots in a live heap object on error.
                    let rem_bytes = (data_bytes as usize).saturating_sub(i * (elem_sz as usize));
                    if rem_bytes > 0 {
                        unsafe { std::ptr::write_bytes((ptr + off) as *mut u8, 0, rem_bytes) };
                    }
                    return Err(err);
                }
            };
            unsafe { init_gc_storage(inner, ptr, (ptr + off) as *mut u8, elem, encoded) };
        }
        Ok(Rooted::from_abi_word(inner, ptr, false, false))
    }

    /// Allocates an `i8`-packed GC array initialized directly from `bytes` via bulk `memcpy`.
    pub fn new_from_i8_slice(
        store: impl AsContextMut,
        pre: &ArrayRefPre,
        bytes: &[u8],
    ) -> Result<Rooted<ArrayRef>> {
        let len = u32::try_from(bytes.len())
            .map_err(|_| Error::from(GcHeapOutOfMemory::new((), bytes.len() as u64)))?;
        Self::new_i8_slice_with_extent(store, pre, bytes, len)
    }

    /// Copies `bytes` into a fresh packed GC array, padding its length up to
    /// a multiple of eight with zeros. The caller retains the logical length.
    pub fn new_from_i8_slice_padded(
        store: impl AsContextMut,
        pre: &ArrayRefPre,
        bytes: &[u8],
    ) -> Result<Rooted<ArrayRef>> {
        let len = (bytes.len() as u64)
            .checked_add(7)
            .map(|len| len & !7)
            .and_then(|len| u32::try_from(len).ok())
            .ok_or_else(|| {
                Error::from(GcHeapOutOfMemory::new(
                    (),
                    (bytes.len() as u64).saturating_add(7),
                ))
            })?;
        Self::new_i8_slice_with_extent(store, pre, bytes, len)
    }

    fn new_i8_slice_with_extent(
        mut store: impl AsContextMut,
        pre: &ArrayRefPre,
        bytes: &[u8],
        len: u32,
    ) -> Result<Rooted<ArrayRef>> {
        let inner = store.as_store_inner_mut();
        if pre.ty.engine.id != inner.engine.inner.id {
            return Err(Error::msg("ArrayRefPre belongs to another Engine"));
        }
        let cid = pre.ty.canon_id;
        let is_i8 = matches!(
            &inner.ensure_type_info(cid).composite,
            CanonComposite::Array {
                elem: GcStorageKind::I8,
                ..
            }
        );
        if !is_i8 {
            return Err(Error::msg("new_from_i8_slice requires an i8 array type"));
        }
        let total_bytes = (8u64 + u64::from(len) + 7) & !7;
        let ptr = unsafe { gc_bump_alloc(inner, total_bytes) }.map_err(Error::from)?;
        let hdr_u32 = (cid << 3) | GC_HDR_KIND_ARRAY;
        unsafe {
            *(ptr as *mut u32) = hdr_u32;
            *((ptr + 4) as *mut u32) = len;
            if !bytes.is_empty() {
                std::ptr::copy_nonoverlapping(bytes.as_ptr(), (ptr + 8) as *mut u8, bytes.len());
            }
            let padding = len as usize - bytes.len();
            if padding != 0 {
                std::ptr::write_bytes((ptr + 8 + bytes.len() as u64) as *mut u8, 0, padding);
            }
        }
        Ok(Rooted::from_abi_word(inner, ptr, false, false))
    }

    /// Allocates an `i16`-packed GC array initialized directly from UTF-16 `units` via bulk `memcpy`.
    pub fn new_from_i16_slice(
        mut store: impl AsContextMut,
        pre: &ArrayRefPre,
        units: &[u16],
    ) -> Result<Rooted<ArrayRef>> {
        let len = u32::try_from(units.len())
            .map_err(|_| Error::from(GcHeapOutOfMemory::new((), units.len() as u64 * 2)))?;
        let inner = store.as_store_inner_mut();
        if pre.ty.engine.id != inner.engine.inner.id {
            return Err(Error::msg("ArrayRefPre belongs to another Engine"));
        }
        let cid = pre.ty.canon_id;
        let is_i16 = matches!(
            &inner.ensure_type_info(cid).composite,
            CanonComposite::Array {
                elem: GcStorageKind::I16,
                ..
            }
        );
        if !is_i16 {
            return Err(Error::msg("new_from_i16_slice requires an i16 array type"));
        }
        let data_bytes = u64::from(len) * 2;
        let total_bytes = (8u64 + data_bytes + 7) & !7;
        let ptr = unsafe { gc_bump_alloc(inner, total_bytes) }.map_err(Error::from)?;
        let hdr_u32 = (cid << 3) | GC_HDR_KIND_ARRAY;
        unsafe {
            *(ptr as *mut u32) = hdr_u32;
            *((ptr + 4) as *mut u32) = len;
            if !units.is_empty() {
                std::ptr::copy_nonoverlapping(
                    units.as_ptr().cast::<u8>(),
                    (ptr + 8) as *mut u8,
                    data_bytes as usize,
                );
            }
        }
        Ok(Rooted::from_abi_word(inner, ptr, false, false))
    }
}

impl ExnRefPre {
    pub fn new(_store: impl AsContext, ty: ExnType) -> Self {
        Self { ty }
    }
}

impl ExnRef {
    pub fn new(
        mut store: impl AsContextMut,
        pre: &ExnRefPre,
        tag: &crate::instance::Tag,
        fields: &[Val],
    ) -> Result<Rooted<ExnRef>> {
        let inner = store.as_store_inner_mut();
        if tag.store_id != inner.id {
            return Err(Error::msg("ExnRef::new tag belongs to another Store"));
        }
        let param_tys: Vec<ValType> = pre.ty.tag_type().params().collect();
        if fields.len() != param_tys.len() {
            return Err(Error::msg("ExnRef::new field count mismatch"));
        }
        let tag_info = inner
            .tags
            .get(tag.index)
            .ok_or_else(|| Error::msg("invalid tag handle"))?
            .clone();
        let encoded_fields = fields
            .iter()
            .zip(&tag_info.param_types)
            .map(|(val, ty)| val.encode(inner, ty.to_wasm()))
            .collect::<Result<Vec<_>>>()?;
        let rec_size = tag_info.rec_size.max(8) as usize;
        let layout = std::alloc::Layout::from_size_align(rec_size, 16)
            .map_err(|_| Error::msg("invalid exception layout"))?;
        let ptr = unsafe { std::alloc::alloc_zeroed(layout) };
        if ptr.is_null() {
            return Err(Error::msg("exception allocation failed"));
        }
        unsafe {
            *(ptr as *mut u32) = tag_info.global_tag_id;
        }
        let mut traced_fields = Vec::new();
        for (&(ty_code, foff, ref_kind), [lo, hi]) in tag_info.fields.iter().zip(encoded_fields) {
            if ref_kind == 1 || ref_kind == 2 {
                traced_fields.push((foff, ref_kind == 2));
            }
            let dst = unsafe { ptr.offset(foff as isize) };
            unsafe {
                match ty_code {
                    wtime_aot::x64::store_rt::TY_I32 | wtime_aot::x64::store_rt::TY_F32 => {
                        dst.cast::<u32>().write(lo as u32);
                    }
                    wtime_aot::x64::store_rt::TY_V128 => {
                        dst.cast::<u128>()
                            .write_unaligned(u128::from(lo) | (u128::from(hi) << 64));
                    }
                    _ => dst.cast::<u64>().write(lo),
                }
            }
        }
        let has_traced = !traced_fields.is_empty();
        let obj_idx = inner.gc.exn_objects.len();
        inner.gc.exn_by_ptr.insert(ptr as usize, obj_idx);
        inner.gc.exn_objects.push(StoreExnBox {
            ptr,
            layout,
            global_tag_id: tag_info.global_tag_id,
            traced_fields,
        });
        if has_traced {
            inner.gc.exn_objects_may_have_young = true;
        }
        Ok(Rooted::from_abi_word(inner, ptr as u64, false, true))
    }
}

impl Rooted<ExnRef> {
    pub fn tag(&self, store: impl AsContext) -> Result<crate::instance::Tag> {
        let inner = store.as_store_inner();
        let ptr = self.read_abi_word(inner)? as usize;
        let &obj_idx = inner
            .gc
            .exn_by_ptr
            .get(&ptr)
            .ok_or_else(|| Error::msg("unknown ExnRef pointer"))?;
        let gid = inner.gc.exn_objects[obj_idx].global_tag_id;
        let tag_idx = inner
            .tags
            .iter()
            .position(|t| t.global_tag_id == gid)
            .ok_or_else(|| Error::msg("ExnRef tag not found in Store"))?;
        Ok(crate::instance::Tag {
            store_id: inner.id,
            index: tag_idx,
        })
    }

    pub fn field(&self, mut store: impl AsContextMut, index: usize) -> Result<Val> {
        let inner = store.as_store_inner_mut();
        let ptr = self.read_abi_word(inner)? as *const u8;
        let &obj_idx = inner
            .gc
            .exn_by_ptr
            .get(&(ptr as usize))
            .ok_or_else(|| Error::msg("unknown ExnRef pointer"))?;
        let gid = inner.gc.exn_objects[obj_idx].global_tag_id;
        let tag_info = inner
            .tags
            .iter()
            .find(|t| t.global_tag_id == gid)
            .ok_or_else(|| Error::msg("ExnRef tag not found"))?
            .clone();
        let &(_, offset, _) = tag_info
            .fields
            .get(index)
            .ok_or_else(|| Error::msg("ExnRef field index out of bounds"))?;
        let vt = tag_info.param_types[index].to_wasm();
        let src = unsafe { ptr.offset(offset as isize) };
        let words = unsafe {
            match vt {
                wtime_types::ValType::I32 | wtime_types::ValType::F32 => {
                    [u64::from(src.cast::<u32>().read()), 0]
                }
                wtime_types::ValType::V128 => {
                    let v = src.cast::<u128>().read_unaligned();
                    [v as u64, (v >> 64) as u64]
                }
                _ => [src.cast::<u64>().read(), 0],
            }
        };
        Val::from_abi_words(inner, vt, &words)
    }
}
