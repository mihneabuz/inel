use core::slice;
use std::{
    cell::Cell,
    marker::PhantomData,
    mem::ManuallyDrop,
    num::NonZeroU16,
    ops::Deref,
    pin::Pin,
    ptr::{self, NonNull},
    rc::Rc,
    task::{Context, Poll},
};

use allocator_api2::alloc::Allocator;
use rustix::io::Errno;

use crate::{
    managed::{
        UringProxy,
        cancellation::{Cancellation, RawCancel},
        completion::CompResult,
        group::{
            Fix, Fixed, Order, Ordered, UnFixed, UnOrdered, pool::BufOptions, variants::FixedSlot,
        },
        id::UringId,
        uring::DeadList,
    },
    sys::{IOU_PBUF_RING_INC, IoBufRing},
    utils::{BitSet, BufBlock, EpochSignal, Handle, HandleDrop},
};

/// How a [`SelectPool`] works: whether it is [`Fixed`] or [`UnFixed`],
/// [`Ordered`] or [`UnOrdered`] or incremental.
#[derive(Clone, Copy, Debug)]
pub struct SelectOptions<F: Fix = UnFixed, O: Order = UnOrdered> {
    incremental: bool,
    _pd: PhantomData<(F, O)>,
}

impl SelectOptions {
    #[must_use]
    pub const fn new() -> Self {
        Self {
            incremental: false,
            _pd: PhantomData,
        }
    }
}

impl Default for SelectOptions {
    fn default() -> Self {
        Self::new()
    }
}

impl<F: Fix, O: Order> SelectOptions<F, O> {
    /// Also registers the pool's memory in one slot of the fixed buffer table,
    /// so its buffers work with fixed ops.
    ///
    /// The registered memory is pinned and, unless the process has
    /// `CAP_IPC_LOCK`, counted against `RLIMIT_MEMLOCK`.
    #[must_use]
    pub const fn fixed(self) -> SelectOptions<Fixed, O> {
        SelectOptions {
            incremental: self.incremental,
            _pd: PhantomData,
        }
    }

    /// Puts buffers back in the ring in id order, see [`Ordered`].
    #[must_use]
    pub const fn ordered(self) -> SelectOptions<F, Ordered> {
        SelectOptions {
            incremental: self.incremental,
            _pd: PhantomData,
        }
    }

    /// Lets the kernel fill a buffer over several completions, instead of
    /// using a whole buffer for each. Needs Linux 6.12.
    #[must_use]
    pub const fn incremental(mut self) -> Self {
        self.incremental = true;
        self
    }

    const fn config(&self) -> BufRingConfig {
        BufRingConfig {
            ordered: O::ORDERED,
            incremental: self.incremental,
        }
    }
}

/// The runtime form of [`SelectOptions`].
#[derive(Clone, Copy, Debug)]
pub struct BufRingConfig {
    ordered: bool,
    incremental: bool,
}

impl BufRingConfig {
    /// The flags to register the ring with.
    pub const fn flags(self) -> u16 {
        if self.incremental {
            IOU_PBUF_RING_INC
        } else {
            0
        }
    }
}

/// A group of fixed-size buffers the kernel picks from when a buffer-select op runs.
/// Buffers are handed out as [`SelectBuf`]s and go back into the group when those
/// are dropped.
///
/// Cloning gives another handle to the same group, so it can be shared. Once every
/// handle to the group and every [`SelectBuf`] is dropped, the group is automatically
/// unregistered and freed.
///
/// Buffer-select ops are useful for networking scenarios where you don't want to keep
/// a buffer waiting for a slow connection, and instead pick one when it is ready to
/// receive the data.
///
/// A pool is [`UnFixed`] and [`UnOrdered`] unless built with [`Self::with_options`].
#[derive(Clone)]
pub struct SelectPool<F: Fix = UnFixed, O: Order = UnOrdered> {
    handle: Handle<BufRingGroup>,
    _pd: PhantomData<(F, O)>,
}

impl SelectPool {
    /// Allocates a group of `count` buffers of `size` bytes each, and registers
    /// it with the ring.
    ///
    /// Every buffer is aligned to the largest power of two dividing `size`, up
    /// to 64 bytes. Use [`Self::with_options`] for anything else.
    ///
    /// # Errors
    /// See [`Self::with_options`].
    pub fn new<U: UringProxy>(count: u16, size: u32, uring: &U) -> Result<Self, Errno> {
        Self::with_options(BufOptions::new(count, size), SelectOptions::new(), uring)
    }
}

