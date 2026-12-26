use core::{
    mem::MaybeUninit,
    pin::Pin,
    ptr, slice,
    task::{Context, Poll},
};
use std::{
    cell::Cell,
    marker::PhantomData,
    mem::ManuallyDrop,
    num::NonZeroU16,
    ops::{Deref, DerefMut},
    ptr::NonNull,
    rc::Rc,
};

use allocator_api2::alloc::{Allocator, Global};
use rustix::{io::Errno, io_uring::iovec};

use crate::{
    managed::{
        UringProxy,
        cancellation::{Cancellation, RawCancel},
        completion::CompletionResult,
        id::UringId,
        uring::DeadList,
    },
    sys::{IoBufRing, IoUring},
    utils::{BufBlock, EpochSignal, FreeListBlock, Handle, HandleDrop, Owner, Slab, Slots},
};

mod private {
    pub trait Sealed {}
}

/// Whether a pool's memory is also registered in the fixed buffer table, so its
/// buffers can be used by fixed ops: [`UnFixed`] or [`Fixed`].
///
/// Sealed, since fixed ops trust the slot a [`Fixed`] carries.
pub trait Fix: private::Sealed + Copy + Unpin {
    /// What the pool owns for the registration, released when the pool is freed.
    type Reg;

    fn from_reg(reg: &Self::Reg) -> Self;
    fn from_fixed_slot(slot: Option<u16>) -> Self;

    fn matches(reg: &Self::Reg, uid: UringId) -> bool;
}

/// The pool is not registered, its buffers only work with regular ops.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
pub struct UnFixed;

impl private::Sealed for UnFixed {}

impl Fix for UnFixed {
    type Reg = ();

    fn from_reg(_reg: &Self::Reg) -> Self {
        Self
    }

    fn from_fixed_slot(_slot: Option<u16>) -> Self {
        Self
    }

    fn matches(_reg: &(), _uid: UringId) -> bool {
        true
    }
}

/// The pool is registered in the fixed buffer table slot it holds, so its
/// buffers also work with fixed ops.
///
/// Only the crate creates these, so the slot is always the pool's.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Fixed(u16);

impl private::Sealed for Fixed {}

impl Fixed {
    pub(crate) const fn slot(self) -> u16 {
        self.0
    }
}

/// A taken slot of the fixed buffer table, queued on the dead list to be cleared
/// and freed when dropped.
#[derive(Debug)]
pub struct FixedSlot {
    slot: u16,
    uid: UringId,
    dead: Rc<DeadList>,
}

impl Drop for FixedSlot {
    fn drop(&mut self) {
        self.dead.add_fixed_slot(self.slot);
    }
}

impl Fix for Fixed {
    type Reg = FixedSlot;

    fn from_reg(reg: &Self::Reg) -> Self {
        Self(reg.slot)
    }

    fn from_fixed_slot(slot: Option<u16>) -> Self {
        Self(slot.expect("fixed slot missing"))
    }

    fn matches(reg: &FixedSlot, uid: UringId) -> bool {
        reg.uid == uid
    }
}

/// The alignment of the pools' buffers when none is given: the largest power of
/// two dividing `size`, up to a cache line.
fn default_align(size: u32) -> usize {
    1 << size.trailing_zeros().min(6)
}

