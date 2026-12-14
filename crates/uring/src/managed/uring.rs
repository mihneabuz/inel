use core::{cell::RefCell, task::Waker};
use std::{cell::Cell, num::NonZeroU16, rc::Rc};
#[cfg(debug_assertions)]
use std::{
    num::NonZeroU32,
    sync::atomic::{AtomicU32, Ordering},
};

use rustix::{io::Errno, io_uring::IoringAsyncCancelFlags};

use crate::{
    managed::{
        SelectPool, UringProxy,
        cancellation::Cancellation,
        completion::{CompletionResult, Completions, parse_cqe},
        group::{BufManager, FixedPool},
        key::{Hints, Key},
        submission::{MultiOp, Op, Scratch, SingleOp},
    },
    sys::{IoUring, Sqe},
    utils::BufBlock,
};

/// Configuration for a [`Uring`], created with [`Uring::options`].
///
/// The direct descriptor table has `manual_direct_files` slots at the start, which
/// ops install into by index, followed by `auto_direct_files` slots the kernel
/// allocates from (e.g. for [`OpenDirect`]).
///
/// The fixed buffer table has `fixed_buffers` slots, and is empty by default.
///
/// [`OpenDirect`]: super::OpenDirect
#[derive(Debug, Clone)]
pub struct UringOptions {
    sq_entries: u32,
    cq_entries: u32,
    auto_direct_files: u32,
    manual_direct_files: u32,
    fixed_buffers: u32,
}

impl Default for UringOptions {
    fn default() -> Self {
        Self {
            sq_entries: 128,
            cq_entries: 256,
            auto_direct_files: 1024,
            manual_direct_files: 0,
            fixed_buffers: 0,
        }
    }
}

impl UringOptions {
    /// Sets the size of the submission queue, which also bounds the ops submitted
    /// between two waits.
    #[must_use]
    pub const fn with_sq_entries(mut self, entries: u32) -> Self {
        self.sq_entries = entries;
        self
    }

    /// Sets the size of the completion queue.
    #[must_use]
    pub const fn with_cq_entries(mut self, entries: u32) -> Self {
        self.cq_entries = entries;
        self
    }

    /// Sets the number of direct descriptor slots the kernel allocates from.
    #[must_use]
    pub const fn with_auto_direct_files(mut self, count: u32) -> Self {
        self.auto_direct_files = count;
        self
    }

    /// Sets the number of direct descriptor slots reserved for ops that install
    /// into a chosen slot (e.g. a linked open and read).
    #[must_use]
    pub const fn with_manual_direct_files(mut self, count: u32) -> Self {
        self.manual_direct_files = count;
        self
    }

    /// Sets the number of slots in the fixed buffer table, which registered
    /// buffers are put in. The kernel allows at most 16384.
    #[must_use]
    pub const fn with_fixed_buffers(mut self, count: u32) -> Self {
        self.fixed_buffers = count;
        self
    }

    /// Builds the [`Uring`].
    ///
    /// Fails with `EINVAL` if the direct descriptor table would have more than
    /// `u32::MAX` slots or the fixed buffer table more than the kernel allows,
    /// and with any error from setting up the ring or registering the tables.
    pub fn build(self) -> Result<Uring, Errno> {
        let direct_files = self
            .manual_direct_files
            .checked_add(self.auto_direct_files)
            .ok_or(Errno::INVAL)?;

        let ring = IoUring::options()
            .with_sq_entries(self.sq_entries)
            .with_cq_entries(self.cq_entries)
            .with_single_issuer()
            .with_defer_taskrun()
            .with_coop_taskrun()
            .with_taskrun_flag()
            .with_submit_all()
            .build()?;

        // the kernel rejects an empty table
        if direct_files > 0 {
            ring.register_files_sparse(direct_files)?;
            ring.register_file_alloc_range(self.manual_direct_files, self.auto_direct_files)?;
        }

        if self.fixed_buffers > 0 {
            ring.register_buffers_sparse(self.fixed_buffers)?;
        }

        let comp = Completions::with_capacity(ring.sq_size());

        Ok(Uring {
            uid: UringId::new(),
            ring,
            comp,
            active: 0,
            scratch: Scratch::default(),
            buffers: BufManager::new(self.fixed_buffers),
            dead: Rc::new(DeadList::new()),
        })
    }
}

#[cfg(debug_assertions)]
static URING_ID_COUNTER: AtomicU32 = AtomicU32::new(1);

/// Identifies a [`Uring`], to check in debug builds that ops only use resources (like
/// direct descriptors) of the ring they run on.
///
/// Zero sized in release builds, where all ids compare equal and getting one is free.
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub struct UringId {
    #[cfg(debug_assertions)]
    id: NonZeroU32,
}