impl<F: Fix, O: Order> SelectPool<F, O> {
    /// Allocates a group of buffers as described by `buf`, and registers it
    /// with the ring, working as described by `select`.
    ///
    /// # Errors
    /// - `EINVAL` if `count` or `size` is 0, `count` is above 32768 (the
    ///   largest buffer ring the kernel accepts), or the alignment is not a
    ///   power of two dividing `size`.
    /// - `ENOMEM` if the memory could not be allocated.
    /// - `ENXIO` if the ring already has the maximum of 65535 groups.
    /// - Anything the kernel returns when registering the buffer ring, e.g.
    ///   `EINVAL` for an incremental pool before Linux 6.12.
    ///
    /// And when fixed:
    /// - `EINVAL` if the pool is above 1 GiB in total (the largest buffer the
    ///   kernel registers).
    /// - `ENOMEM` if the kernel refuses to pin the memory (e.g. over
    ///   `RLIMIT_MEMLOCK`).
    /// - `ENXIO` if the ring has no fixed buffer table, or every slot in it is
    ///   taken.
    /// - Anything else the kernel returns when registering the buffer.
    pub fn with_options<U, A>(
        buf: BufOptions<A>,
        sel: SelectOptions<F, O>,
        uring: &U,
    ) -> Result<Self, Errno>
    where
        U: UringProxy,
        A: Allocator + 'static,
    {
        let block = buf.build_block()?;

        uring.with(|uring| {
            // SAFETY: the slot goes in the group with `block`, which frees the
            // memory only after the slot and every buffer are gone
            let fixed = unsafe { F::register(uring, &block)? };
            uring
                .make_buf_ring(block, fixed, sel.config())
                .map(Self::from_handle)
        })
    }

    /// The size of every buffer in the group.
    pub fn buf_size(&self) -> u32 {
        self.handle.block.size()
    }

    /// The number of total buffers in the group.
    pub fn buf_count(&self) -> u16 {
        self.handle.block.count()
    }

    /// A snapshot of how many buffers were put back in the group so far, to wait
    /// on with [`Self::recycled_since`].
    pub fn recycle_epoch(&self) -> RecycleEpoch {
        RecycleEpoch(self.handle.recycled.epoch())
    }

    /// Waits until a buffer is put back in the group after `epoch` was taken.
    ///
    /// Since the kernel picks the buffers, userspace can't know whether one is
    /// free, so this is meant for retrying after a buffer-select op fails with
    /// `ENOBUFS`.
    ///
    /// Each recycled buffer wakes one waiter, the oldest first. It doesn't
    /// reserve the buffer: another op may still pick it first, and the retry
    /// fails again. Dropping the future after it was woken passes the wakeup on.
    pub fn recycled_since(&self, epoch: RecycleEpoch) -> RecycledSince<F> {
        RecycledSince {
            pool: self.forget_order(),
            epoch: epoch.0,
            key: None,
        }
    }

    pub(crate) fn gid(&self) -> NonZeroU16 {
        self.handle.gid
    }

    pub(crate) fn matches(&self, uid: UringId) -> bool {
        self.handle.uid == uid
    }

    pub(crate) fn is_incremental(&self) -> bool {
        self.handle.incremental.is_some()
    }

    /// Takes the buffer a CQE reported, as a [`SelectBuf`] that recycles it
    /// when dropped.
    ///
    /// # Safety
    /// See [`SelectBuf::take`]: `bid`, `len` and `off` (from
    /// [`CompResult::offset`]) must come from a CQE of an op that selected from
    /// this group, and be taken only once per CQE.
    pub(crate) unsafe fn take_buf(self, bid: u16, len: u32, off: u32) -> SelectBuf<F> {
        // SAFETY: upheld by the caller
        unsafe { SelectBuf::take(self.handle, bid, len, off) }
    }

    /// Takes the buffers a bundle CQE reported, as a [`SelectBundle`].
    ///
    /// # Safety
    /// See [`SelectBundle::take`]: `bid`, `len` and `off` (from
    /// [`CompResult::offset`]) must come from a CQE of a bundle op that selected
    /// from this group, which must be [`Ordered`], and be taken only once per CQE.
    pub(crate) unsafe fn take_bundle(self, bid: u16, len: u32, off: u32) -> SelectBundle<F> {
        // SAFETY: upheld by the caller
        unsafe { SelectBundle::take(self.handle, bid, len, off) }
    }

    /// The same pool, for ops that work on any pool. The order only gates the
    /// bundle ops, the ring itself recycles as configured.
    pub(crate) fn forget_order(&self) -> SelectPool<F> {
        SelectPool::from_handle(self.handle.clone())
    }

