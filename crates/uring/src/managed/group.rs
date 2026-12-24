use core::{
    mem::MaybeUninit,
    pin::Pin,
    ptr, slice,
    task::{Context, Poll},
};
use std::{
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
        cancellation::{Cancellation, Reconstruct},
        completion::CompletionResult,
        id::UringId,
        uring::DeadList,
    },
    sys::{IoBufRing, IoUring},
    utils::{BufBlock, EpochSignal, FreeListBlock, Handle, HandleDrop, Owner, Slab, Slots},
};

/// The alignment of the pools' buffers when none is given: the largest power of
/// two dividing `size`, up to a cache line.
fn default_align(size: u32) -> usize {
    1 << size.trailing_zeros().min(6)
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
pub struct SelectPool {
    handle: Handle<BufGroup>,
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
        // the ring is rounded up to a power of two, and the kernel takes at
        // most 32768 entries
        if count > 1 << 15 {
            return Err(Errno::INVAL);
        }

        let block = BufBlock::new_in(count, size, align, alloc)?;
        uring.with(|uring| uring.make_select_pool(block))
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
    pub fn recycled_since(&self, epoch: RecycleEpoch) -> RecycledSince {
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
    pub(crate) unsafe fn take(self, bid: u16, len: u32) -> SelectBuf {
        SelectBuf {
            ptr: self.handle.buf(bid),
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
pub struct RecycledSince {
    pool: SelectPool,
    epoch: u32,
    key: Option<u32>,
}

impl Future for RecycledSince {
    type Output = ();

    fn poll(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<()> {
        let this = self.get_mut();
        this.pool
            .handle
            .recycled
            .poll_since(this.epoch, &mut this.key, cx)
    }
}

impl Drop for RecycledSince {
    fn drop(&mut self) {
        self.pool.handle.recycled.cancel(&mut self.key);
    }
}

/// A buffer returned by a buffer-select op.
///
/// Dropping the buffer will return it to the group, allowing it to be used
/// for another op. That makes it important to not hang on to them longer
/// than necessary.
pub struct SelectBuf {
    handle: Handle<BufGroup>,
    ptr: NonNull<u8>,
    len: u32,
    bid: u16,
}

impl SelectBuf {
    pub const fn as_ptr(&self) -> *const u8 {
        self.ptr.as_ptr()
    }

    pub(crate) fn into_cancel(self) -> Cancellation {
        Cancellation::from_reconstruct(self)
    }
}

impl Deref for SelectBuf {
    type Target = [u8];

    fn deref(&self) -> &[u8] {
        // SAFETY: the buffer is ours until dropped, the memory stays allocated
        // while we hold the group, and its first `len` bytes were written
        unsafe { slice::from_raw_parts(self.ptr.as_ptr(), self.len as usize) }
    }
}

impl Drop for SelectBuf {
    fn drop(&mut self) {
        self.handle.recycle(self.bid);
    }
}

/// Keeps the group handle, so the buffer's memory and ring, and recycles the buffer
/// when the rebuilt value is dropped.
unsafe impl Reconstruct for SelectBuf {
    fn into_raw(this: ManuallyDrop<Self>) -> (*mut (), usize) {
        // SAFETY: the handle is moved out only once, and `this` is never dropped
        let handle = unsafe { ptr::read(&this.handle) };
        (handle.into_raw().cast_mut().cast(), this.bid as usize)
    }

    unsafe fn from_raw(ptr: *mut (), metadata: usize) -> Self {
        // only rebuilt to be dropped, which just recycles `bid` into the group
        Self {
            // SAFETY: the pointer comes from `Handle::into_raw` in `into_raw`
            handle: unsafe { Handle::from_raw(ptr.cast()) },
            ptr: NonNull::dangling(),
            len: 0,
            bid: metadata as u16,
        }
    }
}

/// Underlying control block for a buffer group.
///
/// Contains both the memory pool for the buffers and also the buffer ring shared
/// with the kernel.
pub struct BufGroup {
    block: BufBlock,
    ring: IoBufRing,
    recycled: EpochSignal,
    gid: NonZeroU16,
    uid: UringId,
    dead: Rc<DeadList>,
}

impl BufGroup {
    /// Puts all the buffers of `block` in a new ring, which must have room for
    /// them (at most 32768). Does not register the ring with the kernel.
    fn new(gid: NonZeroU16, block: BufBlock, dead: &Rc<DeadList>, uring: UringId) -> Self {
        let count = block.count();

        let group = Self {
            gid,
            uid: uring,
            ring: IoBufRing::new(count),
            recycled: EpochSignal::new(),
            block,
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

impl HandleDrop for BufGroup {
    fn handle_drop(&self) {
        self.dead.add_group_id(self.gid);
    }
}

pub struct FixedBlock {
    inner: FreeListBlock,
    slot: u16,
    dead: Rc<DeadList>,
}

impl FixedBlock {
    /// Wraps `block`, which must be registered in fixed buffer `slot` before
    /// any buffer is handed out. Dropping it queues `slot` on `dead`.
    pub fn new(block: BufBlock, slot: u16, dead: &Rc<DeadList>) -> Self {
        Self {
            inner: FreeListBlock::wrap(block),
            slot,
            dead: dead.clone(),
        }
    }

    fn buf(self: &Rc<Self>, ptr: NonNull<u8>, bid: u16) -> FixedBuf {
        FixedBuf {
            block: self.clone(),
            ptr,
            len: 0,
            cap: self.inner.size(),
            bid,
            slot: self.slot,
        }
    }
}

impl Drop for FixedBlock {
    fn drop(&mut self) {
        self.dead.add_fixed_slot(self.slot);
    }
}

/// A pool of fixed-size buffers registered with the ring.
///
/// They are used by fixed ops which skip mapping the buffer on every op. Buffers
/// are handed out as [`FixedBuf`]s and go back to the pool when those are dropped.
/// The whole pool takes one slot of the fixed buffer table, so the ring must be
/// built with [`UringOptions::with_fixed_buffers`](crate::managed::UringOptions::with_fixed_buffers).
///
/// Cloning gives another handle to the same pool. Once every handle and every
/// [`FixedBuf`] is dropped, the slot is cleared and the memory freed.
#[derive(Clone)]
pub struct FixedPool {
    block: Rc<FixedBlock>,
}

impl FixedPool {
    /// Allocates a pool of `count` buffers of `size` bytes each, and registers
    /// it with the ring.
    ///
    /// Every buffer is aligned to the largest power of two dividing `size`, up
    /// to 64 bytes. Use [`Self::with_align_in`] for a stricter alignment (e.g.
    /// 512 or 4096 for `O_DIRECT`).
    ///
    /// The registered memory is pinned and, unless the process has
    /// `CAP_IPC_LOCK`, counted against `RLIMIT_MEMLOCK`.
    ///
    /// # Errors
    /// - `EINVAL` if `count` or `size` is 0, or the pool is above 1 GiB in
    ///   total (the largest buffer the kernel registers).
    /// - `ENOMEM` if the memory could not be allocated, or the kernel refuses
    ///   to pin it (e.g. over `RLIMIT_MEMLOCK`).
    /// - `ENXIO` if the ring has no fixed buffer table, or every slot in it is
    ///   taken.
    /// - Anything else the kernel returns when registering the buffer.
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
        // the kernel rejects larger buffers, with a misleading EFAULT
        if u64::from(count) * u64::from(size) > 1 << 30 {
            return Err(Errno::INVAL);
        }

        let block = BufBlock::new_in(count, size, align, alloc)?;
        uring.with(|uring| uring.make_fixed_pool(block))
    }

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
    pub fn try_take(&self) -> Option<FixedBuf> {
        self.block
            .inner
            .pop()
            .map(|(ptr, bid)| self.block.buf(ptr, bid))
    }

    /// Takes a free buffer out of the pool, waiting for one to be returned if
    /// all are in use.
    ///
    /// Waiters are served in order: a returned buffer is handed to the oldest
    /// one directly, so it can't be taken by [`Self::try_take`] in between.
    /// Dropping the future gives up its place, and passes on a buffer it was
    /// handed but didn't get to return.
    pub fn take(&self) -> TakeFixedBuf {
        TakeFixedBuf {
            block: self.block.clone(),
            key: None,
        }
    }
}

/// Future returned by [`FixedPool::take`].
#[must_use = "futures do nothing unless polled"]
pub struct TakeFixedBuf {
    block: Rc<FixedBlock>,
    key: Option<u32>,
}

impl Future for TakeFixedBuf {
    type Output = FixedBuf;

    fn poll(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<FixedBuf> {
        let this = self.get_mut();
        this.block
            .inner
            .poll_take(&mut this.key, cx)
            .map(|(ptr, bid)| this.block.buf(ptr, bid))
    }
}

impl Drop for TakeFixedBuf {
    fn drop(&mut self) {
        self.block.inner.cancel_take(&mut self.key);
    }
}

/// A buffer taken from a [`FixedPool`], which goes back to the pool on drop.
///
/// It works like a `Vec<u8>` with a fixed capacity of the pool's buffer size,
/// that never reallocates: writes send `[0..len)`, and reads fill the whole
/// buffer and set `len` to the number of bytes read.
pub struct FixedBuf {
    block: Rc<FixedBlock>,
    ptr: NonNull<u8>,
    len: u32,
    cap: u32,
    bid: u16,
    slot: u16,
}

impl Deref for FixedBuf {
    type Target = [u8];

    fn deref(&self) -> &[u8] {
        unsafe { slice::from_raw_parts(self.ptr.as_ptr(), self.len as usize) }
    }
}

impl DerefMut for FixedBuf {
    fn deref_mut(&mut self) -> &mut Self::Target {
        unsafe { slice::from_raw_parts_mut(self.ptr.as_ptr(), self.len as usize) }
    }
}

impl FixedBuf {
    /// Allocates and registers a single buffer of `size` bytes. It takes a whole slot
    /// of the fixed buffer table, so prefer a [`FixedPool`] for many buffers.
    ///
    /// The buffer is aligned like the ones of [`FixedPool::new`]. Use
    /// [`Self::with_align_in`] for a stricter alignment.
    ///
    /// # Errors
    /// See [`FixedPool::new`].
    pub fn new<U: UringProxy>(size: u32, uring: &U) -> Result<Self, Errno> {
        Self::new_in(size, uring, Global)
    }

    /// Like [`Self::new`], but allocates the buffer with `alloc`.
    ///
    /// # Errors
    /// See [`FixedPool::new`].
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
    /// See [`FixedPool::with_align_in`].
    pub fn with_align_in<U, A>(size: u32, align: usize, uring: &U, alloc: A) -> Result<Self, Errno>
    where
        U: UringProxy,
        A: Allocator + 'static,
    {
        FixedPool::with_align_in(1, size, align, uring, alloc)?
            .try_take()
            .ok_or(Errno::NXIO)
    }
}

impl FixedBuf {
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

    pub(crate) const fn slot(&self) -> u16 {
        self.slot
    }

    pub(crate) fn into_cancel(self) -> Cancellation {
        Cancellation::from_reconstruct(self)
    }
}

/// Keeps the block, so the buffer's memory and slot, and gives the buffer back to
/// the pool when the rebuilt value is dropped.
unsafe impl Reconstruct for FixedBuf {
    fn into_raw(this: ManuallyDrop<Self>) -> (*mut (), usize) {
        // SAFETY: the block is moved out only once, and `this` is never dropped
        let block = unsafe { ptr::read(&this.block) };
        (Rc::into_raw(block).cast_mut().cast(), this.bid as usize)
    }

    unsafe fn from_raw(ptr: *mut (), metadata: usize) -> Self {
        // only rebuilt to be dropped, which just releases `bid` to the block
        Self {
            // SAFETY: the pointer comes from `Rc::into_raw` in `into_raw`
            block: unsafe { Rc::from_raw(ptr.cast()) },
            ptr: NonNull::dangling(),
            len: 0,
            cap: 0,
            bid: metadata as u16,
            slot: 0,
        }
    }
}

impl Drop for FixedBuf {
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
    groups: Slab<Owner<BufGroup>>,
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
        uring: UringId,
    ) -> Result<SelectPool, Errno> {
        let entry = self.groups.vacant_entry();

        let gid = Self::gid_from_slot(entry.key()).ok_or(Errno::NXIO)?;
        let group = BufGroup::new(gid, block, dead, uring);

        unsafe {
            ring.register_buf_ring(&group.ring, gid.get(), 0)?;
        }

        let handle = entry.insert(Owner::new(group)).new_handle();

        Ok(SelectPool { handle })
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

    /// Puts the buffer of a result nobody will read back in the ring.
    #[cold]
    pub fn handle_lost(&mut self, gid: NonZeroU16, result: &CompletionResult) {
        let slot = Self::slot_from_gid(gid);
        if let (Some(group), Some(bid)) = (self.groups.get_mut(slot), result.buffer_id()) {
            group.recycle(bid);
        }
    }

    /// Takes a free slot of the fixed buffer table, registers `block` in it as
    /// one buffer, and returns a [`FixedPool`] handing out its buffers. When the
    /// pool and all its buffers are dropped, the slot is pushed to the `dead`
    /// list, and can be cleared and freed with [`Self::remove_fixed_pool`].
    ///
    /// `block` must be at most 1 GiB.
    ///
    /// Fails with `ENXIO` if there is no free slot, or with whatever the kernel
    /// returns when registering.
    pub fn make_fixed_pool(
        &mut self,
        block: BufBlock,
        ring: &IoUring,
        dead: &Rc<DeadList>,
    ) -> Result<FixedPool, Errno> {
        let slot = self.fixed.get().ok_or(Errno::NXIO)?;

        let iov = iovec {
            iov_base: block.as_ptr().as_ptr().cast(),
            iov_len: block.len(),
        };

        let fixed = FixedBlock::new(block, slot, dead);

        // SAFETY: the memory is only freed once the `FixedBlock` drops, which
        // happens after every buffer (and so every op using one) is gone. If
        // this fails, dropping the block queues the slot to be released.
        unsafe {
            let _ = ring.register_buffers_update(slot as u32, &[iov])?;
        }

        Ok(FixedPool {
            block: Rc::new(fixed),
        })
    }

    /// Clears fixed buffer `slot` and frees it for another pool.
    ///
    /// This should only be called after the slot is posted to the dead list which was
    /// passed in to [`Self::make_fixed_pool`].
    pub fn remove_fixed_pool(&mut self, slot: u16, ring: &IoUring) {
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
