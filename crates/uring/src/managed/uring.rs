use core::{cell::RefCell, ptr, ptr::NonNull, task::Waker};
use std::{cell::Cell, rc::Rc};

use rustix::{
    io::Errno,
    io_uring::{IoringAsyncCancelFlags, iovec},
};

use crate::{
    managed::{
        SelectPool, UringProxy,
        cancellation::Cancellation,
        completion::{CompletionResult, Completions, parse_cqe},
        group::{BufGroupId, BufManager, FixedSlot},
        key::{Hints, Key},
        submission::{MultiOp, Op, Scratch, SingleOp},
    },
    sys::{IoUring, Sqe},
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
            core: RefCell::new(UringCore {
                ring,
                comp,
                active: 0,
                scratch: Scratch::default(),
                buffers: BufManager::new(self.fixed_buffers),
                dead: Rc::new(DeadList::new()),
            }),
        })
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
    core: RefCell<UringCore>,
}

struct UringCore {
    ring: IoUring,
    comp: Completions,
    active: u32,
    scratch: Scratch,
    buffers: BufManager,
    dead: Rc<DeadList>,
}

impl UringCore {
    const SUBMISSION_QUEUE_FULL_ERROR: &str =
        "Submission queue full. Consider configuring with more `sq_entries`.";
    const FAILED_TO_ENTER_ERROR: &str = "Failed to enter io_uring";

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

    /// # Safety
    /// See [`Uring::prep_detached`].
    unsafe fn prep_detached<F>(&mut self, prep: F)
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

