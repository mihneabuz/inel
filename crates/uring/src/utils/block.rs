use core::{
    ptr::NonNull,
    task::{Context, Poll},
};
use std::{
    alloc::Layout,
    cell::{Cell, RefCell},
    mem,
};

use allocator_api2::alloc::Allocator;
use rustix::io::Errno;

use crate::utils::WaitQueue;

/// `count` buffers of `size` bytes each, in one allocation.
///
/// Buffer `idx` starts `idx * size` bytes into the block, and every buffer is
/// aligned to `align` (not just the first), since `size` is a multiple of it.
/// The memory is never initialized, and only handed out as raw pointers.
pub struct BufBlock {
    mem: NonNull<u8>,
    count: u16,
    size: u32,
    align: u8,
    alloc: Box<dyn Allocator>,
}

impl BufBlock {
    /// Fails with `EINVAL` if `count` or `size` is 0, `align` is not a power
    /// of two or `size` is not a multiple of it, and with `ENOMEM` if the
    /// total size overflows.
    pub fn new_in<A>(count: u16, size: u32, align: usize, alloc: A) -> Result<Self, Errno>
    where
        A: Allocator + 'static,
    {
        if count == 0
            || size == 0
            || !align.is_power_of_two()
            || !(size as usize).is_multiple_of(align)
        {
            return Err(Errno::INVAL);
        }

        let bytes = (count as usize)
            .checked_mul(size as usize)
            .ok_or(Errno::NOMEM)?;
        let layout = Layout::from_size_align(bytes, align).map_err(|_| Errno::NOMEM)?;

        let mem = alloc
            .allocate(layout)
            .map_err(|_| Errno::NOMEM)?
            .cast::<u8>();

        Ok(Self {
            mem,
            count,
            size,
            align: align.trailing_zeros() as u8,
            alloc: Box::new(alloc),
        })
    }

    pub const fn count(&self) -> u16 {
        self.count
    }

    pub const fn size(&self) -> u32 {
        self.size
    }

    pub const fn align(&self) -> usize {
        1 << self.align
    }

    /// The start of the block, which is also the start of buffer 0.
    pub const fn as_ptr(&self) -> NonNull<u8> {
        self.mem
    }

    /// The size of the whole block, e.g. to register it as one buffer.
    pub const fn len(&self) -> usize {
        self.count as usize * self.size as usize
    }

    /// The start of buffer `idx`, or `None` if it is out of bounds.
    pub const fn get(&self, idx: u16) -> Option<NonNull<u8>> {
        if idx < self.count {
            // SAFETY: just checked
            Some(unsafe { self.get_unchecked(idx) })
        } else {
            None
        }
    }

    /// The start of buffer `idx`.
    ///
    /// # Safety
    /// `idx` must be below [`Self::count`].
    pub const unsafe fn get_unchecked(&self, idx: u16) -> NonNull<u8> {
        debug_assert!(idx < self.count);
        // SAFETY: `idx < count`, so within the allocation
        unsafe { self.mem.add(idx as usize * self.size as usize) }
    }

    const fn layout(&self) -> Layout {
        // SAFETY: checked in `new_in`
        unsafe { Layout::from_size_align_unchecked(self.len(), self.align()) }
    }
}

impl Drop for BufBlock {
    fn drop(&mut self) {
        // SAFETY: allocated in `new_in` with this layout
        unsafe { self.alloc.deallocate(self.mem, self.layout()) };
    }
}

const EMPTY: u16 = u16::MAX;

/// Wraps a `BufBlock` with a free list, allowing efficiently popping and pushing
/// buffers from/to the block. Tasks can also wait for a buffer to be released
/// (see [`Self::poll_take`]).
pub struct FreeListBlock {
    block: BufBlock,
    head: Cell<u16>,
    waiters: RefCell<WaitQueue<u16>>,
}

