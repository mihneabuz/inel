use core::slice;
use std::{
    mem::{ManuallyDrop, MaybeUninit},
    ops::{Deref, DerefMut},
    pin::Pin,
    ptr::{self, NonNull},
    rc::Rc,
    task::{Context, Poll},
};

use allocator_api2::alloc::{Allocator, Global};
use rustix::io::Errno;

use crate::{
    managed::{
        UringProxy,
        cancellation::{Cancellation, RawCancel},
        group::{Fix, Fixed, UnFixed, variants::FixedSlot},
        id::UringId,
    },
    utils::{BufBlock, FreeListBlock},
};

/// The alignment of the pools' buffers when none is given: the largest power of
/// two dividing `size`, up to a cache line.
const fn default_align(size: u32) -> usize {
    let shift = size.trailing_zeros();
    1 << if shift < 6 { shift } else { 6 }
}

/// The memory of a pool: `count` buffers of `size` bytes, aligned like
/// [`default_align`] unless [`Self::with_align`] is used, and allocated with
/// [`Global`] unless [`Self::with_alloc`] is used.
#[derive(Clone, Copy, Debug)]
pub struct BufOptions<A: Allocator = Global> {
    count: u16,
    size: u32,
    align: usize,
    alloc: A,
}

impl BufOptions {
    #[must_use]
    pub const fn new(count: u16, size: u32) -> Self {
        Self {
            count,
            size,
            align: default_align(size),
            alloc: Global,
        }
    }
}

impl<A: Allocator + 'static> BufOptions<A> {
    /// Aligns every buffer to `align`, which must be a power of two dividing
    /// the size (and at least 2 for a [`GroupPool`]).
    #[must_use]
    pub const fn with_align(mut self, align: usize) -> Self {
        self.align = align;
        self
    }

    /// Allocates the buffers with `alloc`.
    #[must_use]
    pub fn with_alloc<B: Allocator + 'static>(self, alloc: B) -> BufOptions<B> {
        BufOptions {
            count: self.count,
            size: self.size,
            align: self.align,
            alloc,
        }
    }

    pub(crate) fn build_block(self) -> Result<BufBlock, Errno> {
        BufBlock::new_in(self.count, self.size, self.align, self.alloc)
    }
}

/// Underlying control block for a [`GroupPool`]: the buffers' memory with its
/// free list, and the registration when fixed.
struct BufGroup<F: Fix = UnFixed> {
    inner: FreeListBlock,
    reg: F::Reg,
}

impl BufGroup {
    const fn new(inner: FreeListBlock) -> Self {
        Self { inner, reg: () }
    }
}

impl BufGroup<Fixed> {
    /// `slot` must have the memory of `inner` registered in it.
    const fn new_fixed(inner: FreeListBlock, slot: FixedSlot) -> Self {
        Self { inner, reg: slot }
    }
}

impl<F: Fix> BufGroup<F> {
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
    /// to 64 bytes. Use [`Self::with_options`] for a stricter alignment (e.g.
    /// 512 or 4096 for `O_DIRECT`) or another allocator.
    ///
    /// # Errors
    /// See [`Self::with_options`].
    pub fn new(count: u16, size: u32) -> Result<Self, Errno> {
        Self::with_options(BufOptions::new(count, size))
    }

    /// Allocates a pool as described by `options`.
    ///
    /// # Errors
    /// - `EINVAL` if `count` is 0, `size` is 0 or odd (a free buffer holds the
    ///   2-byte link of the free list), or the alignment is below 2, not a
    ///   power of two, or doesn't divide `size`.
    /// - `ENOMEM` if the memory could not be allocated.
    pub fn with_options<A: Allocator + 'static>(options: BufOptions<A>) -> Result<Self, Errno> {
        let inner = FreeListBlock::wrap(options.build_block()?)?;
        Ok(Self {
            block: Rc::new(BufGroup::new(inner)),
        })
    }
}

impl GroupPool<Fixed> {
    /// Like [`GroupPool::new`], but the pool's memory is also registered in one
    /// slot of the fixed buffer table of `uring`, so the ring must be built with
    /// [`UringOptions::with_fixed_buffers`](crate::managed::UringOptions::with_fixed_buffers).
    ///
    /// # Errors
    /// See [`Self::with_options_fixed`].
    pub fn new_fixed<U: UringProxy>(count: u16, size: u32, uring: &U) -> Result<Self, Errno> {
        Self::with_options_fixed(BufOptions::new(count, size), uring)
    }

    /// Like [`GroupPool::with_options`], but also registered in the fixed
    /// buffer table, see [`Self::new_fixed`].
    ///
    /// The registered memory is pinned and, unless the process has
    /// `CAP_IPC_LOCK`, counted against `RLIMIT_MEMLOCK`.
    ///
    /// # Errors
    /// Same as [`GroupPool::with_options`], and:
    /// - `EINVAL` if the pool is above 1 GiB in total (the largest buffer the
    ///   kernel registers).
    /// - `ENOMEM` if the kernel refuses to pin the memory (e.g. over
    ///   `RLIMIT_MEMLOCK`).
    /// - `ENXIO` if the ring has no fixed buffer table, or every slot in it is
    ///   taken.
    /// - Anything else the kernel returns when registering the buffer.
    pub fn with_options_fixed<U, A>(options: BufOptions<A>, uring: &U) -> Result<Self, Errno>
    where
        U: UringProxy,
        A: Allocator + 'static,
    {
        let inner = FreeListBlock::wrap(options.build_block()?)?;
        // SAFETY: the slot goes in the group with the memory, which frees it
        // only after the slot and every buffer are gone
        let slot = uring.with(|uring| unsafe { uring.register_fixed(inner.block()) })?;

        Ok(Self {
            block: Rc::new(BufGroup::new_fixed(inner, slot)),
        })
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

/// A single buffer registered in the fixed buffer table, see [`FixedBuf::new`].
pub type FixedBuf = GroupBuf<Fixed>;

impl FixedBuf {
    /// Allocates and registers a single buffer of `size` bytes. It takes a whole slot
    /// of the fixed buffer table, so prefer a [`GroupPool`] for many buffers.
    ///
    /// The buffer is aligned like the ones of [`GroupPool::new`]. Use
    /// [`Self::with_align`] for a stricter alignment.
    ///
    /// # Errors
    /// See [`GroupPool::new_fixed`].
    pub fn new<U: UringProxy>(size: u32, uring: &U) -> Result<Self, Errno> {
        Self::with_align(size, default_align(size), uring)
    }

    /// Like [`Self::new`], but allocates the buffer with alignment `align`.
    ///
    /// # Errors
    /// See [`GroupPool::with_options_fixed`].
    pub fn with_align<U>(size: u32, align: usize, uring: &U) -> Result<Self, Errno>
    where
        U: UringProxy,
    {
        Self::with_align_in(size, align, uring, Global)
    }

    /// Like [`Self::with_align`], but the buffer is allocated with `alloc`.
    ///
    /// # Errors
    /// See [`GroupPool::with_options_fixed`].
    pub fn with_align_in<U, A>(size: u32, align: usize, uring: &U, alloc: A) -> Result<Self, Errno>
    where
        U: UringProxy,
        A: Allocator + 'static,
    {
        let options = BufOptions::new(1, size).with_align(align).with_alloc(alloc);
        GroupPool::with_options_fixed(options, uring)?
            .try_take()
            .ok_or(Errno::NXIO)
    }

    /// The fixed buffer table slot the pool's memory is registered in.
    pub(crate) const fn fixed_slot(&self) -> u16 {
        self.fixed.slot()
    }
}
