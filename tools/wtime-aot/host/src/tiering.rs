//! Single-owner online optimization for ABI 8 x64 guests.
//!
//! A session belongs to exactly one resident library and instance. The worker
//! only sees compiler metadata and the address used for relocation. All access
//! to instance state happens synchronously on the guest's calling thread.
mod mapping;

use mapping::Mapping;
use std::ffi::c_void;
use std::ptr::NonNull;
use std::sync::Arc;
use std::thread::JoinHandle;
use std::time::{Duration, Instant};
use wtime_aot::x64::{TierSlots, TieringPlan};

/// One fully installed batch.
pub struct Promotion {
    pub compile: Duration,
    pub load: Duration,
    pub hot: usize,
    pub bytes: usize,
}

struct Batch {
    mapping: Mapping,
    entries: Vec<(usize, usize)>,
    stats: Promotion,
}

type Worker = JoinHandle<Result<Batch, String>>;

/// Owns every optimized code mapping installed for this instance.
pub struct Session {
    ctx: NonNull<c_void>,
    call: usize,
    plan: Arc<TieringPlan>,
    worker: Option<Worker>,
    promoted: Vec<Mapping>,
    failed: bool,
}

impl Session {
    /// Attach to a fresh instance of the ELF emitted together with `plan`.
    ///
    /// # Safety
    /// `ctx` must be a live handle from that exact library, `call` its
    /// wtime_aot_call_export address. Never attach twice. Keep the library
    /// loaded until the session is dropped. Stop invoking the guest before
    /// dropping this session, including calls from its destructor.
    pub unsafe fn attach(plan: Arc<TieringPlan>, ctx: NonNull<c_void>, call: usize) -> Self {
        Self {
            ctx,
            call,
            plan,
            worker: None,
            promoted: Vec::new(),
            failed: false,
        }
    }

    /// Check for hot functions or publish a complete batch. On failure,
    /// keep previously installed mappings and stop scheduling further work.
    ///
    /// # Safety
    /// The instance must be live and exclusively owned by this thread.
    /// Call between guest invocations or synchronously inside a host import
    /// while **all** guest frames are suspended. No guest reentry, active
    /// allocation, snapshot or teardown may overlap this method.
    pub unsafe fn poll(&mut self) -> Result<Option<Promotion>, String> {
        if self.failed {
            return Ok(None);
        }
        let result = self.advance();
        self.failed = result.is_err();
        result
    }

    fn advance(&mut self) -> Result<Option<Promotion>, String> {
        let plan = &self.plan;
        let slots = plan.slots();
        if let Some(worker) = &self.worker {
            if !worker.is_finished() {
                return Ok(None);
            }
            let batch = self
                .worker
                .take()
                .unwrap()
                .join()
                .map_err(|_| "worker panic")??;
            // Keep the entire batch alive before publishing the first target.
            self.promoted.push(batch.mapping);
            // SAFETY: only this thread owns the instance. These ordinals
            // were bounds checked by the paired compiler. Suspended frames keep
            // their original code. Only future entries see the new addresses.
            unsafe {
                let targets = self.ctx.as_ptr().byte_add(slots.targets).cast::<usize>();
                for (i, addr) in batch.entries {
                    targets.add(i).write(addr);
                }
            }
            return Ok(Some(batch.stats));
        }
        // SAFETY: this exact baseline owns the zero-initialized aligned
        // arrays at these offsets. No references survive the next invocation.
        let (selected, installed) = unsafe {
            let ctx = self.ctx.as_ptr();
            let pending = ctx.byte_add(slots.pending).cast::<u64>();
            if pending.read() == 0 {
                return Ok(None);
            }
            pending.write(0);
            let counts =
                std::slice::from_raw_parts(ctx.byte_add(slots.counts).cast::<u64>(), slots.len);
            let targets =
                std::slice::from_raw_parts(ctx.byte_add(slots.targets).cast::<usize>(), slots.len);
            let selected: Vec<_> = (0..slots.len)
                .filter(|&i| counts[i] >= TierSlots::THRESHOLD && targets[i] == 0)
                .collect();
            if selected.is_empty() {
                return Ok(None);
            }
            // Only published, permanent entries reach the worker. Never
            // borrow live guest state while linking on another thread.
            (selected, targets.to_vec())
        };
        let plan = Arc::clone(plan);
        let call = self.call;
        self.worker = Some(
            std::thread::Builder::new()
                .name("tier-up".into())
                .spawn(move || {
                    let start = Instant::now();
                    let patch = plan.promote(&selected)?;
                    let compile = start.elapsed();
                    let start = Instant::now();
                    let bytes = patch.mapped_bytes();
                    let (mapping, entries) = Mapping::load(patch, &installed, call)?;
                    let stats = Promotion {
                        compile,
                        load: start.elapsed(),
                        hot: entries.len(),
                        bytes,
                    };
                    Ok(Batch {
                        mapping,
                        entries,
                        stats,
                    })
                })
                .map_err(|e| e.to_string())?,
        );
        Ok(None)
    }
}

impl Drop for Session {
    fn drop(&mut self) {
        if let Some(worker) = self.worker.take() {
            let _ = worker.join();
        }
    }
}
