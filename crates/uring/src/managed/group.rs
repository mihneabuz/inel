use core::{
    mem::{self, ManuallyDrop, MaybeUninit},
    ptr, slice,
};
use std::{
    cell::{Cell, RefCell},
    num::NonZeroU16,
    ops::{Deref, DerefMut},
    ptr::NonNull,
    rc::Rc,
};

use allocator_api2::alloc::{Allocator, Global};
use rustix::{io::Errno, io_uring::iovec, param::page_size};

use crate::{
    managed::{Cancellation, CompletionResult, UringProxy, UringProxyExt},
    sys::{IoBufRing, IoUring},
    utils::{BufBlock, Slab},
};

/// The kernel's buffer group id. Never 0, so `Option<BufGroupId>` is as small
/// as the id and packs into a `Key` without a separate flag.
#[derive(Copy, Clone, PartialEq, Eq, Debug)]
pub struct BufGroupId(NonZeroU16);

impl BufGroupId {
    /// The id the kernel uses, or `None` for 0, which means "no group".
    pub const fn from_raw(raw: u16) -> Option<Self> {
        match NonZeroU16::new(raw) {
            Some(raw) => Some(Self(raw)),
            None => None,
        }
    }

    /// The id as the kernel sees it, in SQEs and when registering the ring.
    pub const fn as_raw(self) -> u16 {
        self.0.get()
    }

    /// The id of the group stored in slab slot `slot`, which is `slot + 1`.
    /// `None` if that does not fit a `u16`.
    pub const fn from_slot(slot: u32) -> Option<Self> {
        if slot + 1 > u16::MAX as u32 {
            return None;
        }

        // SAFETY: slot + 1 is > 0 and in bounds
        Some(unsafe { Self(NonZeroU16::new_unchecked(slot as u16 + 1)) })
    }

    /// The slab slot the group is stored in. Inverse of [`Self::from_slot`].
    pub const fn as_slot(self) -> u32 {
        self.as_raw() as u32 - 1
    }
}

/// The id of a buffer within its group, as the kernel reports it in a CQE.
/// Buffer `bid` starts `bid * size` bytes into the group's memory.
#[derive(Copy, Clone, PartialEq, Eq, Debug)]
pub struct BufId(u16);

impl BufId {
    /// Wraps a buffer id taken from a CQE or used when filling the ring.
    pub const fn from_raw(raw: u16) -> Self {
        Self(raw)
    }

    /// The id as the kernel sees it.
    pub const fn as_raw(self) -> u16 {
        self.0
    }
}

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
    handle: Rc<BufGroupHandle>,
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
    pub fn buffer_size(&self) -> u32 {
        self.handle.size
    }

    pub(crate) fn id(&self) -> BufGroupId {
        self.handle.gid
    }

    /// Takes ownership of buffer `bid`, which holds `len` bytes the kernel
    /// wrote. Dropping the returned buffer puts it back in the ring.
    ///
    /// # Safety
    /// `bid` must come from a CQE of an op that selected from this group, and
    /// be taken only once per CQE. `len` must be at most
    /// [`Self::buffer_size`], and the first `len` bytes must be initialized,
    /// i.e. `len` is the CQE's result (or 0).
    pub(crate) unsafe fn take(self, bid: BufId, len: usize) -> SelectBuf {
        SelectBuf {
            ptr: self.handle.buf(bid),
            handle: self.handle,
            bid,
            len,
        }
    }
}

/// Keeps the group alive until the cancelled op's final CQE, since the kernel
/// may still pick a buffer from it until then.
impl From<SelectPool> for Cancellation {
    fn from(group: SelectPool) -> Self {
        group.handle.into()
    }
}

/// A buffer picked by the kernel from a [`SelectPool`], holding the bytes it
/// read. Dropping it returns the buffer to the group.
pub struct SelectBuf {
    handle: Rc<BufGroupHandle>,
    bid: BufId,
    /// The start of the buffer, kept here so reading it doesn't go through
    /// the `Rc`.
    ptr: NonNull<u8>,
    len: usize,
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
        unsafe { slice::from_raw_parts(self.ptr.as_ptr(), self.len) }
    }
}

impl Drop for SelectBuf {
    fn drop(&mut self) {
        self.handle.group.recycle(self.bid);
    }
}