impl FreeListBlock {
    /// Fails with `EINVAL` if the buffers are not aligned to 2 bytes, since a
    /// free buffer holds the index of the next one in its first 2 bytes.
    pub fn wrap(block: BufBlock) -> Result<Self, Errno> {
        // `size` is a multiple of `align`, so this also makes it at least 2
        if block.align() < mem::align_of::<u16>() {
            return Err(Errno::INVAL);
        }

        let count = block.count();
        for idx in 0..count {
            let next = if idx + 1 == count { EMPTY } else { idx + 1 };
            // SAFETY: `idx < count`, and nothing else has the memory yet
            unsafe { Self::write_next(&block, idx, next) };
        }

        Ok(Self {
            block,
            head: Cell::new(0),
            waiters: RefCell::new(WaitQueue::new()),
        })
    }

    pub const fn count(&self) -> u16 {
        self.block.count()
    }

    pub const fn size(&self) -> u32 {
        self.block.size()
    }

    /// The underlying memory, e.g. to register it.
    pub const fn block(&self) -> &BufBlock {
        &self.block
    }

    /// The buffer after `idx` on the free list.
    ///
    /// # Safety
    /// `idx` must be on the free list.
    const unsafe fn next(&self, idx: u16) -> u16 {
        // SAFETY: free buffers are below `count`, aligned to 2 bytes (checked in
        // `wrap`) and hold their link, written by `wrap` or `release`
        unsafe { self.block.get_unchecked(idx).cast::<u16>().read() }
    }

    /// Links `next` after buffer `idx`.
    ///
    /// # Safety
    /// `idx` must be below `count`, and nothing else may use the buffer: it is
    /// about to go on the free list.
    const unsafe fn write_next(block: &BufBlock, idx: u16, next: u16) {
        // SAFETY: in bounds and unused (see above), and `block` is aligned to 2
        // bytes (checked in `wrap`), so the link fits and is aligned
        unsafe { block.get_unchecked(idx).cast::<u16>().write(next) };
    }

    /// Takes a free buffer, the most recently released one first since it is
    /// the most likely to still be in the cache.
    pub fn pop(&self) -> Option<(NonNull<u8>, u16)> {
        let idx = self.head.get();
        if idx == EMPTY {
            return None;
        }

        // SAFETY: `idx` is the head of the free list, so on it and below `count`
        self.head.set(unsafe { self.next(idx) });
        Some((unsafe { self.block.get_unchecked(idx) }, idx))
    }

    /// Gives buffer `idx` back: to the oldest waiting task, which is woken, or
    /// to the free list if nobody waits.
    pub fn release(&self, idx: u16) {
        match self.waiters.borrow_mut().notify(idx) {
            Ok(waker) => waker.wake(),
            Err(idx) => {
                // SAFETY: only valid indices are released, by the one owner of
                // the buffer, which gives it up here
                unsafe { Self::write_next(&self.block, idx, self.head.get()) };
                self.head.set(idx);
            }
        }
    }

    /// Polls for a buffer on behalf of a future, which keeps `key` (initially
    /// `None`) as its place in the queue between polls.
    ///
    /// The first poll takes a free buffer or queues the task. Waiters are
    /// served in order: a released buffer is handed to the oldest one, so it
    /// can't be taken by [`Self::pop`] in between.
    pub fn poll_take(&self, key: &mut Option<u32>, cx: &Context<'_>) -> Poll<(NonNull<u8>, u16)> {
        let Some(waiter) = *key else {
            // nobody waits while the free list has buffers, so this can't jump the queue
            if let Some(buf) = self.pop() {
                return Poll::Ready(buf);
            }
            *key = Some(self.waiters.borrow_mut().register(cx.waker().clone()));
            return Poll::Pending;
        };

        let Some(idx) = self.waiters.borrow_mut().poll(waiter, cx.waker()) else {
            return Poll::Pending;
        };
        *key = None;
        // SAFETY: only valid indices are released
        Poll::Ready((unsafe { self.block.get_unchecked(idx) }, idx))
    }

