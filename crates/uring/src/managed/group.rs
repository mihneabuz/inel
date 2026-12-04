use core::{
    mem::{ManuallyDrop, MaybeUninit},
    ptr, slice,
};
use std::{
    cell::Cell,
    num::NonZeroU16,
    ops::{Deref, DerefMut},
    ptr::NonNull,
    rc::Rc,
};

use allocator_api2::alloc::{Allocator, Global};
use rustix::{io::Errno, io_uring::iovec, param::page_size};

use crate::{
    managed::{Cancellation, CompletionResult, UringProxy, UringProxyExt, uring::DeadList},
    sys::{IoBufRing, IoUring},
    utils::{BufBlock, Handle, HandleDrop, Owner, Slab, Slots},
};

/// A group of `count` fixed-size buffers the kernel picks from when a
/// buffer-select op runs. Buffers are handed out as [`SelectBuf`]s and go back
/// into the group when those are dropped.
///
/// Cloning gives another handle to the same group, so it can be shared between
/// tasks without an `Rc`. Once every handle (including the ones held by ops
/// that may still pick a buffer) and every [`SelectBuf`] is gone, the ring
/// unregisters and frees the group.
#[derive(Clone)]
pub struct SelectPool {
    handle: Handle<BufGroup>,
}

impl SelectPool {
    /// Allocates `count` buffers of `size` bytes each and registers them with
    /// `uring`'s ring as a new group.
    ///
    /// Fails with `EINVAL` if `count` or `size` is 0 or `count` is above
    /// 32768, with `ENOMEM` if the total size overflows, or with whatever the
    /// kernel returns when registering.
    ///
    /// # Panics
    /// If the ring already has `u16::MAX` groups.
    pub fn new<U: UringProxy>(count: u16, size: u32, uring: &U) -> Result<Self, Errno> {
        uring.create_select_pool(count, size)
    }

    /// The size of every buffer in the group, and so the most a single
    /// buffer-select read can return.
    pub fn buf_size(&self) -> u32 {
        self.handle.buf_size()
    }

    pub fn buf_count(&self) -> u16 {
        self.handle.buf_count()
    }

    pub(crate) fn gid(&self) -> NonZeroU16 {
        self.handle.gid()
    }

    /// Takes ownership of buffer `bid`, which holds `len` bytes the kernel
    /// wrote. Dropping the returned buffer puts it back in the ring.
    ///
    /// # Safety
    /// `bid` must come from a CQE of an op that selected from this group, and
    /// be taken only once per CQE. `len` must be at most
    /// [`Self::buffer_size`], and the first `len` bytes must be initialized,
    /// i.e. `len` is the CQE's result (or 0).
    pub(crate) unsafe fn take(self, bid: u16, len: u32) -> SelectBuf {
        SelectBuf {
            ptr: self.handle.buf(bid),
            handle: self.handle,
            bid,
            len,
        }
    }

    pub(crate) fn into_cancel(self) -> Cancellation {
        self.handle.into()
    }
}

/// A buffer picked by the kernel from a [`SelectPool`], holding the bytes it
/// read. Dropping it returns the buffer to the group.
pub struct SelectBuf {
    handle: Handle<BufGroup>,
    bid: u16,
    /// The start of the buffer, kept here so reading it doesn't go through
    /// the `Rc`.
    ptr: NonNull<u8>,
    len: u32,
}