impl UringId {
    #[cfg_attr(
        not(debug_assertions),
        allow(clippy::missing_const_for_fn, reason = "only const in release")
    )]
    fn new() -> Self {
        Self {
            #[cfg(debug_assertions)]
            id: NonZeroU32::new(URING_ID_COUNTER.fetch_add(1, Ordering::Relaxed)).unwrap(),
        }
    }

    /// The id of the ring behind `uring`. Doesn't touch the ring in release builds.
    #[cfg_attr(
        not(debug_assertions),
        allow(clippy::missing_const_for_fn, reason = "only const in release")
    )]
    pub fn of<U: UringProxy>(uring: &U) -> Self {
        #[cfg(debug_assertions)]
        return uring.with(|uring| uring.uid);
        #[cfg(not(debug_assertions))]
        {
            let _ = uring;
            Self {}
        }
    }
}

/// A reactor powered by a managed [`IoUring`].
///
/// It handles submitting ops, waiting for events, getting completion results, as well as
/// other features provided by [`IoUring`] (direct files, fixed buffers, buffer rings).
/// Ops must implement the [`Op`] trait, as well as either [`SigleOp`] or [`MultiOp`] and
/// must be managed by a [`Submission`], which also handles results and cancellation.
///
/// Most other types and APIs should not use [`Uring`] directly, but instead prefer to be
/// generic over the [`UringProxy`] trait, which allows users to define their own logic to
/// provide access to the actual [`Uring`] instance.
pub struct Uring {
    uid: UringId,
    ring: IoUring,
    comp: Completions,
    active: u32,
    scratch: Scratch,
    buffers: BufManager,
    dead: Rc<DeadList>,
}

impl Uring {
    const SUBMISSION_QUEUE_FULL_ERROR: &str =
        "Submission queue full. Consider configuring with more `sq_entries`.";
    const FAILED_TO_ENTER_ERROR: &str = "Failed to enter io_uring";
    const WRONG_RING_ERROR: &str = "Op uses resources of another ring";

    /// Creates a ring with the default options.
    pub fn new() -> Result<Self, Errno> {
        Self::options().build()
    }

    /// Starts configuring a ring; finish with [`UringOptions::build`].
    #[must_use]
    pub fn options() -> UringOptions {
        UringOptions::default()
    }

    /// Returns true if there are no more in-flight ops.
    pub const fn is_done(&self) -> bool {
        self.comp.is_empty()
    }

    fn prep<O: Op>(&mut self, op: &mut O, key: &mut Key) {
        let mut hints = Hints::empty();

        // SAFETY: guaranteed by the `Op` impl
        unsafe {
            self.ring
                .push_sqe(|sqe| {
                    op.prep(sqe, &mut hints, &self.scratch);
                    key.set_hints(hints);
                    sqe.user_data(key.as_raw());
                })
                .expect(Self::SUBMISSION_QUEUE_FULL_ERROR)
        }

        self.active += 1;
    }

    /// Submits an SQE built by [`O::prep`] and creates a completion handler for it.
    /// Returns a `Key` which can be used to retrieve the result of the op.
    pub(crate) fn submit<U, O>(&mut self, op: &mut O, waker: Waker) -> Key
    where
        U: UringProxy,
        O: SingleOp<U>,
    {
        debug_assert!(op.matches(self.uid), "{}", Self::WRONG_RING_ERROR);
        // SAFETY: guaranteed by the `SingleOp` impl
        let mut key = unsafe { self.comp.insert_single(waker) };
        self.prep(op, &mut key);
        key
    }

    /// Submits an SQE built by [`O::prep`] and creates a completion handler for it.
    /// Returns a `Key` which can be used to retrieve the results of the op.
    pub(crate) fn submit_multi<U, O>(&mut self, op: &mut O, waker: Waker) -> Key
    where
        U: UringProxy,
        O: MultiOp<U>,
    {
        debug_assert!(op.matches(self.uid), "{}", Self::WRONG_RING_ERROR);
        let mut key = self.comp.insert_multi(waker);
        self.prep(op, &mut key);
        key
    }

    /// Submits an SQE built by `prep` without tracking it: a successful completion is
    /// skipped, a failed one ignored.
    ///
    /// # Safety
    /// Nothing waits for the completion, so the SQE must not reference any memory
    /// (beyond what the kernel copies while preparing it), nor select a buffer from
    /// a group, since the CQE carrying it is ignored.
    pub unsafe fn prep_detached<F>(&mut self, prep: F)
    where
        F: FnOnce(&mut Sqe),
    {
        // SAFETY: the caller guarantees the SQE references no memory
        unsafe {
            self.ring
                .push_sqe(|sqe| {
                    prep(sqe);
                    sqe.user_data(Key::ignored().as_raw());
                    sqe.skip_success_cqe();
                })
                .expect(Self::SUBMISSION_QUEUE_FULL_ERROR)
        }
    }

    pub fn update(&mut self, key: &Key, waker: &Waker) {
        self.comp.update(key, waker);
    }

    pub fn result(&mut self, key: &Key) -> Option<CompletionResult> {
        self.comp.result(key)
    }

    pub fn cancel(&mut self, key: &Key, handle: Cancellation, entry: bool) {
        let pending = self.comp.cancel(key, handle, |missed| {
            if let Some(gid) = key.hints().used_group_id() {
                self.buffers.handle_lost(gid, &missed);
            }

            if key.hints().creates_any_fd() {
                self.dead.add_lost_fd(&key.hints(), &missed);
            }
        });

        if pending && entry {
            // SAFETY: the cancel only carries the key, it references no memory
            unsafe {
                self.prep_detached(|sqe| {
                    sqe.prep_cancel(key.as_raw(), IoringAsyncCancelFlags::empty());
                });
            };
        }
    }

