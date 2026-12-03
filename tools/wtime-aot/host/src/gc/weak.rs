//! Weak references and ephemeron table access.

use super::{
    AnyRef, EphemeronEntry, GcEphemeron, GcEphemeronUpdate, GcRefType, RawGcEphemerons, Rooted,
    RootedRef, WeakAnyRef, WeakRefEntry,
};

use crate::error::{Error, Result};
use crate::store::{AsContext, AsContextMut};

use wtime_aot::x64::module::GC_HDR_KIND_ARRAY;

impl WeakAnyRef {
    pub fn new<O: GcRefType, T: GcRefType>(
        mut store: impl AsContextMut,
        owner: &impl RootedRef<O>,
        target: &impl RootedRef<T>,
    ) -> Result<Self> {
        let inner = store.as_store_inner_mut();
        let (sid_o, idx_o, gen_o) = owner.root_handle();
        let (sid_t, idx_t, gen_t) = target.root_handle();
        if sid_o != inner.id || sid_t != inner.id {
            return Err(Error::msg(
                "WeakAnyRef::new operand belongs to another Store",
            ));
        }
        let owner_w = inner.gc.read_host_root(idx_o, gen_o)?;
        let target_w = inner.gc.read_host_root(idx_t, gen_t)?;
        if !inner.gc.is_valid_active_heap_ptr(owner_w, &inner.state)
            || !inner.gc.is_valid_active_heap_ptr(target_w, &inner.state)
        {
            return Err(Error::msg(
                "WeakAnyRef requires non-null, non-i31 GC heap objects",
            ));
        }
        if inner.gc.word_is_young(owner_w) || inner.gc.word_is_young(target_w) {
            inner.gc.weak_refs_may_have_young = true;
        }
        let (slot_idx, generation) = if let Some(idx) = inner.gc.weak_refs_free.pop() {
            let e = &mut inner.gc.weak_refs[idx as usize];
            e.generation = e.generation.wrapping_add(1).max(1);
            e.owner = owner_w;
            e.target = target_w;
            e.live = true;
            (idx, e.generation)
        } else {
            let idx = inner.gc.weak_refs.len() as u32;
            inner.gc.weak_refs.push(WeakRefEntry {
                owner: owner_w,
                target: target_w,
                generation: 1,
                live: true,
            });
            (idx, 1)
        };
        Ok(Self {
            store_id: inner.id,
            slot_idx,
            generation,
        })
    }

    pub fn upgrade(&self, mut store: impl AsContextMut) -> Result<Option<Rooted<AnyRef>>> {
        let inner = store.as_store_inner_mut();
        if inner.id != self.store_id {
            return Err(Error::msg("WeakAnyRef belongs to another Store"));
        }
        let Some(e) = inner.gc.weak_refs.get(self.slot_idx as usize) else {
            return Ok(None);
        };
        if !e.live || e.generation != self.generation {
            return Ok(None);
        }
        let target = e.target;
        inner.gc.record_satb_old_val(target);
        Ok(Some(Rooted::from_abi_word(inner, target, false, false)))
    }

    /// Returns the store-relative `(slot_idx, generation)` handle parts for snapshot serialization.
    pub fn to_raw_parts(self) -> (u32, u32) {
        (self.slot_idx, self.generation)
    }

    pub fn remove(&self, mut store: impl AsContextMut) -> Result<()> {
        let inner = store.as_store_inner_mut();
        if inner.id != self.store_id {
            return Err(Error::msg("WeakAnyRef belongs to another Store"));
        }
        if let Some(e) = inner.gc.weak_refs.get_mut(self.slot_idx as usize)
            && e.live
            && e.generation == self.generation
        {
            e.live = false;
            e.owner = 0;
            e.target = 0;
            inner.gc.weak_refs_free.push(self.slot_idx);
        }
        Ok(())
    }
}