/// What every user of a group shares: [`SelectPool`]s, the ops and
/// [`Cancellation`]s holding one, and [`SelectBuf`]s. Once the last of them is
/// gone, no op can pick from the group anymore, so dropping it queues the
/// group to be unregistered and freed by the ring.
///
/// Copies the fields ops need, so building an SQE or taking a buffer doesn't
/// go through to the [`BufGroup`].
struct BufGroupHandle {
    gid: BufGroupId,
    size: u32,
    mem: NonNull<u8>,

    group: Rc<BufGroup>,
    dead: Rc<DeadList>,
}

impl BufGroupHandle {
    /// The start of buffer `bid`. Same as [`BufGroup::buf`].
    const fn buf(&self, bid: BufId) -> NonNull<u8> {
        // SAFETY: see `BufGroup::buf`
        unsafe { self.mem.add(bid.as_raw() as usize * self.size as usize) }
    }
}

impl Drop for BufGroupHandle {
    fn drop(&mut self) {
        self.dead.add(DeadItem::SelectPool(self.gid));
    }
}

/// One group: its buffer ring and the memory of all its buffers.
struct BufGroup<A: Allocator = Global> {
    ring: IoBufRing,
    block: BufBlock<A>,
}

impl BufGroup {
    fn new(count: u16, size: u32) -> Result<Self, Errno> {
        Self::new_in(count, size, Global)
    }
}

impl<A: Allocator> BufGroup<A> {
    /// Allocates the buffers and puts all of them in the ring. The ring is not
    /// registered yet.
    fn new_in(count: u16, size: u32, alloc: A) -> Result<Self, Errno> {
        if count > 1 << 15 {
            return Err(Errno::INVAL);
        }

        // buffers are cache-line aligned, or as close to it as `size` allows
        // (it is the stride between them)
        let align = 1 << size.trailing_zeros().min(6);

        let group = Self {
            ring: IoBufRing::new(count),
            block: BufBlock::new_in(count, size, align, alloc)?,
        };

        for bid in (0..count).map(BufId::from_raw) {
            group.recycle(bid);
        }

        Ok(group)
    }

    /// Puts buffer `bid` back in the ring and makes it visible to the kernel.
    /// `bid` must be below `count`, which holds for ids we put in the ring and
    /// so for every id the kernel hands back.
    fn recycle(&self, bid: BufId) {
        let buf = self
            .block
            .get(bid.as_raw())
            .expect("buffer id out of bounds");
        // SAFETY: the memory lives as long as the group, which stays
        // registered until it is freed
        unsafe { self.ring.add(bid.as_raw(), buf.as_ptr(), self.block.size()) };
        self.ring.advance();
    }
}

enum DeadItem {
    SelectPool(BufGroupId),
    FixedSlot(u16),
}

/// List of groups whose last [`BufGroupHandle`] was dropped, and fixed buffer
/// slots whose [`FixedSlot`] was dropped.
///
/// Once it is in this list, we know there are no more outside users of the
/// group or slot, so we can unregister it (and free the group's memory).
struct DeadList {
    queue: RefCell<Vec<DeadItem>>,
    empty: Cell<bool>,
}

impl DeadList {
    const fn new() -> Self {
        Self {
            queue: RefCell::new(Vec::new()),
            empty: Cell::new(true),
        }
    }

    /// Mark the group with `gid` as dead.
    fn add(&self, item: DeadItem) {
        self.queue.borrow_mut().push(item);
        self.empty.set(false);
    }

    /// Calls `f` on every queued group, emptying the queue.
    fn pop_for_each<F>(&self, mut f: F)
    where
        F: FnMut(DeadItem),
    {
        if self.empty.replace(true) {
            return;
        }

        let mut queue = self.queue.borrow_mut();
        for gid in queue.drain(..) {
            f(gid)
        }
    }
}

/// A slot of the fixed buffer table, holding a registered buffer.
///
/// Dropping it queues the slot to be cleared and reused, which happens on the
/// next [`BufGroups::cleanup_dead`], so ops already submitted against it keep
/// working (the kernel keeps its own reference to the buffer until they
/// complete).
pub struct FixedSlot {
    index: u16,
    dead: Rc<DeadList>,
}

impl FixedSlot {
    /// The index to put in the SQE's `buf_index`.
    #[cfg_attr(
        not(test),
        expect(
            dead_code,
            reason = "used by the fixed ops, which aren't implemented yet"
        )
    )]
    pub const fn index(&self) -> u16 {
        self.index
    }
}

impl Drop for FixedSlot {
    fn drop(&mut self) {
        self.dead.add(DeadItem::FixedSlot(self.index));
    }
}