    /// Enters the ring and waits for events.
    pub fn wait(&mut self) {
        self.clean_dead();

        self.ring
            .submit_and_wait(1)
            .expect(Self::FAILED_TO_ENTER_ERROR);

        self.ring.for_each_cqe(|cqe| {
            let Some((key, result)) = parse_cqe(cqe) else {
                return;
            };

            let stored = self.comp.notify(&key, result);

            if !result.has_more() {
                self.active -= 1;
            }

            if !stored {
                if let Some(gid) = key.hints().used_group_id() {
                    self.buffers.handle_lost(gid, &result);
                }

                if key.hints().creates_any_fd() {
                    self.dead.add_lost_fd(&key.hints(), &result);
                }
            }
        });

        self.scratch.reset();
    }

    /// Attempts to shutdown the ring by cancelling all in-flight ops.
    pub fn shutdown(&mut self) {
        while self.active > 0 {
            // SAFETY: the cancel references no memory
            unsafe {
                self.prep_detached(|sqe| {
                    sqe.prep_cancel(0, IoringAsyncCancelFlags::ANY);
                });
            };
            self.wait();
        }
    }

    pub(crate) fn make_select_pool(&mut self, block: BufBlock) -> Result<SelectPool, Errno> {
        self.clean_dead();
        self.buffers
            .make_select_pool(block, &self.ring, &self.dead, self.uid)
    }

    pub(crate) fn make_fixed_pool(&mut self, block: BufBlock) -> Result<FixedPool, Errno> {
        self.clean_dead();
        self.buffers.make_fixed_pool(block, &self.ring, &self.dead)
    }

    fn clean_dead(&mut self) {
        if self.dead.is_empty() {
            return;
        }

        self.dead.clone().drain_for_each(|item| match item {
            Dead::SelectGroup(gid) => self.buffers.remove_select_pool(gid, &self.ring),
            Dead::FixedSlot(slot) => self.buffers.remove_fixed_pool(slot, &self.ring),
            // SAFETY: close references no memory
            Dead::RawFd(fd) => unsafe {
                self.prep_detached(|sqe| sqe.prep_close(fd));
            },
            // SAFETY: close references no memory
            Dead::DirectFd(slot) => unsafe {
                self.prep_detached(|sqe| sqe.prep_close_direct(slot));
            },
        });
    }

    fn clean_dead_sync(&self) {
        self.dead.clone().drain_for_each(|item| {
            if let Dead::RawFd(fd) = item {
                // SAFETY: nothing else owns the fd
                unsafe { rustix::io::close(fd) };
            }
        });
    }
}

impl Drop for Uring {
    fn drop(&mut self) {
        self.clean_dead_sync();
        let _ = self.ring.unregister_buffers();
        let _ = self.ring.unregister_files();
    }
}

enum Dead {
    SelectGroup(NonZeroU16),
    FixedSlot(u16),
    RawFd(i32),
    DirectFd(u32),
}

/// Resources with no users left, to be released by the ring the next time it
/// can: groups whose last `BufGroupHandle` was dropped, fixed buffer slots
/// whose [`FixedSlot`] was dropped, and fds created by ops whose result was
/// lost.
///
/// It is filled from `Drop` impls, which can't reach the ring (that would
/// re-enter the [`UringCore`]), so releasing is deferred to
/// [`UringCore::clean_dead`].
pub struct DeadList {
    queue: RefCell<Vec<Dead>>,
    empty: Cell<bool>,
}

impl DeadList {
    const fn new() -> Self {
        Self {
            queue: RefCell::new(Vec::new()),
            empty: Cell::new(true),
        }
    }

    fn add(&self, item: Dead) {
        self.queue.borrow_mut().push(item);
        self.empty.set(false);
    }

    fn add_lost_fd(&self, hints: &Hints, result: &CompletionResult) {
        let raw = result.result();
        if raw < 0 {
            return;
        }

        if hints.creates_raw_fd() {
            self.add(Dead::RawFd(raw));
        } else if hints.creates_direct_fd() {
            self.add(Dead::DirectFd(raw as u32));
        }
    }

    pub(super) fn add_group_id(&self, gid: NonZeroU16) {
        self.add(Dead::SelectGroup(gid))
    }

    pub(super) fn add_fixed_slot(&self, slot: u16) {
        self.add(Dead::FixedSlot(slot))
    }

    const fn is_empty(&self) -> bool {
        self.empty.get()
    }

    /// Calls `f` on every queued item, emptying the queue.
    ///
    /// `f` must not add items, since the queue is borrowed while it runs.
    #[cold]
    fn drain_for_each<F>(&self, mut f: F)
    where
        F: FnMut(Dead),
    {
        for gid in self.queue.borrow_mut().drain(..) {
            f(gid)
        }

        self.empty.set(true);
    }
}
