//! Lock-free safe shared-memory backend.
//!
//! Ordinary and atomic accesses (`load`, `store`, `rmw`, `compare_exchange`,
//! `fence`, `read`, `read_into`, `write`, `len`) never acquire a mutex. Storage
//! is a two-level `OnceLock` page table of `AtomicU64` words whose pages never
//! move or reallocate once installed; `grow` serializes only against other
//! `grow` calls and publishes the new length with `Ordering::SeqCst` only after
//! every new page is initialized.
//!
//! Wait/notify queues use a per-memory `Mutex` paired with a `SeqCst`
//! `waiter_count` so uncontended `notify` is lock-free and `wait`/`notify`
//! remain free of lost wakeups. Waiters block holding neither the queue lock
//! nor the grow lock; a durable waiter state resolves timeout/notify races.
use std::{
    collections::BTreeMap,
    sync::{
        Arc, Condvar, Mutex, MutexGuard, OnceLock,
        atomic::{AtomicU64, AtomicUsize, Ordering, fence},
    },
    time::{Duration, Instant},
};
use wtime_types::{Error, ErrorKind, Result, TrapCode};

const PAGE_BYTES: usize = 65_536;
const PAGE_WORDS: usize = PAGE_BYTES / 8;
const PAGE_WORD_SHIFT: u32 = 13; // 1 << 13 == 8192 AtomicU64 words (64 KiB)
const PAGE_WORD_MASK: usize = PAGE_WORDS - 1;
const DIR_SHIFT: u32 = 12; // 4096 pages (256 MiB) per L2 directory chunk
const DIR_LEN: usize = 1 << DIR_SHIFT;
const DIR_MASK: usize = DIR_LEN - 1;
const MAX_TABLE_PAGES: usize = 1 << 26; // 4 TiB addressable in table

type LeafPage = Box<[AtomicU64]>;
type DirChunk = Box<[OnceLock<LeafPage>]>;

fn lock<T>(m: &Mutex<T>) -> Result<MutexGuard<'_, T>> {
    m.lock()
        .map_err(|_| Error::new(ErrorKind::Host, "shared memory lock poisoned"))
}

fn trap(message: &str) -> Error {
    Error::trap(
        if message.contains("unaligned") {
            TrapCode::UnalignedAtomic
        } else if message.contains("bounds") || message.contains("overflow") {
            TrapCode::MemoryOutOfBounds
        } else {
            TrapCode::Other
        },
        message,
    )
}

fn bounds(address: u64, width: usize, len: usize) -> Result<std::ops::Range<usize>> {
    let end = address
        .checked_add(width as u64)
        .ok_or_else(|| trap("memory address overflow"))?;
    if end > len as u64 {
        return Err(trap("out of bounds shared memory access"));
    }
    Ok(address as usize..end as usize)
}

fn alloc_atomic_page(words: usize) -> Result<LeafPage> {
    let mut vec = Vec::new();
    vec.try_reserve_exact(words)
        .map_err(|_| Error::new(ErrorKind::ResourceLimit, "shared memory allocation failed"))?;
    vec.resize_with(words, || AtomicU64::new(0));
    Ok(vec.into_boxed_slice())
}