/// Allocates the memory of a select pool.
fn select_block<A: Allocator + 'static>(
    count: u16,
    size: u32,
    align: usize,
    alloc: A,
) -> Result<BufBlock, Errno> {
    // the ring is rounded up to a power of two, and the kernel takes at most
    // 32768 entries
    if count > 1 << 15 {
        return Err(Errno::INVAL);
    }

    BufBlock::new_in(count, size, align, alloc)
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
#[derive(Clone)]
pub struct SelectPool<F: Fix = UnFixed> {
    handle: Handle<RingBufGroup>,
    _pd: PhantomData<F>,
}

impl SelectPool {
    /// Allocates a group of `count` buffers of `size` bytes each, and registers
    /// it with the ring.
    ///
    /// Every buffer is aligned to the largest power of two dividing `size`, up
    /// to 64 bytes. Use [`Self::with_align_in`] for a stricter alignment.
    ///
    /// # Errors
    /// - `EINVAL` if `count` or `size` is 0, or `count` is above 32768 (the
    ///   largest buffer ring the kernel accepts).
    /// - `ENOMEM` if the memory could not be allocated.
    /// - `ENXIO` if the ring already has the maximum of 65535 groups.
    /// - Anything the kernel returns when registering the buffer ring.
    pub fn new<U: UringProxy>(count: u16, size: u32, uring: &U) -> Result<Self, Errno> {
        Self::new_in(count, size, uring, Global)
    }

    /// Like [`Self::new`], but allocates the buffers with `alloc`.
    ///
    /// # Errors
    /// See [`Self::new`].
    pub fn new_in<U, A>(count: u16, size: u32, uring: &U, alloc: A) -> Result<Self, Errno>
    where
        U: UringProxy,
        A: Allocator + 'static,
    {
        Self::with_align_in(count, size, default_align(size), uring, alloc)
    }

    /// Like [`Self::new_in`], but every buffer is aligned to `align`.
    ///
    /// # Errors
    /// Same as [`Self::new`], and `EINVAL` if `align` is not a power of two or
    /// `size` is not a multiple of it.
    pub fn with_align_in<U, A>(
        count: u16,
        size: u32,
        align: usize,
        uring: &U,
        alloc: A,
    ) -> Result<Self, Errno>
    where
        U: UringProxy,
        A: Allocator + 'static,
    {
        let block = select_block(count, size, align, alloc)?;
        uring.with(|uring| uring.make_select_pool(block))
    }
}

impl SelectPool<Fixed> {
    /// Like [`SelectPool::new`], but the group's memory is also registered in
    /// one slot of the fixed buffer table, so its buffers can be used by fixed
    /// ops.
    ///
    /// The registered memory is pinned and, unless the process has
    /// `CAP_IPC_LOCK`, counted against `RLIMIT_MEMLOCK`.
    ///
    /// # Errors
    /// Same as [`SelectPool::new`], and:
    /// - `EINVAL` if the group is above 1 GiB in total (the largest buffer the
    ///   kernel registers).
    /// - `ENOMEM` if the kernel refuses to pin the memory (e.g. over
    ///   `RLIMIT_MEMLOCK`).
    /// - `ENXIO` if the ring has no fixed buffer table, or every slot in it is
    ///   taken.
    /// - Anything else the kernel returns when registering the buffer.
    pub fn new_fixed<U: UringProxy>(count: u16, size: u32, uring: &U) -> Result<Self, Errno> {
        Self::new_fixed_in(count, size, uring, Global)
    }

    /// Like [`Self::new_fixed`], but allocates the buffers with `alloc`.
    ///
    /// # Errors
    /// See [`Self::new_fixed`].
    pub fn new_fixed_in<U, A>(count: u16, size: u32, uring: &U, alloc: A) -> Result<Self, Errno>
    where
        U: UringProxy,
        A: Allocator + 'static,
    {
        Self::with_align_fixed_in(count, size, default_align(size), uring, alloc)
    }

    /// Like [`Self::new_fixed_in`], but every buffer is aligned to `align`.
    ///
    /// # Errors
    /// Same as [`Self::new_fixed`], and `EINVAL` if `align` is not a power of
    /// two or `size` is not a multiple of it.
    pub fn with_align_fixed_in<U, A>(
        count: u16,
        size: u32,
        align: usize,
        uring: &U,
        alloc: A,
    ) -> Result<Self, Errno>
    where
        U: UringProxy,
        A: Allocator + 'static,
    {
        // the kernel rejects larger buffers, with a misleading EFAULT
        if u64::from(count) * u64::from(size) > 1 << 30 {
            return Err(Errno::INVAL);
        }

        let block = select_block(count, size, align, alloc)?;
        uring.with(|uring| uring.make_select_pool_fixed(block))
    }
}

impl<F: Fix> SelectPool<F> {
    const fn from_handle(handle: Handle<RingBufGroup>) -> Self {
        Self {
            handle,
            _pd: PhantomData,
        }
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
            pool: self.clone(),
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

    /// # Safety
    /// `bid` must come from a CQE of an op that selected from this group, and
    /// be taken only once per CQE. `len` must be at most [`Self::buf_size`],
    /// and the first `len` bytes must be initialized.
    pub(crate) unsafe fn take(self, bid: u16, len: u32) -> SelectBuf<F> {
        SelectBuf {
            ptr: self.handle.buf(bid),
            fixed: F::from_fixed_slot(self.handle.slot),
            handle: self.handle,
            len,
            bid,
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

/// A buffer returned by a buffer-select op.
///
/// Dropping the buffer will return it to the group, allowing it to be used
/// for another op. That makes it important to not hang on to them longer
/// than necessary.
pub struct SelectBuf<F: Fix = UnFixed> {
    handle: Handle<RingBufGroup>,
    ptr: NonNull<u8>,
    len: u32,
    bid: u16,
    fixed: F,
}

impl<F: Fix> SelectBuf<F> {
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
        let handle: Handle<RingBufGroup> = unsafe { Handle::from_raw(ptr.cast()) };
        handle.recycle(metadata as u16);
    }
}

/// Underlying control block for a buffer group.
///
/// Contains both the memory pool for the buffers and also the buffer ring shared
/// with the kernel.
pub struct RingBufGroup {
    uid: UringId,
    block: BufBlock,
    ring: IoBufRing,
    recycled: EpochSignal,
    gid: NonZeroU16,
    slot: Option<u16>,
    fixed: Cell<Option<FixedSlot>>,
    dead: Rc<DeadList>,
}

impl RingBufGroup {
    /// Puts all the buffers of `block` in a new ring, which must have room for
    /// them (at most 32768). Does not register the ring with the kernel.
    fn new(
        gid: NonZeroU16,
        block: BufBlock,
        dead: &Rc<DeadList>,
        uid: UringId,
        slot: Option<FixedSlot>,
    ) -> Self {
        let count = block.count();

        let group = Self {
            uid,
            gid,
            ring: IoBufRing::new(count),
            recycled: EpochSignal::new(),
            block,
            slot: slot.as_ref().map(|reg| reg.slot),
            fixed: Cell::new(slot),
            dead: dead.clone(),
        };

        for bid in 0..count {
            group.recycle(bid);
        }

        group
    }

    const fn buf(&self, bid: u16) -> NonNull<u8> {
        unsafe { self.block.get_unchecked(bid) }
    }

    fn recycle(&self, bid: u16) {
        let buf = self.block.get(bid).expect("buffer id out of bounds");
        // SAFETY: the memory lives as long as the group, which stays
        // registered until it is freed
        unsafe { self.ring.add(bid, buf.as_ptr(), self.block.size()) };
        self.ring.advance();
        self.recycled.notify();
    }
}

impl HandleDrop for RingBufGroup {
    fn handle_drop(&self) {
        self.dead.add_group_id(self.gid);
        drop(self.fixed.take());
    }
}

/// Underlying control block for a [`GroupPool`]: the buffers' memory with its
/// free list, and the registration when fixed.
pub struct BufGroup<F: Fix = UnFixed> {
    inner: FreeListBlock,
    reg: F::Reg,
}

impl BufGroup {
    pub(crate) fn new(block: BufBlock) -> Result<Self, Errno> {
        Self::from_reg(block, ())
    }
}

impl BufGroup<Fixed> {
    /// `slot` must have the memory of `block` registered in it.
    pub(crate) fn new_fixed(block: BufBlock, slot: FixedSlot) -> Result<Self, Errno> {
        Self::from_reg(block, slot)
    }
}

impl<F: Fix> BufGroup<F> {
    fn from_reg(block: BufBlock, reg: F::Reg) -> Result<Self, Errno> {
        FreeListBlock::wrap(block).map(|inner| Self { inner, reg })
    }

    fn matches(&self, uid: UringId) -> bool {
        F::matches(&self.reg, uid)
    }
}

/// A pool of fixed-size buffers, handed out as [`GroupBuf`]s that go back to the
/// pool when dropped.
///
/// Unlike a [`SelectPool`], userspace picks the buffers, so they can be filled
/// before an op (e.g. for writes). A plain pool isn't tied to a ring. A fixed one
/// ([`Self::new_fixed`]) is also registered in one slot of the fixed buffer table,
/// so its buffers work with fixed ops, which skip mapping the buffer on every op.
///
/// Cloning gives another handle to the same pool. Once every handle and every
/// [`GroupBuf`] is dropped, the memory is freed (and the slot cleared).
#[derive(Clone)]
pub struct GroupPool<F: Fix = UnFixed> {
    block: Rc<BufGroup<F>>,
}

impl GroupPool {
    /// Allocates a pool of `count` buffers of `size` bytes each.
    ///
    /// Every buffer is aligned to the largest power of two dividing `size`, up
    /// to 64 bytes. Use [`Self::with_align_in`] for a stricter alignment (e.g.
    /// 512 or 4096 for `O_DIRECT`).
    ///
    /// # Errors
    /// - `EINVAL` if `count` is 0, or `size` is 0 or odd (a free buffer holds
    ///   the 2-byte link of the free list).
    /// - `ENOMEM` if the memory could not be allocated.
    pub fn new(count: u16, size: u32) -> Result<Self, Errno> {
        Self::new_in(count, size, Global)
    }

    /// Like [`Self::new`], but allocates the buffers with `alloc`.
    ///
    /// # Errors
    /// See [`Self::new`].
    pub fn new_in<A: Allocator + 'static>(count: u16, size: u32, alloc: A) -> Result<Self, Errno> {
        Self::with_align_in(count, size, default_align(size), alloc)
    }

    /// Like [`Self::new_in`], but every buffer is aligned to `align`.
    ///
    /// # Errors
    /// Same as [`Self::new`], and `EINVAL` if `align` is below 2 or not a power
    /// of two, or `size` is not a multiple of it.
    pub fn with_align_in<A: Allocator + 'static>(
        count: u16,
        size: u32,
        align: usize,
        alloc: A,
    ) -> Result<Self, Errno> {
        let block = BufBlock::new_in(count, size, align, alloc)?;
        Ok(Self {
            block: Rc::new(BufGroup::new(block)?),
        })
    }
}

impl GroupPool<Fixed> {
    /// Like [`GroupPool::new`], but the pool's memory is also registered in one
    /// slot of the fixed buffer table of `uring`, so the ring must be built with
    /// [`UringOptions::with_fixed_buffers`](crate::managed::UringOptions::with_fixed_buffers).
    ///
    /// The registered memory is pinned and, unless the process has
    /// `CAP_IPC_LOCK`, counted against `RLIMIT_MEMLOCK`.
    ///
    /// # Errors
    /// - `EINVAL` if `count` is 0, `size` is 0 or odd, or the pool is above
    ///   1 GiB in total (the largest buffer the kernel registers).
    /// - `ENOMEM` if the memory could not be allocated, or the kernel refuses
    ///   to pin it (e.g. over `RLIMIT_MEMLOCK`).
    /// - `ENXIO` if the ring has no fixed buffer table, or every slot in it is
    ///   taken.
    /// - Anything else the kernel returns when registering the buffer.
    pub fn new_fixed<U: UringProxy>(count: u16, size: u32, uring: &U) -> Result<Self, Errno> {
        Self::new_fixed_in(count, size, uring, Global)
    }

    /// Like [`Self::new_fixed`], but allocates the buffers with `alloc`.
    ///
    /// # Errors
    /// See [`Self::new_fixed`].
    pub fn new_fixed_in<U, A>(count: u16, size: u32, uring: &U, alloc: A) -> Result<Self, Errno>
    where
        U: UringProxy,
        A: Allocator + 'static,
    {
        Self::with_align_fixed_in(count, size, default_align(size), uring, alloc)
    }

    /// Like [`Self::new_fixed_in`], but every buffer is aligned to `align`.
    ///
    /// # Errors
    /// Same as [`Self::new_fixed`], and `EINVAL` if `align` is below 2 or not
    /// a power of two, or `size` is not a multiple of it.
    pub fn with_align_fixed_in<U, A>(
        count: u16,
        size: u32,
        align: usize,
        uring: &U,
        alloc: A,
    ) -> Result<Self, Errno>
    where
        U: UringProxy,
        A: Allocator + 'static,
    {
        // the kernel rejects larger buffers, with a misleading EFAULT
        if u64::from(count) * u64::from(size) > 1 << 30 {
            return Err(Errno::INVAL);
        }

        let block = BufBlock::new_in(count, size, align, alloc)?;
        uring.with(|uring| uring.make_group_pool_fixed(block))
    }
}

impl<F: Fix> GroupPool<F> {
    /// The size of every buffer in the group.
    pub fn buf_size(&self) -> u32 {
        self.block.inner.size()
    }

    /// The number of total buffers in the group.
    pub fn buf_count(&self) -> u16 {
        self.block.inner.count()
    }

    /// Takes a free buffer out of the pool, or `None` if all are in use.
    ///
    /// The most recently returned buffer comes out first, since it is the most
    /// likely to still be in the cache.
    pub fn try_take(&self) -> Option<GroupBuf<F>> {
        self.block
            .inner
            .pop()
            .map(|(ptr, bid)| GroupBuf::take(&self.block, ptr, bid))
    }

    /// Takes a free buffer out of the pool, waiting for one to be returned if
    /// all are in use.
    ///
    /// Waiters are served in order: a returned buffer is handed to the oldest
    /// one directly, so it can't be taken by [`Self::try_take`] in between.
    /// Dropping the future gives up its place, and passes on a buffer it was
    /// handed but didn't get to return.
    pub fn take(&self) -> TakeGroupBuf<F> {
        TakeGroupBuf {
            block: self.block.clone(),
            key: None,
        }
    }
}

/// Future returned by [`GroupPool::take`].
#[must_use = "futures do nothing unless polled"]
pub struct TakeGroupBuf<F: Fix = UnFixed> {
    block: Rc<BufGroup<F>>,
    key: Option<u32>,
}

impl<F: Fix> Future for TakeGroupBuf<F> {
    type Output = GroupBuf<F>;

    fn poll(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<GroupBuf<F>> {
        let this = self.get_mut();
        this.block
            .inner
            .poll_take(&mut this.key, cx)
            .map(|(ptr, bid)| GroupBuf::take(&this.block, ptr, bid))
    }
}

impl<F: Fix> Drop for TakeGroupBuf<F> {
    fn drop(&mut self) {
        self.block.inner.cancel_take(&mut self.key);
    }
}

/// A single buffer registered in the fixed buffer table, see [`FixedBuf::new`].
pub type FixedBuf = GroupBuf<Fixed>;

/// A buffer taken from a [`GroupPool`], which goes back to the pool on drop.
///
/// It works like a `Vec<u8>` with a fixed capacity of the pool's buffer size,
/// that never reallocates: writes send `[0..len)`, and reads fill the whole
/// buffer and set `len` to the number of bytes read.
pub struct GroupBuf<F: Fix = UnFixed> {
    block: Rc<BufGroup<F>>,
    ptr: NonNull<u8>,
    len: u32,
    cap: u32,
    bid: u16,
    fixed: F,
}

impl<F: Fix> GroupBuf<F> {
    fn take(block: &Rc<BufGroup<F>>, ptr: NonNull<u8>, bid: u16) -> Self {
        Self {
            block: block.clone(),
            ptr,
            len: 0,
            cap: block.inner.size(),
            bid,
            fixed: F::from_reg(&block.reg),
        }
    }

    pub(crate) fn matches(&self, uid: UringId) -> bool {
        self.block.matches(uid)
    }
}

impl<F: Fix> Deref for GroupBuf<F> {
    type Target = [u8];

    fn deref(&self) -> &[u8] {
        // SAFETY: the buffer is ours until dropped, and its first `len` bytes
        // are initialized
        unsafe { slice::from_raw_parts(self.ptr.as_ptr(), self.len as usize) }
    }
}

impl<F: Fix> DerefMut for GroupBuf<F> {
    fn deref_mut(&mut self) -> &mut Self::Target {
        // SAFETY: as in `deref`, and we hold it mutably
        unsafe { slice::from_raw_parts_mut(self.ptr.as_ptr(), self.len as usize) }
    }
}

impl GroupBuf<Fixed> {
    /// Allocates and registers a single buffer of `size` bytes. It takes a whole slot
    /// of the fixed buffer table, so prefer a [`GroupPool`] for many buffers.
    ///
    /// The buffer is aligned like the ones of [`GroupPool::new`]. Use
    /// [`Self::with_align_in`] for a stricter alignment.
    ///
    /// # Errors
    /// See [`GroupPool::new_fixed`].
    pub fn new<U: UringProxy>(size: u32, uring: &U) -> Result<Self, Errno> {
        Self::new_in(size, uring, Global)
    }

    /// Like [`Self::new`], but allocates the buffer with `alloc`.
    ///
    /// # Errors
    /// See [`GroupPool::new_fixed`].
    pub fn new_in<U, A>(size: u32, uring: &U, alloc: A) -> Result<Self, Errno>
    where
        U: UringProxy,
        A: Allocator + 'static,
    {
        Self::with_align_in(size, default_align(size), uring, alloc)
    }

    /// Like [`Self::new_in`], but the buffer is aligned to `align`.
    ///
    /// # Errors
    /// See [`GroupPool::with_align_fixed_in`].
    pub fn with_align_in<U, A>(size: u32, align: usize, uring: &U, alloc: A) -> Result<Self, Errno>
    where
        U: UringProxy,
        A: Allocator + 'static,
    {
        GroupPool::with_align_fixed_in(1, size, align, uring, alloc)?
            .try_take()
            .ok_or(Errno::NXIO)
    }

    /// The fixed buffer table slot the pool's memory is registered in.
    pub(crate) const fn fixed_slot(&self) -> u16 {
        self.fixed.slot()
    }
}

impl<F: Fix> GroupBuf<F> {
    /// The start of the buffer.
    pub const fn as_ptr(&self) -> *const u8 {
        self.ptr.as_ptr()
    }

    /// The start of the buffer, for writing. Taking `&self` is fine since
    /// this only hands out a raw pointer: the buffer is owned by the lease and
    /// never behind a reference while it is in flight.
    pub const fn as_ptr_mut(&self) -> *mut u8 {
        self.ptr.as_ptr()
    }

    /// The number of initialized bytes.
    pub const fn len(&self) -> usize {
        self.len as usize
    }

    pub const fn is_empty(&self) -> bool {
        self.len == 0
    }

    /// The size of the buffer, which is the pool's buffer size.
    pub const fn capacity(&self) -> usize {
        self.cap as usize
    }

    /// The uninitialized rest of the buffer, after `len`.
    pub const fn spare_capacity_mut(&mut self) -> &mut [MaybeUninit<u8>] {
        let len = self.len as usize;
        // SAFETY: the buffer is ours until dropped, and `len <= capacity`
        unsafe {
            slice::from_raw_parts_mut(self.ptr.as_ptr().add(len).cast(), self.capacity() - len)
        }
    }

    /// # Safety
    /// `len` must be at most [`Self::capacity`], and the first `len` bytes
    /// must be initialized.
    pub unsafe fn set_len(&mut self, len: usize) {
        debug_assert!(len <= self.capacity());
        self.len = len as u32;
    }

    /// Appends `data` after the initialized bytes.
    ///
    /// # Panics
    /// If `data` does not fit in the rest of the buffer.
    pub fn extend_from_slice(&mut self, data: &[u8]) {
        let spare = self.spare_capacity_mut();
        assert!(data.len() <= spare.len(), "data does not fit in the buffer");
        // SAFETY: `[u8]` and `[MaybeUninit<u8>]` have the same layout
        spare[..data.len()].copy_from_slice(unsafe { &*(data as *const [u8] as *const _) });
        self.len += data.len() as u32;
    }

    pub const fn clear(&mut self) {
        self.len = 0;
    }

    pub(crate) fn into_cancel(self) -> Cancellation {
        Cancellation::from_raw_cancel(self)
    }
}

/// Keeps the block, so the buffer's memory and slot, and gives the buffer back to
/// the pool when the rebuilt value is dropped.
unsafe impl<F: Fix> RawCancel for GroupBuf<F> {
    fn into_raw(this: ManuallyDrop<Self>) -> (*mut (), usize) {
        // SAFETY: the block is moved out only once, and `this` is never dropped
        let block = unsafe { ptr::read(&this.block) };
        (Rc::into_raw(block).cast_mut().cast(), this.bid as usize)
    }

    unsafe fn drop_raw(ptr: *mut (), metadata: usize) {
        let block: Rc<BufGroup<F>> = unsafe { Rc::from_raw(ptr.cast()) };
        block.inner.release(metadata as u16);
    }
}

impl<F: Fix> Drop for GroupBuf<F> {
    fn drop(&mut self) {
        self.block.inner.release(self.bid);
    }
}

/// Registry of active buffer groups and fixed buffer slots.
///
/// Handles registering and unregistering these resources with the kernel
///
/// For buffer groups, the slab is keyed by the gid and contains the [`Owner`] handle,
/// while users will get a regular [`Handle`]. While any user handles are still alive,
/// trying to remove the buffer group from the manager will panic, and dropping the
/// manager will leak the groups.
///
/// For fixed slots, we only use a slot allocator to keep track of used ids.
pub struct BufManager {
    groups: Slab<Owner<RingBufGroup>>,
    fixed: Slots,
}

impl BufManager {
    /// `fixed_max` is the size of the fixed buffer table registered on the ring.
    pub const fn new(fixed_max: u32) -> Self {
        Self {
            groups: Slab::new(),
            fixed: Slots::with_max(fixed_max as u16),
        }
    }

    const fn slot_from_gid(gid: NonZeroU16) -> u32 {
        gid.get() as u32 - 1
    }

    fn gid_from_slot(slot: u32) -> Option<NonZeroU16> {
        u16::try_from(slot + 1).ok().and_then(NonZeroU16::new)
    }

    fn make_ring_buf_group(
        &mut self,
        block: BufBlock,
        ring: &IoUring,
        dead: &Rc<DeadList>,
        uid: UringId,
        fixed: Option<FixedSlot>,
    ) -> Result<Handle<RingBufGroup>, Errno> {
        let entry = self.groups.vacant_entry();

        let gid = Self::gid_from_slot(entry.key()).ok_or(Errno::NXIO)?;
        let group = RingBufGroup::new(gid, block, dead, uid, fixed);

        unsafe {
            ring.register_buf_ring(&group.ring, gid.get(), 0)?;
        }

        let handle = entry.insert(Owner::new(group)).new_handle();

        Ok(handle)
    }

    fn register_block(
        &mut self,
        block: &BufBlock,
        ring: &IoUring,
        dead: &Rc<DeadList>,
        uid: UringId,
    ) -> Result<FixedSlot, Errno> {
        let slot = self.fixed.get().ok_or(Errno::NXIO)?;

        // built first, so the slot is queued to be released if registering fails
        let reg = FixedSlot {
            slot,
            dead: dead.clone(),
            uid,
        };

        let iov = iovec {
            iov_base: block.as_ptr().as_ptr().cast(),
            iov_len: block.len(),
        };

        // SAFETY: the caller puts `block` and the returned `FixedSlot` in the same
        // group, so the memory is only freed with the group, after every buffer
        // (and so every op using one) is gone. The slot is cleared once the
        // `FixedSlot` drops, and until then nothing else is registered in it.
        unsafe {
            let _ = ring.register_buffers_update(slot as u32, &[iov])?;
        }

        Ok(reg)
    }

    /// Creates a new buffer group, registers it in the `ring`, and returns a user handle
    /// to it in the form of a [`SelectPool`]. When all user handles are dropped, the gid
    /// of the group will be pushed to the `dead` list, and the group can be unregistered
    /// and freed with [`Self::remove_select_pool`].
    ///
    /// `block` must have at most 32768 buffers.
    ///
    /// Fails with `ENXIO` if all 65535 gids are in use, or with whatever the kernel
    /// returns when registering.
    pub fn make_select_pool(
        &mut self,
        block: BufBlock,
        ring: &IoUring,
        dead: &Rc<DeadList>,
        uid: UringId,
    ) -> Result<SelectPool, Errno> {
        let handle = self.make_ring_buf_group(block, ring, dead, uid, None)?;
        Ok(SelectPool::from_handle(handle))
    }

    pub fn make_select_pool_fixed(
        &mut self,
        block: BufBlock,
        ring: &IoUring,
        dead: &Rc<DeadList>,
        uid: UringId,
    ) -> Result<SelectPool<Fixed>, Errno> {
        let slot = self.register_block(&block, ring, dead, uid)?;
        let handle = self.make_ring_buf_group(block, ring, dead, uid, Some(slot))?;
        Ok(SelectPool::from_handle(handle))
    }

    /// Takes a free slot of the fixed buffer table, registers `block` in it as
    /// one buffer, and returns a [`GroupPool`] handing out its buffers. When the
    /// pool and all its buffers are dropped, the slot is pushed to the `dead`
    /// list, and can be cleared and freed with [`Self::unregister_fixed_slot`].
    ///
    /// `block` must be at most 1 GiB.
    ///
    /// Fails with `ENXIO` if there is no free slot, or with whatever the kernel
    /// returns when registering.
    pub fn make_group_pool_fixed(
        &mut self,
        block: BufBlock,
        ring: &IoUring,
        dead: &Rc<DeadList>,
        uid: UringId,
    ) -> Result<GroupPool<Fixed>, Errno> {
        let slot = self.register_block(&block, ring, dead, uid)?;

        Ok(GroupPool {
            block: Rc::new(BufGroup::new_fixed(block, slot)?),
        })
    }

    /// Puts the buffer of a result nobody will read back in the ring.
    #[cold]
    pub fn handle_lost(&mut self, gid: NonZeroU16, result: &CompletionResult) {
        let slot = Self::slot_from_gid(gid);
        if let (Some(group), Some(bid)) = (self.groups.get_mut(slot), result.buffer_id()) {
            group.recycle(bid);
        }
    }

    /// Attempts to remove and unregister the buffer group with `gid`.
    ///
    /// This should only be called after the `gid` is posted to the dead list which was
    /// passed in to the [`Self::make_select_pool`].
    ///
    /// Panics if the buffer groups still has user handles alive.
    pub fn remove_select_pool(&mut self, gid: NonZeroU16, ring: &IoUring) {
        let group = self
            .groups
            .remove(Self::slot_from_gid(gid))
            .into_inner()
            .expect("removed buffer group with active handles");

        let _ = unsafe { ring.unregister_buf_ring(gid.get()) };

        drop(group);
    }

    /// Clears fixed buffer `slot` and frees it for another pool.
    ///
    /// This should only be called after the slot is posted to the dead list which was
    /// passed in to [`Self::make_group_pool_fixed`] or [`Self::make_select_pool_fixed`].
    pub fn unregister_fixed_slot(&mut self, slot: u16, ring: &IoUring) {
        const EMPTY: iovec = iovec {
            iov_base: ptr::null_mut(),
            iov_len: 0,
        };

        // SAFETY: an empty entry references no memory
        unsafe {
            let _ = ring.register_buffers_update(slot as u32, &[EMPTY]);
        }

        self.fixed.release(slot);
    }
}