impl RawGcEphemerons<'_> {
    pub fn is_live(&self, entry: GcEphemeron) -> Result<bool> {
        if entry.store_id != self.store_id {
            return Err(Error::msg("GcEphemeron belongs to another Store"));
        }
        Ok(self
            .gc
            .ephemerons
            .get(entry.slot_idx as usize)
            .is_some_and(|e| e.live && e.generation == entry.generation))
    }

    pub fn value_if_matches_raw(
        &self,
        entry: GcEphemeron,
        owner: u32,
        key: u32,
    ) -> Result<Option<u32>> {
        if entry.store_id != self.store_id {
            return Err(Error::msg("GcEphemeron belongs to another Store"));
        }
        let owner_w = self.gc.raw_u32_to_abi_word(owner);
        let key_w = self.gc.raw_u32_to_abi_word(key);
        let Some(e) = self.gc.ephemerons.get(entry.slot_idx as usize) else {
            return Ok(None);
        };
        if !e.live || e.generation != entry.generation || e.owner != owner_w || e.key != key_w {
            return Ok(None);
        }
        Ok(Some(self.gc.abi_word_to_raw_u32(e.value)))
    }

    /// # Safety
    /// `owner`, `key`, and `value` must be valid raw handles from the current non-collecting Store state.
    pub unsafe fn set_value_if_matches_raw(
        &mut self,
        entry: GcEphemeron,
        owner: u32,
        key: u32,
        value: u32,
    ) -> Result<GcEphemeronUpdate> {
        if entry.store_id != self.store_id {
            return Err(Error::msg("GcEphemeron belongs to another Store"));
        }
        let owner_w = self.gc.raw_u32_to_abi_word(owner);
        let key_w = self.gc.raw_u32_to_abi_word(key);
        let val_w = self.gc.raw_u32_to_abi_word(value);
        let val_ok =
            val_w == 0 || (val_w & 1) != 0 || self.gc.is_valid_active_heap_ptr(val_w, self.state);
        let Some(e) = self.gc.ephemerons.get_mut(entry.slot_idx as usize) else {
            return Ok(GcEphemeronUpdate::Retired);
        };
        if !e.live || e.generation != entry.generation {
            return Ok(GcEphemeronUpdate::Retired);
        }
        if e.owner != owner_w || e.key != key_w {
            return Ok(GcEphemeronUpdate::Mismatch);
        }
        if !val_ok {
            return Err(Error::msg("invalid raw ephemeron value"));
        }
        e.value = val_w;
        if self.gc.word_is_young(val_w) {
            self.gc.ephemerons_may_have_young = true;
        }
        Ok(GcEphemeronUpdate::Updated)
    }

    /// # Safety
    /// `owner`, `key`, and `value` must be valid raw handles from the current non-collecting Store state.
    pub unsafe fn insert_raw(&mut self, owner: u32, key: u32, value: u32) -> Result<GcEphemeron> {
        let owner_w = self.gc.raw_u32_to_abi_word(owner);
        let key_w = self.gc.raw_u32_to_abi_word(key);
        let val_w = self.gc.raw_u32_to_abi_word(value);
        if !self.gc.is_valid_active_heap_ptr(owner_w, self.state)
            || !self.gc.is_valid_active_heap_ptr(key_w, self.state)
        {
            return Err(Error::msg(
                "GcEphemeron owner and key must be non-null, non-i31 GC heap objects",
            ));
        }
        if val_w != 0 && (val_w & 1) == 0 && !self.gc.is_valid_active_heap_ptr(val_w, self.state) {
            return Err(Error::msg("invalid raw ephemeron value"));
        }
        if self.gc.word_is_young(owner_w)
            || self.gc.word_is_young(key_w)
            || self.gc.word_is_young(val_w)
        {
            self.gc.ephemerons_may_have_young = true;
        }
        let (slot_idx, generation) = if let Some(idx) = self.gc.ephemerons_free.pop() {
            let e = &mut self.gc.ephemerons[idx as usize];
            e.generation = e.generation.wrapping_add(1).max(1);
            e.owner = owner_w;
            e.key = key_w;
            e.value = val_w;
            e.live = true;
            e.activated = false;
            (idx, e.generation)
        } else {
            let idx = self.gc.ephemerons.len() as u32;
            self.gc.ephemerons.push(EphemeronEntry {
                owner: owner_w,
                key: key_w,
                value: val_w,
                generation: 1,
                live: true,
                activated: false,
            });
            (idx, 1)
        };
        Ok(GcEphemeron {
            store_id: self.store_id,
            slot_idx,
            generation,
        })
    }
}

impl GcEphemeron {
    pub fn new<O: GcRefType, K: GcRefType, V: GcRefType>(
        mut store: impl AsContextMut,
        owner: &impl RootedRef<O>,
        key: &impl RootedRef<K>,
        value: Option<&impl RootedRef<V>>,
    ) -> Result<Self> {
        let inner = store.as_store_inner_mut();
        let (sid_o, idx_o, gen_o) = owner.root_handle();
        let (sid_k, idx_k, gen_k) = key.root_handle();
        if sid_o != inner.id || sid_k != inner.id {
            return Err(Error::msg(
                "GcEphemeron::new operand belongs to another Store",
            ));
        }
        let owner_w = inner.gc.read_host_root(idx_o, gen_o)?;
        let key_w = inner.gc.read_host_root(idx_k, gen_k)?;
        let val_w = match value {
            Some(v) => {
                let (sid_v, idx_v, gen_v) = v.root_handle();
                if sid_v != inner.id {
                    return Err(Error::msg(
                        "GcEphemeron::new value belongs to another Store",
                    ));
                }
                inner.gc.read_host_root(idx_v, gen_v)?
            }
            None => 0,
        };
        let owner_raw = inner.gc.abi_word_to_raw_u32(owner_w);
        let key_raw = inner.gc.abi_word_to_raw_u32(key_w);
        let val_raw = inner.gc.abi_word_to_raw_u32(val_w);
        unsafe { Self::new_raw(store, owner_raw, key_raw, val_raw) }
    }