impl SelectBuf {
    /// Returns the buffer to its group, so the kernel can pick it again. Same
    /// as dropping it.
    pub fn release(self) {
        let _ = self;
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

/// One group: its buffer ring and the memory of all its buffers.
pub struct BufGroup<A: Allocator = Global> {
    gid: NonZeroU16,
    ring: IoBufRing,
    block: BufBlock<A>,
    dead: Rc<DeadList>,
}

impl BufGroup {
    pub fn new(gid: NonZeroU16, count: u16, size: u32, dead: &Rc<DeadList>) -> Result<Self, Errno> {
        Self::new_in(gid, count, size, dead, Global)
    }
}

impl<A: Allocator> BufGroup<A> {
    /// Allocates the buffers and puts all of them in the ring. The ring is not
    /// registered yet.
    fn new_in(
        gid: NonZeroU16,
        count: u16,
        size: u32,
        dead: &Rc<DeadList>,
        alloc: A,
    ) -> Result<Self, Errno> {
        if count > 1 << 15 {
            return Err(Errno::INVAL);
        }

        // buffers are cache-line aligned, or as close to it as `size` allows
        // (it is the stride between them)
        let align = 1 << size.trailing_zeros().min(6);

        let group = Self {
            gid,
            ring: IoBufRing::new(count),
            block: BufBlock::new_in(count, size, align, alloc)?,
            dead: dead.clone(),
        };

        for bid in 0..count {
            group.recycle(bid);
        }

        Ok(group)
    }

    pub const fn gid(&self) -> NonZeroU16 {
        self.gid
    }

    pub const fn ring(&self) -> &IoBufRing {
        &self.ring
    }

    pub const fn buf_size(&self) -> u32 {
        self.block.size()
    }

    pub const fn buf_count(&self) -> u16 {
        self.block.count()
    }

    const fn buf(&self, bid: u16) -> NonNull<u8> {
        unsafe { self.block.get_unchecked(bid) }
    }

    /// Puts buffer `bid` back in the ring and makes it visible to the kernel.
    /// `bid` must be below `count`, which holds for ids we put in the ring and
    /// so for every id the kernel hands back.
    fn recycle(&self, bid: u16) {
        let buf = self.block.get(bid).expect("buffer id out of bounds");
        // SAFETY: the memory lives as long as the group, which stays
        // registered until it is freed
        unsafe { self.ring.add(bid, buf.as_ptr(), self.block.size()) };
        self.ring.advance();
    }
}

impl HandleDrop for BufGroup {
    fn handle_drop(&self) {
        self.dead.add_group_id(self.gid());
    }
}

/// Registry of active buffer groups and fixed buffer slots.
///
/// Only does the bookkeeping: registering and unregistering with the ring is
/// up to the [`Uring`](super::Uring), which owns every operation on the ring
/// fd. The groups slab is keyed by the gid, the fixed slab by the slot index.
/// The handles it gives out push themselves on the ring's [`DeadList`] when
/// dropped, and the ring then unregisters them and calls
/// [`Self::remove_group`] or [`Self::remove_fixed`].
pub struct BufManager {
    groups: Slab<Owner<BufGroup>>,
    fixed: Slots,
}

impl BufManager {
    /// `fixed_len` is the size of the (sparse) fixed buffer table registered
    /// on the ring, 0 if there is none.
    pub const fn new(fixed_len: u32) -> Self {
        Self {
            groups: Slab::new(),
            fixed: Slots::with_max(fixed_len as u16),
        }
    }

    pub fn create_select_pool(
        &mut self,
        count: u16,
        size: u32,
        ring: &IoUring,
        dead: &Rc<DeadList>,
    ) -> Result<SelectPool, Errno> {
        let entry = self.groups.vacant_entry();

        if entry.key() + 1 > u16::MAX as u32 {
            panic!("cannot create more buffer groups");
        }

        let gid = NonZeroU16::new(entry.key() as u16 + 1).unwrap();
        let group = BufGroup::new(gid, count, size, dead)?;

        unsafe {
            ring.register_buf_ring(group.ring(), gid.get(), 0)?;
        }

        let handle = entry.insert(Owner::new(group)).new_handle();

        Ok(SelectPool { handle })
    }

    /// Removes the group `gid`, whose last handle was dropped. The group must
    /// be kept alive until its ring is unregistered.
    ///
    /// Must not run between a cancelled op's final CQE dropping its handle and
    /// [`Self::handle_lost`] recycling that CQE's buffer.
    pub fn remove_select_pool(&mut self, gid: NonZeroU16, ring: &IoUring) {
        let group = self
            .groups
            .remove(gid.get() as u32 - 1)
            .into_inner()
            .expect("removed buffer group with active handles");

        let _ = unsafe { ring.unregister_buf_ring(gid.get()) };

        drop(group);
    }

    /// Puts the buffer of a result nobody will read (its op was cancelled)
    /// back in the ring.
    #[cold]
    pub fn handle_lost(&mut self, gid: NonZeroU16, result: &CompletionResult) {
        if let (Some(group), Some(bid)) = (
            self.groups.get_mut(gid.get() as u32 + 1),
            result.buffer_id(),
        ) {
            group.recycle(bid);
        }
    }

    /// Marks the slot from [`Self::next_fixed`] as used, once a buffer was
    /// registered in it.
    pub unsafe fn register_fixed(
        &mut self,
        ptr: NonNull<u8>,
        len: usize,
        ring: &IoUring,
        dead: &Rc<DeadList>,
    ) -> Result<FixedSlot, Errno> {
        let slot = self.fixed.get().ok_or(Errno::NXIO)?;

        let iov = iovec {
            iov_base: ptr.as_ptr().cast(),
            iov_len: len,
        };

        // SAFETY: guaranteed by the caller, and the slot is only cleared by
        // `Self::unregister_fixed` after the `FixedSlot` is dropped
        unsafe {
            ring.register_buffers_update(slot as u32, &[iov])?;
        }

        Ok(FixedSlot {
            slot,
            dead: dead.clone(),
        })
    }

    /// Frees the fixed buffer slot `index`, whose [`FixedSlot`] was dropped.
    pub fn unregister_fixed(&mut self, slot: u16, ring: &IoUring) {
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

/// A pool of `count` buffers of `size` bytes each, handed out to userspace as
/// [`PoolBuf`]s, which go back into the pool when dropped.
///
/// Unlike a [`SelectPool`], the ring never picks from it, so it is not tied
/// to a ring at all: an op holds the [`PoolBuf`] it uses (and its
/// [`Cancellation`] does until the final CQE), and the memory is freed once
/// the last handle and buffer are gone.
///
/// Cloning gives another handle to the same pool.
#[derive(Clone)]
pub struct BufPool {
    inner: Rc<PoolInner>,
}

impl BufPool {
    /// Allocates `count` page aligned buffers of `size` bytes each, which is
    /// enough for `O_DIRECT` on almost all devices.
    ///
    /// Fails with `EINVAL` if `count` or `size` is 0 or `size` is not a
    /// multiple of the page size, or with `ENOMEM` if the total size
    /// overflows.
    pub fn new(count: u16, size: u32) -> Result<Self, Errno> {
        Self::with_align(count, size, page_size())
    }

    /// Like [`Self::new`], but every buffer is aligned to `align` instead,
    /// which must be a power of two that divides `size`.
    pub fn with_align(count: u16, size: u32, align: usize) -> Result<Self, Errno> {
        Ok(Self {
            inner: Rc::new(PoolInner::new(BufBlock::new(count, size, align)?)),
        })
    }

    /// The size of every buffer in the pool.
    pub fn buffer_size(&self) -> u32 {
        self.inner.block.size()
    }

    /// Takes a free buffer out of the pool, or `None` if all are in use.
    ///
    /// The most recently returned buffer comes out first, since it is the most
    /// likely to still be in the cache.
    pub fn try_take(&self) -> Option<PoolBuf> {
        let idx = self.inner.pop()?;
        Some(PoolBuf {
            // SAFETY: the free list only holds indices below `count`
            ptr: unsafe { self.inner.block.get_unchecked(idx) },
            inner: self.inner.clone(),
            len: 0,
            cap: self.inner.block.size(),
            idx,
        })
    }
}

/// Marks the end of the free list.
const EMPTY: u16 = u16::MAX;

/// The memory and the free list of a pool, shared by its handles and buffers.
///
/// The free list is intrusive: `next[idx]` is the buffer after `idx`, but only
/// while `idx` is free (a taken buffer's entry is stale). Since a `count` of
/// `u16::MAX` has its last index at `u16::MAX - 1`, [`EMPTY`] is never an index.
struct PoolInner {
    block: BufBlock,
    next: Box<[Cell<u16>]>,
    head: Cell<u16>,
}

impl PoolInner {
    /// All buffers start free, in index order.
    fn new(block: BufBlock) -> Self {
        let count = block.count();
        let next = (1..=count)
            .map(|idx| Cell::new(if idx == count { EMPTY } else { idx }))
            .collect();

        Self {
            block,
            next,
            head: Cell::new(0),
        }
    }

    fn pop(&self) -> Option<u16> {
        let idx = self.head.get();
        if idx == EMPTY {
            return None;
        }

        self.head.set(self.next[idx as usize].get());
        Some(idx)
    }

    /// `idx` must be taken, and is free again afterwards.
    fn push(&self, idx: u16) {
        self.next[idx as usize].set(self.head.get());
        self.head.set(idx);
    }
}

/// A buffer taken from a [`BufPool`], which goes back to the pool on drop.
///
/// It works like a `Vec<u8>` with a fixed capacity of the pool's buffer size,
/// that never reallocates: writes send `[0..len)`, and reads fill the whole
/// buffer and set `len` to the number of bytes read.
pub struct PoolBuf {
    inner: Rc<PoolInner>,
    /// The start of the buffer, kept here so reading it doesn't go through
    /// the `Rc`.
    ptr: NonNull<u8>,
    len: u32,
    /// The pool's buffer size, kept here so preparing a read doesn't go
    /// through the `Rc`.
    cap: u32,
    idx: u16,
}

impl PoolBuf {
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

    /// Returns the buffer to its pool. Same as dropping it.
    pub fn release(self) {
        let _ = self;
    }
}

impl Deref for PoolBuf {
    type Target = [u8];

    fn deref(&self) -> &[u8] {
        // SAFETY: the buffer is ours until dropped, the memory stays allocated
        // while we hold the pool, and its first `len` bytes are initialized
        unsafe { slice::from_raw_parts(self.ptr.as_ptr(), self.len as usize) }
    }
}

impl DerefMut for PoolBuf {
    fn deref_mut(&mut self) -> &mut [u8] {
        // SAFETY: same as `deref`
        unsafe { slice::from_raw_parts_mut(self.ptr.as_ptr(), self.len as usize) }
    }
}

impl Drop for PoolBuf {
    fn drop(&mut self) {
        self.inner.push(self.idx);
    }
}

/// Keeps the pool alive and returns the buffer to it once the kernel is done,
/// without allocating: the pool goes in the pointer and the index in the
/// metadata.
impl From<PoolBuf> for Cancellation {
    fn from(buf: PoolBuf) -> Self {
        let this = ManuallyDrop::new(buf);
        // SAFETY: `this` is never used or dropped again
        let inner = unsafe { ptr::read(&this.inner) };

        /// # Safety
        /// `ptr` must come from `Rc::into_raw` of a pool that `idx` was taken
        /// from.
        unsafe fn release(ptr: *mut (), idx: usize) {
            // SAFETY: guaranteed by the caller
            let inner = unsafe { Rc::from_raw(ptr.cast::<PoolInner>()) };
            inner.push(idx as u16);
        }

        let ptr = Rc::into_raw(inner).cast_mut().cast();
        // SAFETY: `release` runs once, with the pointer from `Rc::into_raw`
        // and the index taken from that pool
        unsafe { Self::from_raw_parts(ptr, this.idx as usize, release) }
    }
}

/// A slot of the fixed buffer table, holding a registered buffer.
///
/// Dropping it queues the slot to be cleared and reused, which happens on the
/// next time the ring cleans up its dead list, so ops already submitted against it keep
/// working (the kernel keeps its own reference to the buffer until they
/// complete).
pub struct FixedSlot {
    slot: u16,
    dead: Rc<DeadList>,
}

impl FixedSlot {
    /// The index to put in the SQE's `buf_index`.
    pub const fn id(&self) -> u16 {
        self.slot
    }
}

impl Drop for FixedSlot {
    fn drop(&mut self) {
        self.dead.add_fixed_slot(self.slot);
    }
}