/// Registry of active buffer groups and fixed buffer slots.
///
/// The groups slab is keyed by the gid, the fixed slab by the slot index, and
/// the dead list contains the groups and slots that have no outside users
/// anymore.
pub struct BufGroups {
    groups: Slab<Rc<BufGroup>>,
    fixed: Slab<()>,
    fixed_len: u32,
    dead: Rc<DeadList>,
}

impl BufGroups {
    /// `fixed_len` is the size of the (sparse) fixed buffer table registered
    /// on the ring, 0 if there is none.
    pub fn new(fixed_len: u32) -> Self {
        Self {
            groups: Slab::new(),
            fixed: Slab::new(),
            fixed_len,
            dead: Rc::new(DeadList::new()),
        }
    }

    /// Allocates and registers a new group with `count` number of `size` buffers.
    ///
    /// # Panics
    /// If there are already `u16::MAX` groups.
    pub fn create(&mut self, count: u16, size: u32, ring: &IoUring) -> Result<SelectPool, Errno> {
        let entry = self.groups.vacant_entry();
        let gid = BufGroupId::from_slot(entry.key()).expect("cannot create more buffer groups");

        let group = BufGroup::new(count, size)?;

        // SAFETY: the group is only freed by `Self::cleanup_dead`, which
        // unregisters it first
        unsafe { ring.register_buf_ring(&group.ring, gid.as_raw(), 0)? };

        let group = entry.insert(Rc::new(group)).clone();

        let handle = BufGroupHandle {
            gid,
            size,
            mem: group.block.as_ptr(),
            group,
            dead: self.dead.clone(),
        };

        Ok(SelectPool {
            handle: Rc::new(handle),
        })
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
    pub unsafe fn register_fixed(
        &mut self,
        ptr: NonNull<u8>,
        len: usize,
        ring: &IoUring,
    ) -> Result<FixedSlot, Errno> {
        // a slot dropped since the last `wait` may be reusable already
        self.cleanup_dead(ring);

        let entry = self.fixed.vacant_entry();
        let index = entry.key();
        if index >= self.fixed_len {
            return Err(if self.fixed_len == 0 {
                Errno::NXIO
            } else {
                Errno::NOBUFS
            });
        }

        let iov = iovec {
            iov_base: ptr.as_ptr().cast(),
            iov_len: len,
        };
        // SAFETY: guaranteed by the caller, and the slot is only cleared by
        // `Self::cleanup_dead` after the `FixedSlot` is dropped
        unsafe { ring.register_buffers_update(index, &[iov])? };
        entry.insert(());

        Ok(FixedSlot {
            // the kernel allows at most 16384 slots
            index: index as u16,
            dead: self.dead.clone(),
        })
    }

    /// Puts the buffer of a result nobody will read (its op was cancelled)
    /// back in the ring.
    #[cold]
    pub fn handle_lost(&mut self, gid: BufGroupId, result: &CompletionResult) {
        if let (Some(group), Some(bid)) = (self.groups.get_mut(gid.as_slot()), result.buffer_id()) {
            group.recycle(bid);
        }
    }

    /// Unregisters and frees every group whose last handle was dropped.
    ///
    /// Must not run between a cancelled op's final CQE dropping its handle and
    /// [`Self::handle_lost`] recycling that CQE's buffer.
    pub fn cleanup_dead(&mut self, ring: &IoUring) {
        self.dead.pop_for_each(|item| match item {
            DeadItem::SelectPool(gid) => {
                let group = self.groups.remove(gid.as_slot());
                debug_assert_eq!(Rc::strong_count(&group), 1);

                // SAFETY: no handle is left, so no op can pick a buffer from it
                // and no `SelectBuf` holds one
                let _ = unsafe { ring.unregister_buf_ring(gid.as_raw()) };
            }
            DeadItem::FixedSlot(index) => {
                self.fixed.remove(index.into());

                const EMPTY: iovec = iovec {
                    iov_base: ptr::null_mut(),
                    iov_len: 0,
                };
                // SAFETY: an empty entry references no memory
                let _ = unsafe { ring.register_buffers_update(index.into(), &[EMPTY]) };
            }
        })
    }

    /// Frees every dead group, and leaks the rest: both the buffers and the
    /// ring the kernel picks them from, since an op still in flight may hold a
    /// handle and pick (and write) one of its buffers.
    pub fn leak_alive(&mut self, ring: &IoUring) {
        self.cleanup_dead(ring);
        for group in self.groups.drain() {
            mem::forget(group);
        }
        // the slots don't own their memory, and the table goes with the ring
        self.fixed.drain().for_each(drop);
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