    /// # Safety
    /// Raw handles must belong to this Store's current non-collecting state.
    pub unsafe fn new_raw(
        mut store: impl AsContextMut,
        owner: u32,
        key: u32,
        value: u32,
    ) -> Result<Self> {
        let inner = store.as_store_inner_mut();
        let mut raw = RawGcEphemerons {
            store_id: inner.id,
            gc: &mut inner.gc,
            state: &inner.state,
        };
        unsafe { raw.insert_raw(owner, key, value) }
    }

    /// Registers a WeakMap backing reference array `(array (mut (ref null eq)))` of `(key, value)` pairs.
    ///
    /// # Safety
    /// `array_raw` must be a valid non-null GC array reference in the current Store state.
    pub unsafe fn register_table_raw(mut store: impl AsContextMut, array_raw: u32) -> Result<()> {
        let inner = store.as_store_inner_mut();
        let ptr = inner.gc.raw_u32_to_abi_word(array_raw);
        if !inner.gc.is_valid_active_heap_ptr(ptr, &inner.state) {
            return Err(Error::msg(
                "register_table_raw requires a non-null GC array",
            ));
        }
        let hdr = unsafe { *(ptr as *const u64) };
        if (hdr as u32 & 6) != GC_HDR_KIND_ARRAY {
            return Err(Error::msg("register_table_raw target is not a GC array"));
        }
        if ptr < inner.gc.nursery_base() {
            if inner.gc.old_weak_table_set.insert(ptr) {
                inner.gc.old_weak_tables.push(ptr);
            }
            if inner.gc.mark_phase_active {
                let old_base = inner.gc.old_base(inner.gc.inc_mark_old_is_b);
                if ptr >= old_base && ptr < inner.gc.old_alloc_ptr {
                    let bit = ((ptr - old_base) >> 3) as usize;
                    if let Some(&word) = inner.gc.old_mark_bits.get(bit >> 6)
                        && (word & (1u64 << (bit & 63))) != 0
                        && inner.gc.inc_live_weak_table_set.insert(ptr)
                    {
                        inner.gc.inc_live_weak_tables.push(ptr);
                    }
                }
            }
        } else {
            inner.gc.young_weak_tables.insert(ptr);
        }
        Ok(())
    }