    /// Gives up the place `key` from [`Self::poll_take`], e.g. when its future
    /// is dropped, and passes on a buffer it was handed but didn't collect.
    pub fn cancel_take(&self, key: &mut Option<u32>) {
        let Some(waiter) = key.take() else {
            return;
        };

        let handed = self.waiters.borrow_mut().cancel(waiter);
        if let Some(idx) = handed {
            self.release(idx);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    use std::{
        rc::Rc,
        sync::{
            Arc,
            atomic::{AtomicBool, Ordering},
        },
        task::{Wake, Waker},
    };

    use allocator_api2::alloc::{AllocError, Global};

    /// Refuses every allocation.
    struct Failing;

    unsafe impl Allocator for Failing {
        fn allocate(&self, _: Layout) -> Result<NonNull<[u8]>, AllocError> {
            Err(AllocError)
        }

        unsafe fn deallocate(&self, _: NonNull<u8>, _: Layout) {
            unreachable!("nothing was allocated");
        }
    }

    #[derive(Default)]
    struct Log {
        allocated: Cell<Option<Layout>>,
        freed: Cell<Option<Layout>>,
    }

    /// Allocates from `Global`, recording the layouts in the shared log.
    struct Tracking(Rc<Log>);

    unsafe impl Allocator for Tracking {
        fn allocate(&self, layout: Layout) -> Result<NonNull<[u8]>, AllocError> {
            self.0.allocated.set(Some(layout));
            Global.allocate(layout)
        }

        unsafe fn deallocate(&self, ptr: NonNull<u8>, layout: Layout) {
            self.0.freed.set(Some(layout));
            // SAFETY: forwarded from the caller, allocated by `Global`
            unsafe { Global.deallocate(ptr, layout) };
        }
    }

    fn free_list(count: u16, size: u32) -> FreeListBlock {
        FreeListBlock::wrap(BufBlock::new_in(count, size, 2, Global).unwrap()).unwrap()
    }

    #[test]
    fn accessors() {
        let block = BufBlock::new_in(3, 96, 32, Global).unwrap();
        assert_eq!(block.count(), 3);
        assert_eq!(block.size(), 96);
        assert_eq!(block.align(), 32);
        assert_eq!(block.len(), 3 * 96);
        assert_eq!(block.get(0), Some(block.as_ptr()));
        assert_eq!(block.as_ptr().addr().get() % 32, 0);
    }

    #[test]
    fn every_byte_is_writable() {
        // miri flags any write outside the allocation
        let block = BufBlock::new_in(3, 24, 8, Global).unwrap();
        for idx in 0..3 {
            let buf = block.get(idx).unwrap();
            // SAFETY: the buffer is `size` bytes inside the block
            unsafe { buf.write_bytes(idx as u8, 24) };
        }

        // SAFETY: every byte was just written
        let all = unsafe { core::slice::from_raw_parts(block.as_ptr().as_ptr(), block.len()) };
        for (idx, chunk) in all.chunks(24).enumerate() {
            assert!(chunk.iter().all(|&byte| byte == idx as u8));
        }
    }

    #[test]
    fn single_byte_buffers() {
        let block = BufBlock::new_in(5, 1, 1, Global).unwrap();
        for idx in 0..5 {
            assert_eq!(
                block.get(idx).unwrap().addr().get(),
                block.as_ptr().addr().get() + idx as usize
            );
        }
        assert_eq!(block.get(5), None);
        assert_eq!(block.get(u16::MAX), None);
    }

    #[test]
    fn frees_with_the_allocated_layout() {
        let log = Rc::new(Log::default());
        let block = BufBlock::new_in(4, 64, 64, Tracking(log.clone())).unwrap();

        let layout = Layout::from_size_align(4 * 64, 64).unwrap();
        assert_eq!(log.allocated.get(), Some(layout));
        assert_eq!(log.freed.get(), None);

        drop(block);
        assert_eq!(log.freed.get(), Some(layout));
    }

    #[test]
    fn allocation_failure_is_nomem() {
        assert_eq!(
            BufBlock::new_in(4, 64, 64, Failing).err(),
            Some(Errno::NOMEM)
        );
    }

    #[test]
    fn rejected_layouts_do_not_allocate() {
        let log = Rc::new(Log::default());
        assert!(BufBlock::new_in(0, 64, 64, Tracking(log.clone())).is_err());
        assert_eq!(log.allocated.get(), None);
    }

    #[test]
    fn free_list_pops_in_index_order() {
        let list = free_list(4, 16);
        assert_eq!(list.count(), 4);
        assert_eq!(list.size(), 16);

        for idx in 0..4 {
            let (ptr, bid) = list.pop().unwrap();
            assert_eq!(bid, idx);
            assert_eq!(Some(ptr), list.block.get(idx));
        }
        assert_eq!(list.pop(), None);
        // stays empty
        assert_eq!(list.pop(), None);
    }

    #[test]
    fn free_list_is_lifo() {
        let list = free_list(4, 16);
        while list.pop().is_some() {}

        list.release(2);
        list.release(0);
        list.release(3);
        let order: Vec<_> = core::iter::from_fn(|| list.pop().map(|(_, bid)| bid)).collect();
        assert_eq!(order, [3, 0, 2]);
    }

    #[test]
    fn free_list_interleaved() {
        let list = free_list(3, 16);
        let (_, a) = list.pop().unwrap();
        let (_, b) = list.pop().unwrap();

        // the returned buffer comes out before the never used one
        list.release(a);
        assert_eq!(list.pop().map(|(_, bid)| bid), Some(a));
        assert_eq!(list.pop().map(|(_, bid)| bid), Some(2));
        assert_eq!(list.pop(), None);

        list.release(b);
        assert_eq!(list.pop().map(|(_, bid)| bid), Some(b));
        assert_eq!(list.pop(), None);
    }

    #[test]
    fn free_list_refills() {
        let list = free_list(3, 16);
        for _ in 0..3 {
            let mut bids: Vec<_> = core::iter::from_fn(|| list.pop().map(|(_, bid)| bid)).collect();
            assert_eq!(bids.len(), 3);
            for &bid in &bids {
                list.release(bid);
            }

            bids.sort_unstable();
            assert_eq!(bids, [0, 1, 2]);
        }
    }

    #[test]
    fn free_list_single_buffer() {
        let list = free_list(1, 16);
        let (ptr, bid) = list.pop().unwrap();
        assert_eq!((ptr, bid), (list.block.as_ptr(), 0));
        assert_eq!(list.pop(), None);

        list.release(0);
        assert_eq!(list.pop(), Some((ptr, 0)));
    }

    /// Polls a take whose place is `key` with a fresh waker, returning the
    /// bid and whether the waker was woken by the time of the next call.
    fn poll_take(list: &FreeListBlock, key: &mut Option<u32>) -> (Poll<u16>, Arc<Woken>) {
        let woken = Arc::new(Woken::default());
        let waker = Waker::from(woken.clone());
        let res = list.poll_take(key, &Context::from_waker(&waker));
        (res.map(|(_, bid)| bid), woken)
    }

    #[derive(Default)]
    struct Woken(AtomicBool);

    impl Wake for Woken {
        fn wake(self: Arc<Self>) {
            self.0.store(true, Ordering::Relaxed);
        }
    }

    impl Woken {
        fn get(&self) -> bool {
            self.0.load(Ordering::Relaxed)
        }
    }

    #[test]
    fn take_pops_when_free() {
        let list = free_list(2, 16);
        let mut key = None;
        assert_eq!(poll_take(&list, &mut key).0, Poll::Ready(0));
        assert_eq!(key, None);
    }

    #[test]
    fn release_hands_off_to_the_oldest_waiter() {
        let list = free_list(1, 16);
        let (ptr, bid) = list.pop().unwrap();

        let (mut a, mut b) = (None, None);
        let (res, woken_a) = poll_take(&list, &mut a);
        assert_eq!(res, Poll::Pending);
        let (res, woken_b) = poll_take(&list, &mut b);
        assert_eq!(res, Poll::Pending);

        list.release(bid);
        assert!(woken_a.get() && !woken_b.get());
        // handed over, not on the free list
        assert_eq!(list.pop(), None);
        assert_eq!(poll_take(&list, &mut b).0, Poll::Pending);

        let woken = Arc::new(Woken::default());
        let waker = Waker::from(woken);
        assert_eq!(
            list.poll_take(&mut a, &Context::from_waker(&waker)),
            Poll::Ready((ptr, bid))
        );
        assert_eq!(a, None);
        list.cancel_take(&mut b);
    }

    #[test]
    fn cancelled_waiter_passes_the_buffer_on() {
        let list = free_list(1, 16);
        let (_, bid) = list.pop().unwrap();

        let (mut a, mut b) = (None, None);
        let _ = poll_take(&list, &mut a);
        let (_, woken_b) = poll_take(&list, &mut b);

        list.release(bid);
        list.cancel_take(&mut a);
        assert_eq!(a, None);
        assert!(woken_b.get());
        assert_eq!(poll_take(&list, &mut b).0, Poll::Ready(bid));
    }

    #[test]
    fn cancelled_last_waiter_frees_the_buffer() {
        let list = free_list(1, 16);
        let (_, bid) = list.pop().unwrap();

        let mut key = None;
        let _ = poll_take(&list, &mut key);
        list.release(bid);
        list.cancel_take(&mut key);

        assert_eq!(list.pop().map(|(_, bid)| bid), Some(bid));
        // cancelling again (or without a place) does nothing
        list.cancel_take(&mut key);
    }

    #[test]
    fn free_list_needs_aligned_links() {
        let block = BufBlock::new_in(2, 4, 1, Global).unwrap();
        assert_eq!(FreeListBlock::wrap(block).err(), Some(Errno::INVAL));
    }

    #[test]
    #[cfg_attr(miri, ignore = "65535 pops take ~40s, and only check the indices")]
    fn free_list_max_count() {
        // the last index is one below the `EMPTY` sentinel
        let list = free_list(u16::MAX, 2);
        for idx in 0..u16::MAX {
            assert_eq!(list.pop().map(|(_, bid)| bid), Some(idx));
        }
        assert_eq!(list.pop(), None);

        list.release(u16::MAX - 1);
        assert_eq!(list.pop().map(|(_, bid)| bid), Some(u16::MAX - 1));
    }

    #[test]
    fn buffers_are_aligned_and_disjoint() {
        let block = BufBlock::new_in(4, 4096, 4096, Global).unwrap();
        for idx in 0..4 {
            let buf = block.get(idx).unwrap();
            assert_eq!(buf.addr().get() % 4096, 0);
            assert_eq!(
                buf.addr().get() - block.as_ptr().addr().get(),
                idx as usize * 4096
            );
        }
        assert_eq!(block.get(4), None);
        assert_eq!(block.len(), 4 * 4096);
    }

    #[test]
    fn rejects_bad_layouts() {
        assert_eq!(
            BufBlock::new_in(0, 64, 64, Global).err(),
            Some(Errno::INVAL)
        );
        assert_eq!(BufBlock::new_in(4, 0, 64, Global).err(), Some(Errno::INVAL));
        assert_eq!(
            BufBlock::new_in(4, 64, 48, Global).err(),
            Some(Errno::INVAL)
        );
        assert_eq!(
            BufBlock::new_in(4, 100, 64, Global).err(),
            Some(Errno::INVAL)
        );
        // the alignment is above the size, so it can't be a multiple of it
        assert_eq!(
            BufBlock::new_in(4, 64, 128, Global).err(),
            Some(Errno::INVAL)
        );
        assert_eq!(BufBlock::new_in(4, 64, 0, Global).err(), Some(Errno::INVAL));
    }
}