    pub(crate) const fn from_handle(handle: Handle<BufRingGroup>) -> Self {
        Self {
            handle,
            _pd: PhantomData,
        }
    }

    pub(crate) fn into_cancel(self) -> Cancellation {
        self.handle.into()
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct RecycleEpoch(u32);

/// Future returned by [`SelectPool::recycled_since`].
#[must_use = "futures do nothing unless polled"]
pub struct RecycledSince<F: Fix = UnFixed> {
    pool: SelectPool<F>,
    epoch: u32,
    key: Option<u32>,
}

impl<F: Fix> Future for RecycledSince<F> {
    type Output = ();

    fn poll(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<()> {
        let this = self.get_mut();
        this.pool
            .handle
            .recycled
            .poll_since(this.epoch, &mut this.key, cx)
    }
}

impl<F: Fix> Drop for RecycledSince<F> {
    fn drop(&mut self) {
        self.pool.handle.recycled.cancel(&mut self.key);
    }
}

/// The buffers a bundle op received into: consecutive buffers of an
/// [`Ordered`] pool, filled in order, the first one from the offset where the
/// data starts.
///
/// Iterating takes them out as [`SelectBuf`]s, in order. The ones not taken go
/// back to the pool when the bundle is dropped.
pub struct SelectBundle<F: Fix = UnFixed> {
    handle: Handle<BufRingGroup>,
    count: u16,
    next: u16,
    off: u32,
    len: u32,
    _pd: PhantomData<F>,
}

impl<F: Fix> SelectBundle<F> {
    /// `len` bytes starting at `off` in buffer `bid`, spanning as many buffers
    /// as it takes, or none if `len` is 0. Holds one reference to each.
    ///
    /// # Safety
    /// Unless `len` is 0, the arguments must come from a bundle CQE of an
    /// [`Ordered`] group, taken once, as for [`SelectBuf::take`] for each buffer.
    unsafe fn take(handle: Handle<BufRingGroup>, bid: u16, len: u32, off: u32) -> Self {
        let count = (off + len).div_ceil(handle.block.size()) as u16;
        Self {
            handle,
            next: bid,
            off,
            len,
            count: if len == 0 { 0 } else { count },
            _pd: PhantomData,
        }
    }

    /// A bundle of no buffers, for a receive that got none.
    pub(crate) fn empty(pool: SelectPool<F>) -> Self {
        // SAFETY: a bundle of 0 bytes holds no buffers
        unsafe { Self::take(pool.handle, 0, 0, 0) }
    }

    /// The bytes left in the bundle.
    pub const fn len(&self) -> usize {
        self.len as usize
    }

    pub const fn is_empty(&self) -> bool {
        self.len == 0
    }
}

impl<F: Fix> Iterator for SelectBundle<F> {
    type Item = SelectBuf<F>;

    fn next(&mut self) -> Option<SelectBuf<F>> {
        if self.count == 0 {
            return None;
        }

        let len = self.len.min(self.handle.block.size() - self.off);
        // SAFETY: the bundle owns its `count` buffers from `next` on, and each
        // is taken once, as `next` moves past it. The slice ends within the
        // buffer and is the part of the bundle's data it holds.
        let buf = unsafe { SelectBuf::take(self.handle.clone(), self.next, len, self.off) };

        self.next = if self.next + 1 == self.handle.block.count() {
            0
        } else {
            self.next + 1
        };
        self.off = 0;
        self.len -= len;
        self.count -= 1;

        Some(buf)
    }

    fn size_hint(&self) -> (usize, Option<usize>) {
        (self.count as usize, Some(self.count as usize))
    }
}

impl<F: Fix> ExactSizeIterator for SelectBundle<F> {}

impl<F: Fix> Drop for SelectBundle<F> {
    fn drop(&mut self) {
        self.for_each(drop);
    }
}

/// A buffer returned by a buffer-select op.
///
/// Dropping the buffer will return it to the group, allowing it to be used
/// for another op. That makes it important to not hang on to them longer
/// than necessary.
pub struct SelectBuf<F: Fix = UnFixed> {
    handle: Handle<BufRingGroup>,
    ptr: NonNull<u8>,
    len: u32,
    bid: u16,
    fixed: F,
}

impl<F: Fix> SelectBuf<F> {
    /// The `len` bytes starting at `off` in buffer `bid`. Holds one reference
    /// to the buffer, released on drop.
    ///
    /// # Safety
    /// The arguments must come from a CQE of an op that selected from this
    /// group, and be taken only once per CQE and buffer, since dropping it
    /// recycles the buffer. The CQE ensures the bytes are written and in bounds.
    unsafe fn take(handle: Handle<BufRingGroup>, bid: u16, len: u32, off: u32) -> Self {
        debug_assert!(off + len <= handle.block.size());
        Self {
            // SAFETY: the caller ensures `bid` was picked from the group, so
            // it is in bounds, and `off` is within the buffer
            ptr: unsafe { handle.take_buf(bid, off) },
            fixed: F::from_fixed_slot(handle.slot),
            handle,
            len,
            bid,
        }
    }

    pub const fn as_ptr(&self) -> *const u8 {
        self.ptr.as_ptr()
    }

    pub(crate) fn into_cancel(self) -> Cancellation {
        Cancellation::from_raw_cancel(self)
    }

    pub(crate) fn matches(&self, uid: UringId) -> bool {
        self.handle.uid == uid
    }
}

impl SelectBuf<Fixed> {
    /// The fixed buffer table slot the group's memory is registered in.
    pub(crate) const fn fixed_slot(&self) -> u16 {
        self.fixed.slot()
    }
}

impl<F: Fix> Deref for SelectBuf<F> {
    type Target = [u8];

    fn deref(&self) -> &[u8] {
        // SAFETY: the buffer is ours until dropped, the memory stays allocated
        // while we hold the group, and its first `len` bytes were written
        unsafe { slice::from_raw_parts(self.ptr.as_ptr(), self.len as usize) }
    }
}

impl<F: Fix> Drop for SelectBuf<F> {
    fn drop(&mut self) {
        self.handle.recycle(self.bid);
    }
}

/// Keeps the group handle, so the buffer's memory and ring, and recycles the buffer
/// when the rebuilt value is dropped.
unsafe impl<F: Fix> RawCancel for SelectBuf<F> {
    fn into_raw(this: ManuallyDrop<Self>) -> (*mut (), usize) {
        // SAFETY: the handle is moved out only once, and `this` is never dropped
        let handle = unsafe { ptr::read(&this.handle) };
        (handle.into_raw().cast_mut().cast(), this.bid as usize)
    }

    unsafe fn drop_raw(ptr: *mut (), metadata: usize) {
        let handle: Handle<BufRingGroup> = unsafe { Handle::from_raw(ptr.cast()) };
        handle.recycle(metadata as u16);
    }
}

/// Underlying control block for a buffer group.
///
/// Contains both the memory pool for the buffers and also the buffer ring shared
/// with the kernel.
pub struct BufRingGroup {
    uid: UringId,
    gid: NonZeroU16,
    ring: IoBufRing,
    block: BufBlock,
    recycled: EpochSignal,
    dead: Rc<DeadList>,
    slot: Option<u16>,
    fixed: Cell<Option<FixedSlot>>,
    ordering: Option<Ordering>,
    incremental: Option<Incremental>,
}

impl BufRingGroup {
    /// Puts all the buffers of `block` in a new ring, which must have room for
    /// them (at most 32768). Does not register the ring with the kernel.
    pub(crate) fn new(
        uid: UringId,
        gid: NonZeroU16,
        block: BufBlock,
        dead: &Rc<DeadList>,
        slot: Option<FixedSlot>,
        config: BufRingConfig,
    ) -> Self {
        let count = block.count();

        let group = Self {
            uid,
            gid,
            ring: IoBufRing::new(count),
            block,
            recycled: EpochSignal::new(),
            dead: dead.clone(),
            slot: slot.as_ref().map(|reg| reg.slot()),
            fixed: Cell::new(slot),
            ordering: config.ordered.then(|| Ordering::new(count)),
            incremental: config.incremental.then(|| Incremental::new(count)),
        };

        for bid in 0..count {
            group.push(bid);
        }
        group.advance();

        group
    }

    pub(crate) const fn ring(&self) -> &IoBufRing {
        &self.ring
    }

    pub(crate) fn handle_incremental(&self, res: &CompResult) -> Option<u32> {
        let inc = self.incremental.as_ref()?;
        let bid = res.buffer_id()?;
        let len = u32::try_from(res.result()).unwrap_or(0);
        Some(inc.advance(&self.block, bid, len, res.has_buf_more()))
    }

    pub(crate) fn handle_lost(&self, res: &CompResult) {
        if let Some(bid) = res.buffer_id() {
            match u32::try_from(res.result()) {
                Ok(len) => self.recycle_bundle(bid, res.offset(), len),
                Err(_) => self.recycle(bid),
            }
        }
    }

    /// A pointer to byte `off` of buffer `bid`.
    ///
    /// It only computes the address: the caller decides what it may access,
    /// see [`SelectBuf::take`].
    ///
    /// # Safety
    /// `bid` must be below the buffer count, and `off` at most the buffer
    /// size, so the pointer stays within the block (or one past its end).
    const unsafe fn take_buf(&self, bid: u16, off: u32) -> NonNull<u8> {
        debug_assert!(off <= self.block.size());
        // SAFETY: `bid < count` and `off <= size`, so the result is within
        // the block's allocation, as is the start of the buffer
        unsafe { self.block.get_unchecked(bid).byte_add(off as usize) }
    }

    fn push(&self, bid: u16) {
        let buf = self.block.get(bid).expect("buffer id out of bounds");
        // SAFETY: the memory lives as long as the group, which stays
        // registered until it is freed
        unsafe { self.ring.add(bid, buf.as_ptr(), self.block.size()) };
    }

    fn advance(&self) {
        self.ring.advance();
        self.recycled.notify();
    }

    fn recycle(&self, bid: u16) {
        if self.incremental.as_ref().is_some_and(|inc| !inc.put(bid)) {
            return;
        }

        if let Some(order) = &self.ordering {
            if bid == order.next() {
                self.push(bid);
                order.run_while_free(bid, |next| {
                    self.push(next);
                });
                self.advance();
            } else {
                order.set_free(bid);
            }

            return;
        }

        self.push(bid);
        self.advance();
    }

    fn recycle_bundle(&self, bid: u16, off: u32, len: u32) {
        let count = self.block.count();
        let spanned = (off + len).div_ceil(self.block.size()).max(1);

        let mut next = bid;
        for _ in 0..spanned {
            self.recycle(next);
            next = if next + 1 == count { 0 } else { next + 1 };
        }
    }
}

impl HandleDrop for BufRingGroup {
    fn handle_drop(&self) {
        self.dead.add_group_id(self.gid);
        drop(self.fixed.take());
    }
}

/// Internal bookkeing to handle incremental completions.
struct Incremental {
    tracking: Box<[Cell<u32>]>,
    current: Cell<u16>,
    offset: Cell<u32>,
}

impl Incremental {
    fn new(count: u16) -> Self {
        Self {
            tracking: (0..count).map(|_| Cell::new(0)).collect(),
            current: Cell::new(u16::MAX),
            offset: Cell::new(0),
        }
    }

    fn get(&self, bid: u16) {
        self.tracking[bid as usize].update(|ref_cnt| ref_cnt + 1);
    }

    fn put(&self, bid: u16) -> bool {
        self.tracking[bid as usize].update(|ref_cnt| ref_cnt - 1);
        self.tracking[bid as usize].get() == 0
    }

    fn reset(&self) {
        self.current.set(u16::MAX);
        self.offset.set(0);
    }

    fn advance(&self, block: &BufBlock, bid: u16, len: u32, more: bool) -> u32 {
        let current = self.current.get();
        debug_assert!(current == u16::MAX || current == bid);

        let start = if current == bid { self.offset.get() } else { 0 };
        let (size, count) = (block.size(), block.count());
        let (mut next, mut off, mut rem) = (bid, start, len);

        loop {
            self.get(next);

            let used = rem.min(size - off);
            rem -= used;

            if rem == 0 {
                match (more, self.current.get() == next) {
                    (true, true) => self.offset.set(off + used),
                    (true, false) => {
                        // the kernel's ref
                        self.get(next);
                        self.current.set(next);
                        self.offset.set(off + used);
                    }
                    (false, true) => {
                        // the kernel's ref ends, and the completion holds one
                        self.put(next);
                        self.reset();
                    }
                    (false, false) => {}
                }

                return start;
            }

            // a full buffer in the middle of a bundle
            if self.current.get() == next {
                self.put(next);
                self.reset();
            }

            next = if next + 1 == count { 0 } else { next + 1 };
            off = 0;
        }
    }
}

/// Internal bookkeping to ensure buffers are posted to the ring in bid order.
struct Ordering {
    free: BitSet,
    next: Cell<u16>,
    count: u16,
}

impl Ordering {
    fn new(count: u16) -> Self {
        Self {
            free: BitSet::new(count),
            next: Cell::new(0),
            count,
        }
    }

    const fn next(&self) -> u16 {
        self.next.get()
    }

    fn set_free(&self, bid: u16) {
        self.free.set(bid);
    }

    fn run_while_free<F>(&self, bid: u16, mut f: F)
    where
        F: FnMut(u16),
    {
        let mut next = if bid + 1 == self.count { 0 } else { bid + 1 };
        while self.free.take(next) {
            f(next);
            next = if next + 1 == self.count { 0 } else { next + 1 };
        }

        self.next.set(next);
    }
}