    /// Grants simultaneous mutable access to `Store` user data `T` and `RawGcEphemerons` without collecting.
    pub fn with_raw_access<T, R>(
        mut store: impl AsContextMut<Data = T>,
        f: impl FnOnce(&mut T, &mut RawGcEphemerons<'_>) -> Result<R>,
    ) -> Result<R> {
        let mut ctx = store.as_context_mut();
        let (data, inner) = ctx.split_data_and_inner_mut();
        let mut raw = RawGcEphemerons {
            store_id: inner.id,
            gc: &mut inner.gc,
            state: &inner.state,
        };
        f(data, &mut raw)
    }

    pub fn is_live(&self, store: impl AsContext) -> Result<bool> {
        let inner = store.as_store_inner();
        if inner.id != self.store_id {
            return Err(Error::msg("GcEphemeron belongs to another Store"));
        }
        Ok(inner
            .gc
            .ephemerons
            .get(self.slot_idx as usize)
            .is_some_and(|e| e.live && e.generation == self.generation))
    }

    pub fn matches_key<K: GcRefType>(
        &self,
        store: impl AsContext,
        key: &impl RootedRef<K>,
    ) -> Result<bool> {
        let inner = store.as_store_inner();
        if inner.id != self.store_id {
            return Err(Error::msg("GcEphemeron belongs to another Store"));
        }
        let (sid, idx, gen_id) = key.root_handle();
        if sid != inner.id {
            return Err(Error::msg(
                "GcEphemeron::matches_key key belongs to another Store",
            ));
        }
        let key_w = inner.gc.read_host_root(idx, gen_id)?;
        Ok(inner
            .gc
            .ephemerons
            .get(self.slot_idx as usize)
            .is_some_and(|e| e.live && e.generation == self.generation && e.key == key_w))
    }

    pub fn matches_raw(&self, store: impl AsContext, owner: u32, key: u32) -> Result<bool> {
        let inner = store.as_store_inner();
        if inner.id != self.store_id {
            return Err(Error::msg("GcEphemeron belongs to another Store"));
        }
        let owner_w = inner.gc.raw_u32_to_abi_word(owner);
        let key_w = inner.gc.raw_u32_to_abi_word(key);
        Ok(inner
            .gc
            .ephemerons
            .get(self.slot_idx as usize)
            .is_some_and(|e| {
                e.live && e.generation == self.generation && e.owner == owner_w && e.key == key_w
            }))
    }

    pub fn value(&self, mut store: impl AsContextMut) -> Result<Option<Rooted<AnyRef>>> {
        let inner = store.as_store_inner_mut();
        if inner.id != self.store_id {
            return Err(Error::msg("GcEphemeron belongs to another Store"));
        }
        let Some(e) = inner.gc.ephemerons.get(self.slot_idx as usize) else {
            return Ok(None);
        };
        if !e.live || e.generation != self.generation || e.value == 0 {
            return Ok(None);
        }
        let v = e.value;
        inner.gc.record_satb_old_val(v);
        Ok(Some(Rooted::from_abi_word(inner, v, false, false)))
    }

    pub fn value_raw(&self, mut store: impl AsContextMut) -> Result<u32> {
        let inner = store.as_store_inner_mut();
        if inner.id != self.store_id {
            return Err(Error::msg("GcEphemeron belongs to another Store"));
        }
        let Some(e) = inner.gc.ephemerons.get(self.slot_idx as usize) else {
            return Ok(0);
        };
        if !e.live || e.generation != self.generation || e.value == 0 {
            return Ok(0);
        }
        let v = e.value;
        inner.gc.record_satb_old_val(v);
        Ok(inner.gc.abi_word_to_raw_u32(v))
    }

    pub fn set_value<V: GcRefType>(
        &self,
        mut store: impl AsContextMut,
        value: Option<&impl RootedRef<V>>,
    ) -> Result<()> {
        let inner = store.as_store_inner_mut();
        if inner.id != self.store_id {
            return Err(Error::msg("GcEphemeron belongs to another Store"));
        }
        let val_w = match value {
            Some(v) => {
                let (sid, idx, gen_id) = v.root_handle();
                if sid != inner.id {
                    return Err(Error::msg(
                        "GcEphemeron::set_value belongs to another Store",
                    ));
                }
                inner.gc.read_host_root(idx, gen_id)?
            }
            None => 0,
        };
        let Some(e) = inner.gc.ephemerons.get_mut(self.slot_idx as usize) else {
            return Err(Error::msg("GcEphemeron is retired"));
        };
        if !e.live || e.generation != self.generation {
            return Err(Error::msg("GcEphemeron is retired"));
        }
        e.value = val_w;
        if inner.gc.word_is_young(val_w) {
            inner.gc.ephemerons_may_have_young = true;
        }
        Ok(())
    }

    /// # Safety
    /// `value` must be a valid raw GC handle (or `0`) in the current non-collecting Store state.
    pub unsafe fn set_value_raw(&self, mut store: impl AsContextMut, value: u32) -> Result<()> {
        let inner = store.as_store_inner_mut();
        if inner.id != self.store_id {
            return Err(Error::msg("GcEphemeron belongs to another Store"));
        }
        let val_w = inner.gc.raw_u32_to_abi_word(value);
        if val_w != 0 && (val_w & 1) == 0 && !inner.gc.is_valid_active_heap_ptr(val_w, &inner.state)
        {
            return Err(Error::msg("invalid raw ephemeron value"));
        }
        let Some(e) = inner.gc.ephemerons.get_mut(self.slot_idx as usize) else {
            return Err(Error::msg("GcEphemeron is retired"));
        };
        if !e.live || e.generation != self.generation {
            return Err(Error::msg("GcEphemeron is retired"));
        }
        e.value = val_w;
        if inner.gc.word_is_young(val_w) {
            inner.gc.ephemerons_may_have_young = true;
        }
        Ok(())
    }

    /// Returns the store-relative `(slot_idx, generation)` handle parts for snapshot serialization.
    pub fn to_raw_parts(self) -> (u32, u32) {
        (self.slot_idx, self.generation)
    }

    pub fn remove(&self, mut store: impl AsContextMut) -> Result<()> {
        let inner = store.as_store_inner_mut();
        if inner.id != self.store_id {
            return Err(Error::msg("GcEphemeron belongs to another Store"));
        }
        if let Some(e) = inner.gc.ephemerons.get_mut(self.slot_idx as usize)
            && e.live
            && e.generation == self.generation
        {
            e.live = false;
            e.owner = 0;
            e.key = 0;
            e.value = 0;
            inner.gc.ephemerons_free.push(self.slot_idx);
        }
        Ok(())
    }
}