    fn cancel(&mut self, key: &Key, handle: Cancellation, entry: bool) {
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

    fn wait(&mut self) {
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

    fn shutdown(&mut self) {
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

    fn clean_dead(&mut self) {
        if self.dead.is_empty() {
            return;
        }

        self.dead.clone().drain_for_each(|item| match item {
            Dead::SelectGroup(gid) => self.remove_select_pool(gid),
            Dead::FixedSlot(index) => self.unregister_fixed(index),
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

    fn create_select_pool(&mut self, count: u16, size: u32) -> Result<SelectPool, Errno> {
        // a group dropped since the last `wait` may be reusable already
        self.clean_dead();

        let pool = self.buffers.create_select_pool(count, size, &self.dead)?;

        // SAFETY: the group is only freed by `Self::remove_select_pool`, which
        // unregisters it first
        let res = unsafe {
            self.ring
                .register_buf_ring(pool.ring(), pool.id().as_raw(), 0)
        };

        if let Err(res) = res {
            self.buffers.remove_select_pool(pool.id());
            return Err(res);
        }

        Ok(pool)
    }

    /// Unregisters and frees the group `gid`, whose last handle was dropped.
    fn remove_select_pool(&mut self, gid: BufGroupId) {
        let group = self.buffers.remove_select_pool(gid);

        // SAFETY: no handle is left, so no op can pick a buffer from it and no
        // `SelectBuf` holds one
        let _ = unsafe { self.ring.unregister_buf_ring(gid.as_raw()) };

        drop(group);
    }

    /// # Safety
    /// See [`Uring::register_fixed`].
    unsafe fn register_fixed(&mut self, ptr: NonNull<u8>, len: usize) -> Result<FixedSlot, Errno> {
        // a slot dropped since the last `wait` may be reusable already
        self.clean_dead();

        let index = self.buffers.next_fixed()?;
        let iov = iovec {
            iov_base: ptr.as_ptr().cast(),
            iov_len: len,
        };

        // SAFETY: guaranteed by the caller, and the slot is only cleared by
        // `Self::unregister_fixed` after the `FixedSlot` is dropped
        unsafe { self.ring.register_buffers_update(index.into(), &[iov])? };

        Ok(self.buffers.insert_fixed(index, &self.dead))
    }

    /// Clears and frees the fixed buffer slot `index`, whose [`FixedSlot`]
    /// was dropped.
    fn unregister_fixed(&mut self, index: u16) {
        const EMPTY: iovec = iovec {
            iov_base: ptr::null_mut(),
            iov_len: 0,
        };

        // SAFETY: an empty entry references no memory
        let _ = unsafe { self.ring.register_buffers_update(index.into(), &[EMPTY]) };
        self.buffers.remove_fixed(index);
    }

    /// Like [`Self::clean_dead`], but closes fds synchronously, since nothing
    /// will submit the closes anymore. Slots of the direct file and fixed
    /// buffer tables are left, since the tables are unregistered after.
    fn clean_dead_sync(&mut self) {
        self.dead.clone().drain_for_each(|item| match item {
            Dead::SelectGroup(gid) => self.remove_select_pool(gid),

            // SAFETY: nothing else owns the fd
            Dead::RawFd(fd) => unsafe { rustix::io::close(fd) },

            Dead::FixedSlot(_) | Dead::DirectFd(_) => {}
        });
    }
}

impl Drop for UringCore {
    fn drop(&mut self) {
        self.clean_dead_sync();
        let _ = self.ring.unregister_buffers();
        let _ = self.ring.unregister_files();
    }
}

impl Uring {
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
    pub fn is_done(&self) -> bool {
        self.core.borrow().comp.is_empty()
    }

    /// Enters the ring and waits for events.
    pub fn wait(&self) {
        self.core.borrow_mut().wait();
    }

    /// Attempts to shutdown the ring by cancelling all in-flight ops.
    pub fn shutdown(&self) {
        self.core.borrow_mut().shutdown();
    }

    /// Submits an SQE built by [`O::prep`] and creates a completion handler for it.
    /// Returns a `Key` which can be used to retrieve the result of the op.
    pub(crate) fn submit<U, O>(&self, op: &mut O, waker: Waker) -> Key
    where
        U: UringProxy,
        O: SingleOp<U>,
    {
        let mut core = self.core.borrow_mut();
        // SAFETY: guaranteed by the `SingleOp` impl
        let mut key = unsafe { core.comp.insert_single(waker) };
        core.prep(op, &mut key);
        key
    }

    /// Submits an SQE built by [`O::prep`] and creates a completion handler for it.
    /// Returns a `Key` which can be used to retrieve the results of the op.
    pub(crate) fn submit_multi<U, O>(&self, op: &mut O, waker: Waker) -> Key
    where
        U: UringProxy,
        O: MultiOp<U>,
    {
        let mut core = self.core.borrow_mut();
        let mut key = core.comp.insert_multi(waker);
        core.prep(op, &mut key);
        key
    }

    /// Submits an SQE built by `prep` without tracking it: a successful completion is
    /// skipped, a failed one ignored.
    ///
    /// # Safety
    /// Nothing waits for the completion, so the SQE must not reference any memory
    /// (beyond what the kernel copies while preparing it), nor select a buffer from
    /// a group, since the CQE carrying it is ignored.
    pub(crate) unsafe fn prep_detached<F>(&self, prep: F)
    where
        F: FnOnce(&mut Sqe),
    {
        // SAFETY: forwarded to the caller
        unsafe { self.core.borrow_mut().prep_detached(prep) }
    }

    pub(crate) fn update(&self, key: &Key, waker: &Waker) {
        self.core.borrow_mut().comp.update(key, waker);
    }

    pub(crate) fn result(&self, key: &Key) -> Option<CompletionResult> {
        self.core.borrow_mut().comp.result(key)
    }

    pub(crate) fn cancel(&self, key: &Key, handle: Cancellation, entry: bool) {
        self.core.borrow_mut().cancel(key, handle, entry);
    }

    pub(crate) fn create_select_pool(&self, count: u16, size: u32) -> Result<SelectPool, Errno> {
        self.core.borrow_mut().create_select_pool(count, size)
    }

    /// Registers `len` bytes at `ptr` in a free slot of the fixed buffer table.
    ///
    /// Fails with `ENXIO` if the ring has no table, `ENOBUFS` if every slot is
    /// taken, and with any error from the kernel (e.g. `EFAULT` for a `len`
    /// over 1 GiB).
    ///
    /// # Safety
    /// The memory must stay valid until the returned [`FixedSlot`] is dropped
    /// and every op that used it has completed.
    pub(crate) unsafe fn register_fixed(
        &self,
        ptr: NonNull<u8>,
        len: usize,
    ) -> Result<FixedSlot, Errno> {
        // SAFETY: guaranteed by the caller
        unsafe { self.core.borrow_mut().register_fixed(ptr, len) }
    }
}

enum Dead {
    SelectGroup(BufGroupId),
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

    pub(super) fn add_group_id(&self, gid: BufGroupId) {
        self.add(Dead::SelectGroup(gid))
    }

    pub(super) fn add_fixed_id(&self, id: u16) {
        self.add(Dead::FixedSlot(id))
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