fn alloc_dir_chunk(len: usize) -> Result<DirChunk> {
    let mut vec = Vec::new();
    vec.try_reserve_exact(len)
        .map_err(|_| Error::new(ErrorKind::ResourceLimit, "shared memory allocation failed"))?;
    vec.resize_with(len, OnceLock::new);
    Ok(vec.into_boxed_slice())
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum WaitState {
    Pending,
    Notified,
    TimedOut,
    Cancelled,
}

struct Waiter {
    state: Mutex<WaitState>,
    wake: Condvar,
}

struct Inner {
    len: AtomicUsize,
    maximum: usize,
    max_words: usize,
    table_pages: usize,
    dir: Box<[OnceLock<DirChunk>]>,
    grow_lock: Mutex<()>,
    waiter_count: AtomicUsize,
    waiters: Mutex<BTreeMap<u64, Vec<Arc<Waiter>>>>,
}

impl Inner {
    #[inline]
    fn page_words(&self, page_idx: usize) -> usize {
        let start_word = page_idx * PAGE_WORDS;
        (self.max_words - start_word).min(PAGE_WORDS)
    }

    #[inline]
    fn dir_chunk_len(&self, dir_idx: usize) -> usize {
        let start_page = dir_idx * DIR_LEN;
        (self.table_pages - start_page).min(DIR_LEN)
    }

    #[inline(always)]
    fn page(&self, page_idx: usize) -> &[AtomicU64] {
        let chunk = self.dir[page_idx >> DIR_SHIFT]
            .get()
            .expect("shared memory directory initialized before length published");
        chunk[page_idx & DIR_MASK]
            .get()
            .expect("shared memory page initialized before length published")
    }

    #[inline(always)]
    fn word(&self, word_idx: usize) -> &AtomicU64 {
        let page = self.page(word_idx >> PAGE_WORD_SHIFT);
        &page[word_idx & PAGE_WORD_MASK]
    }
}

#[derive(Clone)]
pub(crate) struct SharedMemory {
    inner: Arc<Inner>,
}

#[derive(Clone, Copy, Debug)]
pub(crate) enum Rmw {
    Add,
    Sub,
    And,
    Or,
    Xor,
    Exchange,
}

#[inline(always)]
fn lane_mask(width: usize) -> u64 {
    if width == 8 {
        u64::MAX
    } else {
        (1u64 << (width * 8)) - 1
    }
}

impl SharedMemory {
    pub(crate) fn same_backing(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.inner, &other.inner)
    }

    pub(crate) fn new(initial: usize, maximum: usize) -> Result<Self> {
        if initial > maximum {
            return Err(Error::new(
                ErrorKind::ResourceLimit,
                "shared memory initial exceeds maximum",
            ));
        }
        let initial_pages = initial.div_ceil(PAGE_BYTES);
        if initial_pages > MAX_TABLE_PAGES {
            return Err(Error::new(
                ErrorKind::ResourceLimit,
                "shared memory allocation failed",
            ));
        }
        let table_pages = maximum.div_ceil(PAGE_BYTES).min(MAX_TABLE_PAGES);
        let max_words = maximum.div_ceil(8);
        let dir_len = table_pages.div_ceil(DIR_LEN);
        let mut dir_vec = Vec::new();
        dir_vec
            .try_reserve_exact(dir_len)
            .map_err(|_| Error::new(ErrorKind::ResourceLimit, "shared memory allocation failed"))?;
        dir_vec.resize_with(dir_len, OnceLock::new);
        let dir = dir_vec.into_boxed_slice();

        let inner = Inner {
            len: AtomicUsize::new(initial),
            maximum,
            max_words,
            table_pages,
            dir,
            grow_lock: Mutex::new(()),
            waiter_count: AtomicUsize::new(0),
            waiters: Mutex::new(BTreeMap::new()),
        };

        for p in 0..initial_pages {
            let d = p >> DIR_SHIFT;
            if inner.dir[d].get().is_none() {
                let chunk = alloc_dir_chunk(inner.dir_chunk_len(d))?;
                let _ = inner.dir[d].set(chunk);
            }
            let page = alloc_atomic_page(inner.page_words(p))?;
            let chunk = inner.dir[d].get().expect("directory chunk just installed");
            let _ = chunk[p & DIR_MASK].set(page);
        }

        Ok(Self {
            inner: Arc::new(inner),
        })
    }

    pub(crate) fn len(&self) -> Result<usize> {
        Ok(self.inner.len.load(Ordering::Acquire))
    }

    pub(crate) fn read(&self, address: u64, width: usize) -> Result<Vec<u8>> {
        let len = self.inner.len.load(Ordering::Acquire);
        let range = bounds(address, width, len)?;
        let mut out = Vec::new();
        out.try_reserve_exact(width)
            .map_err(|_| Error::new(ErrorKind::ResourceLimit, "shared memory allocation failed"))?;
        out.resize(width, 0);
        self.read_range_unchecked(range.start, &mut out);
        Ok(out)
    }

    pub(crate) fn read_into(&self, address: u64, out: &mut [u8]) -> Result<()> {
        let len = self.inner.len.load(Ordering::Acquire);
        let range = bounds(address, out.len(), len)?;
        self.read_range_unchecked(range.start, out);
        Ok(())
    }

    fn read_range_unchecked(&self, mut pos: usize, out: &mut [u8]) {
        let mut written = 0usize;
        while written < out.len() {
            let page_idx = pos >> (PAGE_WORD_SHIFT + 3);
            let page = self.inner.page(page_idx);
            let page_end = (page_idx + 1) << (PAGE_WORD_SHIFT + 3);
            let end_in_page = page_end.min(pos + (out.len() - written));
            while pos < end_in_page {
                let word_in_page = (pos >> 3) & PAGE_WORD_MASK;
                let byte_off = pos & 7;
                let take = (8 - byte_off).min(end_in_page - pos);
                let bytes = page[word_in_page].load(Ordering::Relaxed).to_le_bytes();
                out[written..written + take].copy_from_slice(&bytes[byte_off..byte_off + take]);
                pos += take;
                written += take;
            }
        }
    }

    pub(crate) fn write(&self, address: u64, bytes: &[u8]) -> Result<()> {
        let len = self.inner.len.load(Ordering::Acquire);
        let range = bounds(address, bytes.len(), len)?;
        let mut pos = range.start;
        let mut read_off = 0usize;
        while read_off < bytes.len() {
            let page_idx = pos >> (PAGE_WORD_SHIFT + 3);
            let page = self.inner.page(page_idx);
            let page_end = (page_idx + 1) << (PAGE_WORD_SHIFT + 3);
            let end_in_page = page_end.min(pos + (bytes.len() - read_off));
            while pos < end_in_page {
                let word_in_page = (pos >> 3) & PAGE_WORD_MASK;
                let byte_off = pos & 7;
                let take = (8 - byte_off).min(end_in_page - pos);
                let word = &page[word_in_page];
                if take == 8 {
                    let val = u64::from_le_bytes(bytes[read_off..read_off + 8].try_into().unwrap());
                    word.store(val, Ordering::Relaxed);
                } else {
                    let shift = byte_off * 8;
                    let mask = ((1u64 << (take * 8)) - 1) << shift;
                    let mut chunk = [0u8; 8];
                    chunk[..take].copy_from_slice(&bytes[read_off..read_off + take]);
                    let insert = u64::from_le_bytes(chunk) << shift;
                    let clear = !mask;
                    let _ = word.try_update(Ordering::Relaxed, Ordering::Relaxed, |old| {
                        Some((old & clear) | insert)
                    });
                }
                pos += take;
                read_off += take;
            }
        }
        Ok(())
    }

    pub(crate) fn grow(&self, new_len: usize) -> Result<bool> {
        let _guard = lock(&self.inner.grow_lock)?;
        let old_len = self.inner.len.load(Ordering::Acquire);
        if new_len < old_len || new_len > self.inner.maximum {
            return Ok(false);
        }
        if new_len == old_len {
            return Ok(true);
        }
        let needed_pages = new_len.div_ceil(PAGE_BYTES);
        if needed_pages > self.inner.table_pages {
            return Ok(false);
        }
        let old_pages = old_len.div_ceil(PAGE_BYTES);
        if needed_pages > old_pages {
            let first_dir = old_pages >> DIR_SHIFT;
            let last_dir = (needed_pages - 1) >> DIR_SHIFT;
            let mut new_dirs: Vec<(usize, DirChunk)> = Vec::new();
            for d in first_dir..=last_dir {
                if self.inner.dir[d].get().is_none() {
                    let Ok(chunk) = alloc_dir_chunk(self.inner.dir_chunk_len(d)) else {
                        return Ok(false);
                    };
                    if new_dirs.try_reserve(1).is_err() {
                        return Ok(false);
                    }
                    new_dirs.push((d, chunk));
                }
            }
            let mut new_pages: Vec<(usize, LeafPage)> = Vec::new();
            if new_pages
                .try_reserve_exact(needed_pages - old_pages)
                .is_err()
            {
                return Ok(false);
            }
            for p in old_pages..needed_pages {
                let Ok(page) = alloc_atomic_page(self.inner.page_words(p)) else {
                    return Ok(false);
                };
                new_pages.push((p, page));
            }
            for (d, chunk) in new_dirs {
                let _ = self.inner.dir[d].set(chunk);
            }
            for (p, page) in new_pages {
                let chunk = self.inner.dir[p >> DIR_SHIFT]
                    .get()
                    .expect("directory chunk committed above");
                let _ = chunk[p & DIR_MASK].set(page);
            }
        }
        self.inner.len.store(new_len, Ordering::SeqCst);
        Ok(true)
    }

    fn atomic_range(address: u64, width: usize, len: usize) -> Result<std::ops::Range<usize>> {
        if !matches!(width, 1 | 2 | 4 | 8) || !address.is_multiple_of(width as u64) {
            return Err(trap("unaligned atomic memory access"));
        }
        bounds(address, width, len)
    }

    #[inline(always)]
    fn load_lane_seqcst(&self, start: usize, width: usize) -> u64 {
        let word = self.inner.word(start >> 3).load(Ordering::SeqCst);
        let shift = (start & 7) * 8;
        (word >> shift) & lane_mask(width)
    }

    pub(crate) fn load(&self, address: u64, width: usize) -> Result<u64> {
        let len = self.inner.len.load(Ordering::SeqCst);
        let range = Self::atomic_range(address, width, len)?;
        Ok(self.load_lane_seqcst(range.start, width))
    }

    pub(crate) fn store(&self, address: u64, width: usize, value: u64) -> Result<()> {
        let len = self.inner.len.load(Ordering::SeqCst);
        let range = Self::atomic_range(address, width, len)?;
        let word = self.inner.word(range.start >> 3);
        if width == 8 {
            word.store(value, Ordering::SeqCst);
        } else {
            let shift = (range.start & 7) * 8;
            let mask = lane_mask(width);
            let shifted_mask = mask << shift;
            let insert = (value & mask) << shift;
            let clear = !shifted_mask;
            let _ = word.try_update(Ordering::SeqCst, Ordering::SeqCst, |old| {
                Some((old & clear) | insert)
            });
        }
        Ok(())
    }

    pub(crate) fn rmw(&self, address: u64, width: usize, value: u64, op: Rmw) -> Result<u64> {
        let len = self.inner.len.load(Ordering::SeqCst);
        let range = Self::atomic_range(address, width, len)?;
        let word = self.inner.word(range.start >> 3);
        if width == 8 {
            let old = match op {
                Rmw::Add => word.fetch_add(value, Ordering::SeqCst),
                Rmw::Sub => word.fetch_sub(value, Ordering::SeqCst),
                Rmw::And => word.fetch_and(value, Ordering::SeqCst),
                Rmw::Or => word.fetch_or(value, Ordering::SeqCst),
                Rmw::Xor => word.fetch_xor(value, Ordering::SeqCst),
                Rmw::Exchange => word.swap(value, Ordering::SeqCst),
            };
            return Ok(old);
        }
        let shift = (range.start & 7) * 8;
        let mask = lane_mask(width);
        let shifted_mask = mask << shift;
        let old_word = match op {
            Rmw::And => word.fetch_and(((value & mask) << shift) | !shifted_mask, Ordering::SeqCst),
            Rmw::Or => word.fetch_or((value & mask) << shift, Ordering::SeqCst),
            Rmw::Xor => word.fetch_xor((value & mask) << shift, Ordering::SeqCst),
            Rmw::Add | Rmw::Sub | Rmw::Exchange => {
                let clear = !shifted_mask;
                word.try_update(Ordering::SeqCst, Ordering::SeqCst, |old| {
                    let old_lane = (old >> shift) & mask;
                    let next_lane = match op {
                        Rmw::Add => old_lane.wrapping_add(value) & mask,
                        Rmw::Sub => old_lane.wrapping_sub(value) & mask,
                        Rmw::Exchange => value & mask,
                        _ => unreachable!(),
                    };
                    Some((old & clear) | (next_lane << shift))
                })
                .expect("closure always returns Some")
            }
        };
        Ok((old_word >> shift) & mask)
    }

    pub(crate) fn compare_exchange(
        &self,
        address: u64,
        width: usize,
        expected: u64,
        replacement: u64,
    ) -> Result<u64> {
        let len = self.inner.len.load(Ordering::SeqCst);
        let range = Self::atomic_range(address, width, len)?;
        let word = self.inner.word(range.start >> 3);
        if width == 8 {
            return Ok(
                match word.compare_exchange(
                    expected,
                    replacement,
                    Ordering::SeqCst,
                    Ordering::SeqCst,
                ) {
                    Ok(old) | Err(old) => old,
                },
            );
        }
        let shift = (range.start & 7) * 8;
        let mask = lane_mask(width);
        let exp_lane = expected & mask;
        let rep_shifted = (replacement & mask) << shift;
        let clear = !(mask << shift);
        let mut cur = word.load(Ordering::SeqCst);
        loop {
            let old_lane = (cur >> shift) & mask;
            if old_lane != exp_lane {
                return Ok(old_lane);
            }
            let next = (cur & clear) | rep_shifted;
            match word.compare_exchange_weak(cur, next, Ordering::SeqCst, Ordering::SeqCst) {
                Ok(_) => return Ok(old_lane),
                Err(observed) => cur = observed,
            }
        }
    }

    pub(crate) fn fence() -> Result<()> {
        fence(Ordering::SeqCst);
        Ok(())
    }

    /// Return 0 when notified, 1 on mismatch, 2 on timeout. Any negative timeout is infinite.
    #[cfg(test)]
    pub(crate) fn wait(
        &self,
        address: u64,
        width: usize,
        expected: u64,
        timeout_ns: i64,
    ) -> Result<u32> {
        self.wait_with_cancel(address, width, expected, timeout_ns, None)
    }

    pub(crate) fn wait_with_cancel(
        &self,
        address: u64,
        width: usize,
        expected: u64,
        timeout_ns: i64,
        cancellation: Option<&crate::CancellationToken>,
    ) -> Result<u32> {
        if !matches!(width, 4 | 8) {
            return Err(trap("invalid atomic wait width"));
        }
        let waiter = Arc::new(Waiter {
            state: Mutex::new(WaitState::Pending),
            wake: Condvar::new(),
        });
        {
            let mut waiters = lock(&self.inner.waiters)?;
            let len = self.inner.len.load(Ordering::SeqCst);
            let range = Self::atomic_range(address, width, len)?;
            // Publish waiter presence before reading the target word so a
            // concurrent `store(SeqCst); notify()` cannot miss both.
            self.inner.waiter_count.fetch_add(1, Ordering::SeqCst);
            let cur = self.load_lane_seqcst(range.start, width);
            let mask = lane_mask(width);
            if cur != expected & mask {
                self.inner.waiter_count.fetch_sub(1, Ordering::SeqCst);
                return Ok(1);
            }
            if timeout_ns == 0 {
                self.inner.waiter_count.fetch_sub(1, Ordering::SeqCst);
                return Ok(2);
            }
            waiters.entry(address).or_default().push(waiter.clone());
        }
        let mut outcome = lock(&waiter.state)?;
        let start = Instant::now();
        while *outcome == WaitState::Pending {
            if cancellation.is_some_and(crate::CancellationToken::is_cancelled) {
                *outcome = WaitState::Cancelled;
                break;
            }
            if timeout_ns < 0 && cancellation.is_none() {
                outcome = waiter
                    .wake
                    .wait(outcome)
                    .map_err(|_| Error::new(ErrorKind::Host, "waiter lock poisoned"))?;
            } else {
                let remaining = if timeout_ns < 0 {
                    Duration::from_millis(20)
                } else {
                    Duration::from_nanos(timeout_ns as u64).saturating_sub(start.elapsed())
                };
                if remaining.is_zero() {
                    *outcome = WaitState::TimedOut;
                    break;
                }
                let (next, _) = waiter
                    .wake
                    .wait_timeout(
                        outcome,
                        if cancellation.is_some() {
                            remaining.min(Duration::from_millis(20))
                        } else {
                            remaining
                        },
                    )
                    .map_err(|_| Error::new(ErrorKind::Host, "waiter lock poisoned"))?;
                outcome = next;
            }
        }
        let cancelled = *outcome == WaitState::Cancelled;
        let result = if *outcome == WaitState::Notified {
            0
        } else {
            2
        };
        drop(outcome);
        let mut waiters = lock(&self.inner.waiters)?;
        if let Some(list) = waiters.get_mut(&address) {
            list.retain(|w| !Arc::ptr_eq(w, &waiter));
            if list.is_empty() {
                waiters.remove(&address);
            }
        }
        self.inner.waiter_count.fetch_sub(1, Ordering::SeqCst);
        drop(waiters);
        if cancelled {
            Err(Error::new(
                ErrorKind::ResourceLimit,
                "execution cancelled during atomic wait",
            ))
        } else {
            Ok(result)
        }
    }

    pub(crate) fn notify(&self, address: u64, count: u32) -> Result<u32> {
        let len = self.inner.len.load(Ordering::SeqCst);
        Self::atomic_range(address, 4, len)?;
        if count == 0 || self.inner.waiter_count.load(Ordering::SeqCst) == 0 {
            return Ok(0);
        }
        let waiters = lock(&self.inner.waiters)?;
        let mut notified = 0;
        if let Some(list) = waiters.get(&address) {
            for waiter in list {
                if notified == count {
                    break;
                }
                let mut outcome = lock(&waiter.state)?;
                if *outcome == WaitState::Pending {
                    *outcome = WaitState::Notified;
                    notified += 1;
                    waiter.wake.notify_one();
                }
            }
        }
        Ok(notified)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn registered(memory: &SharedMemory, address: u64, count: usize) {
        let deadline = Instant::now() + Duration::from_secs(2);
        loop {
            if lock(&memory.inner.waiters)
                .unwrap()
                .get(&address)
                .map_or(0, Vec::len)
                == count
            {
                return;
            }
            assert!(Instant::now() < deadline, "waiter registration timed out");
            std::thread::yield_now();
        }
    }

    #[test]
    fn t133_cancel_infinite_wait_removes_registration() {
        let memory = SharedMemory::new(8, 8).unwrap();
        let engine = crate::Engine::new(crate::Config::default()).unwrap();
        let store = crate::Store::new(&engine);
        let cancellation = store.cancellation_token();
        let peer = memory.clone();
        let token = cancellation.clone();
        let child = std::thread::spawn(move || peer.wait_with_cancel(0, 4, 0, -1, Some(&token)));
        registered(&memory, 0, 1);
        cancellation.cancel();
        assert_eq!(
            child.join().unwrap().unwrap_err().kind,
            ErrorKind::ResourceLimit
        );
        registered(&memory, 0, 0);
        assert_eq!(memory.notify(0, u32::MAX).unwrap(), 0);
        cancellation.reset();
        assert_eq!(
            memory
                .wait_with_cancel(0, 4, 0, 0, Some(&cancellation))
                .unwrap(),
            2
        );
    }

    #[test]
    fn t133_aliases_counted_notification_and_registration_races() {
        for _ in 0..20 {
            let memory = SharedMemory::new(8, 8).unwrap();
            let other = SharedMemory::new(8, 8).unwrap();
            let (send, receive) = std::sync::mpsc::channel();
            let mut children = Vec::new();
            for _ in 0..2 {
                let peer = memory.clone();
                let send = send.clone();
                children.push(std::thread::spawn(move || {
                    send.send(peer.wait(0, 4, 0, -9).unwrap()).unwrap()
                }));
            }
            registered(&memory, 0, 2);
            assert_eq!(other.notify(0, 2).unwrap(), 0);
            assert_eq!(memory.notify(4, 2).unwrap(), 0);
            assert_eq!(memory.clone().notify(0, 1).unwrap(), 1);
            assert_eq!(receive.recv_timeout(Duration::from_secs(2)).unwrap(), 0);
            assert!(receive.try_recv().is_err());
            assert_eq!(memory.notify(0, 1).unwrap(), 1);
            assert_eq!(receive.recv_timeout(Duration::from_secs(2)).unwrap(), 0);
            for child in children {
                child.join().unwrap();
            }
            registered(&memory, 0, 0);
        }
    }

    #[test]
    fn t130_two_memory_sc_store_buffering_and_fence_visibility() {
        for _ in 0..100 {
            let a = SharedMemory::new(8, 8).unwrap();
            let b = SharedMemory::new(8, 8).unwrap();
            let barrier = Arc::new(std::sync::Barrier::new(3));
            let (aa, bb, start) = (a.clone(), b.clone(), barrier.clone());
            let left = std::thread::spawn(move || {
                start.wait();
                aa.store(0, 8, 1).unwrap();
                bb.load(0, 8).unwrap()
            });
            let start = barrier.clone();
            let right = std::thread::spawn(move || {
                start.wait();
                b.store(0, 8, 1).unwrap();
                a.load(0, 8).unwrap()
            });
            barrier.wait();
            assert_ne!((left.join().unwrap(), right.join().unwrap()), (0, 0));
        }
        let data = SharedMemory::new(8, 8).unwrap();
        let flag = SharedMemory::new(8, 8).unwrap();
        let (d, f) = (data.clone(), flag.clone());
        let writer = std::thread::spawn(move || {
            d.store(0, 8, 42).unwrap();
            SharedMemory::fence().unwrap();
            f.store(0, 8, 1).unwrap();
        });
        let deadline = Instant::now() + Duration::from_secs(2);
        while flag.load(0, 8).unwrap() == 0 {
            assert!(Instant::now() < deadline);
            std::thread::yield_now();
        }
        SharedMemory::fence().unwrap();
        assert_eq!(data.load(0, 8).unwrap(), 42);
        writer.join().unwrap();
    }

    #[test]
    fn t131_atomic_subword_and_alignment() {
        let m = SharedMemory::new(16, 32).unwrap();
        m.store(0, 4, 0xffff_fffe).unwrap();
        assert_eq!(m.rmw(0, 4, 3, Rmw::Add).unwrap(), 0xffff_fffe);
        assert_eq!(m.load(0, 4).unwrap(), 1);
        assert_eq!(m.compare_exchange(0, 1, 0x101, 0x55).unwrap(), 1);
        assert_eq!(m.load(0, 1).unwrap(), 0x55);
        assert!(m.load(1, 4).is_err());
        assert!(m.load(16, 4).is_err());
    }

    #[test]
    fn t133_wait_mismatch_timeout_notify() {
        let m = SharedMemory::new(16, 16).unwrap();
        assert_eq!(m.wait(0, 4, 1, -2).unwrap(), 1);
        assert_eq!(m.wait(0, 4, 0, 0).unwrap(), 2);
        assert_eq!(m.wait(0, 4, 0, 1).unwrap(), 2);
        assert_eq!(m.notify(0, 2).unwrap(), 0);
        let peer = m.clone();
        let child = std::thread::spawn(move || peer.wait(0, 4, 0, -7).unwrap());
        let deadline = Instant::now() + Duration::from_secs(2);
        loop {
            if m.notify(0, 1).unwrap() == 1 {
                break;
            }
            assert!(Instant::now() < deadline);
            std::thread::yield_now();
        }
        assert_eq!(child.join().unwrap(), 0);
    }

    #[test]
    fn t130_concurrent_updates_and_distinct_memories() {
        let m = SharedMemory::new(8, 16).unwrap();
        let other = SharedMemory::new(8, 8).unwrap();
        let mut children = vec![];
        for _ in 0..4 {
            let m = m.clone();
            children.push(std::thread::spawn(move || {
                for _ in 0..1000 {
                    m.rmw(0, 8, 1, Rmw::Add).unwrap();
                }
            }));
        }
        for child in children {
            child.join().unwrap();
        }
        assert_eq!(m.load(0, 8).unwrap(), 4000);
        assert_eq!(other.load(0, 8).unwrap(), 0);
        assert!(m.grow(16).unwrap());
        assert!(!m.grow(17).unwrap());
    }

    #[test]
    fn lock_free_cross_lane_subword_rmw_cmpxchg_and_nonatomic_stress() {
        // 8 threads concurrently hammer distinct byte lanes inside the SAME 64-bit word
        // plus mixed u16/u32/u64 atomics and non-atomic reads/writes across word & page boundaries!
        let m = SharedMemory::new(PAGE_BYTES, 4 * PAGE_BYTES).unwrap();
        let barrier = Arc::new(std::sync::Barrier::new(8));
        let mut threads = Vec::new();
        for lane in 0u64..8 {
            let m = m.clone();
            let b = barrier.clone();
            threads.push(std::thread::spawn(move || {
                b.wait();
                for i in 0..500u64 {
                    // Byte lane in word 0: atomic add 1 (mod 256)
                    m.rmw(lane, 1, 1, Rmw::Add).unwrap();
                    // Word 1: even lanes CAS-increment 16-bit lane, odd lanes non-atomic write in word 2
                    if lane % 2 == 0 {
                        let addr = 8 + lane;
                        loop {
                            let cur = m.load(addr, 2).unwrap();
                            let next = (cur + 1) & 0xffff;
                            if m.compare_exchange(addr, 2, cur, next).unwrap() == cur {
                                break;
                            }
                        }
                    } else {
                        m.write(16 + lane, &[((i + lane) & 0xff) as u8]).unwrap();
                    }
                    // Word 3 (bytes 24..32): low u32 atomic add by threads 0..4, high u32 atomic sub by 4..8
                    if lane < 4 {
                        m.rmw(24, 4, 1, Rmw::Add).unwrap();
                    } else {
                        m.rmw(28, 4, 1, Rmw::Sub).unwrap();
                    }
                }
            }));
        }
        for t in threads {
            t.join().unwrap();
        }
        for lane in 0u64..8 {
            assert_eq!(m.load(lane, 1).unwrap(), (500u64 & 0xff));
            if lane % 2 == 0 {
                assert_eq!(m.load(8 + lane, 2).unwrap(), 500);
            } else {
                let mut buf = [0u8; 1];
                m.read_into(16 + lane, &mut buf).unwrap();
                assert_eq!(buf[0], ((499 + lane) & 0xff) as u8);
            }
        }
        assert_eq!(m.load(24, 4).unwrap(), 2000);
        assert_eq!(m.load(28, 4).unwrap(), (0u32.wrapping_sub(2000)) as u64);
    }

    #[test]
    fn lock_free_concurrent_grow_and_cross_page_access_stress() {
        let m = SharedMemory::new(PAGE_BYTES, 8 * PAGE_BYTES).unwrap();
        let barrier = Arc::new(std::sync::Barrier::new(5));
        let mut threads = Vec::new();
        // Grower thread expands from 1 page up to 8 pages one page at a time.
        {
            let m = m.clone();
            let b = barrier.clone();
            threads.push(std::thread::spawn(move || {
                b.wait();
                for pages in 2..=8 {
                    assert!(m.grow(pages * PAGE_BYTES).unwrap());
                    // Write sentinel across the new page boundary!
                    let boundary = (pages - 1) * PAGE_BYTES - 3;
                    m.write(boundary as u64, &[0x11, 0x22, 0x33, 0x44, 0x55, 0x66])
                        .unwrap();
                    std::thread::yield_now();
                }
            }));
        }
        // 4 concurrent workers hammer page 0 atomics and probe higher pages as len grows.
        for tid in 0u64..4 {
            let m = m.clone();
            let b = barrier.clone();
            threads.push(std::thread::spawn(move || {
                b.wait();
                for _ in 0..1000 {
                    m.rmw(0, 8, 1, Rmw::Add).unwrap();
                    let len = m.len().unwrap();
                    assert!((PAGE_BYTES..=8 * PAGE_BYTES).contains(&len));
                    // Probe the last 8 bytes currently visible (must succeed without race!)
                    let tail = (len - 8) as u64;
                    let _ = m.load(tail, 8).unwrap();
                    // Write to thread-private slot on page 0.
                    m.store(64 + tid * 8, 8, len as u64).unwrap();
                }
            }));
        }
        for t in threads {
            t.join().unwrap();
        }
        assert_eq!(m.len().unwrap(), 8 * PAGE_BYTES);
        assert_eq!(m.load(0, 8).unwrap(), 4000);
        for pages in 2..=8 {
            let boundary = ((pages - 1) * PAGE_BYTES - 3) as u64;
            assert_eq!(
                m.read(boundary, 6).unwrap(),
                vec![0x11, 0x22, 0x33, 0x44, 0x55, 0x66]
            );
        }
    }

    #[test]
    fn lock_free_wait_notify_no_lost_wakeup_stress() {
        // Classic futex lost-wakeup stress: waiter checks val==0 & waits; notifier stores 1 & notifies.
        let m = SharedMemory::new(64, 64).unwrap();
        for round in 0..200u64 {
            m.store(0, 4, 0).unwrap();
            let barrier = Arc::new(std::sync::Barrier::new(2));
            let mw = m.clone();
            let bw = barrier.clone();
            let waiter = std::thread::spawn(move || {
                bw.wait();
                mw.wait(0, 4, 0, 5_000_000_000).unwrap()
            });
            barrier.wait();
            if round % 2 == 0 {
                std::thread::yield_now();
            }
            m.store(0, 4, 1).unwrap();
            let _ = m.notify(0, 1).unwrap();
            let res = waiter.join().unwrap();
            assert!(
                res == 0 || res == 1,
                "lost wakeup detected on round {round}: wait timed out (res={res})"
            );
        }
    }
}
