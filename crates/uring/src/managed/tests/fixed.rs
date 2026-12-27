use std::{
    mem::size_of,
    pin::{Pin, pin},
    sync::Arc,
    task::{Context, Poll},
};

use allocator_api2::alloc::Global;
use rustix::{
    io::{self, Errno},
    param::page_size,
    pipe,
};

use crate::managed::{
    Op, Uring,
    buffer::IoBufExt,
    group::{
        BufOptions, Fixed, FixedBuf, GroupBuf, GroupPool, SelectBuf, SelectOptions, SelectPool,
        TakeGroupBuf,
    },
    ops::{Read, ReadFixed, ReadSelect, Write, WriteFixed},
    tests::{TestRing, TestWaker, block_on, run_own},
};

#[test]
fn lease_is_small() {
    assert_eq!(size_of::<GroupBuf>(), 32);
    assert_eq!(size_of::<GroupBuf<Fixed>>(), 32);
    assert_eq!(size_of::<SelectBuf>(), 24);
    assert_eq!(size_of::<SelectBuf<Fixed>>(), 24);
    assert_eq!(size_of::<SelectPool<Fixed>>(), 8);
}

#[test]
fn no_table_by_default() {
    let ring = TestRing::new();
    assert_eq!(GroupPool::new_fixed(1, 16, &ring).err(), Some(Errno::NXIO));
}

#[test]
fn table_too_large() {
    assert_eq!(
        Uring::options()
            .with_fixed_buffers((1 << 14) + 1)
            .build()
            .err(),
        Some(Errno::INVAL)
    );
}

#[test]
fn fills_every_slot() {
    let ring = TestRing::with_fixed_buffers(2);
    let a = GroupPool::new_fixed(1, 16, &ring).unwrap();
    let b = GroupPool::new_fixed(1, 16, &ring).unwrap();

    let (a, b) = (a.try_take().unwrap(), b.try_take().unwrap());
    assert_ne!(a.fixed_slot(), b.fixed_slot());
    assert!(a.fixed_slot() < 2 && b.fixed_slot() < 2);

    assert_eq!(GroupPool::new_fixed(1, 16, &ring).err(), Some(Errno::NXIO));
}

#[test]
fn bad_layout_takes_no_slot() {
    let ring = TestRing::with_fixed_buffers(1);
    for align in [64, 3] {
        let pool = GroupPool::with_options_fixed(BufOptions::new(1, 100).with_align(align), &ring);
        assert_eq!(pool.err(), Some(Errno::INVAL));
    }
    // above the kernel's 1 GiB, rejected before allocating
    assert_eq!(
        GroupPool::new_fixed(2, 1 << 30, &ring).err(),
        Some(Errno::INVAL)
    );

    // the only slot is still free
    assert!(GroupPool::new_fixed(1, 16, &ring).is_ok());
}

#[test]
fn slot_is_kept_until_last_buffer_drops() {
    let ring = TestRing::with_fixed_buffers(1);
    let pool = GroupPool::new_fixed(1, 16, &ring).unwrap();
    let buf = pool.try_take().unwrap();

    // the buffer still holds the block, and so the slot
    drop(pool);
    assert_eq!(GroupPool::new_fixed(1, 16, &ring).err(), Some(Errno::NXIO));

    drop(buf);
    let pool = GroupPool::new_fixed(1, 16, &ring).unwrap();
    assert_eq!(pool.try_take().unwrap().fixed_slot(), 0);
}

#[test]
fn single_buffer() {
    let ring = TestRing::with_fixed_buffers(1);
    let buf = FixedBuf::with_align_in(page_size() as u32, page_size(), &ring, Global).unwrap();
    assert_eq!(buf.as_ptr().addr() % page_size(), 0);
    assert_eq!(buf.capacity(), page_size());
    assert!(buf.is_empty());

    // the pool handle is gone, so dropping the buffer frees the slot
    drop(buf);
    assert!(FixedBuf::new(16, &ring).is_ok());
}

#[test]
fn buffers_are_aligned_and_distinct() {
    let ring = TestRing::with_fixed_buffers(1);
    let options = BufOptions::new(2, page_size() as u32).with_align(page_size());
    let pool = GroupPool::with_options_fixed(options, &ring).unwrap();
    let a = pool.try_take().unwrap();
    let b = pool.try_take().unwrap();

    assert_eq!(a.as_ptr().addr() % page_size(), 0);
    assert_eq!(b.as_ptr().addr() % page_size(), 0);
    assert_ne!(a.as_ptr(), b.as_ptr());
    assert_eq!(a.capacity(), page_size());

    // the whole block is one slot
    assert_eq!(a.fixed_slot(), b.fixed_slot());
}

#[test]
fn empty_until_returned() {
    let ring = TestRing::with_fixed_buffers(1);
    let pool = GroupPool::new_fixed(2, 16, &ring).unwrap();
    let a = pool.try_take().unwrap();
    let _b = pool.try_take().unwrap();
    assert!(pool.try_take().is_none());

    let ptr = a.as_ptr();
    drop(a);

    // the last returned buffer comes out first
    assert_eq!(pool.try_take().unwrap().as_ptr(), ptr);
}

#[test]
fn extend_and_clear() {
    let ring = TestRing::with_fixed_buffers(1);
    let mut buf = FixedBuf::new(8, &ring).unwrap();
    assert!(buf.is_empty());

    buf.extend_from_slice(b"abc");
    buf.extend_from_slice(b"de");
    assert_eq!(&*buf, b"abcde");
    assert_eq!(buf.spare_capacity_mut().len(), 3);

    buf[0] = b'x';
    assert_eq!(&*buf, b"xbcde");

    buf.clear();
    assert!(buf.is_empty());
}

#[test]
#[should_panic = "does not fit"]
fn extend_past_capacity_panics() {
    let ring = TestRing::with_fixed_buffers(1);
    FixedBuf::new(4, &ring).unwrap().extend_from_slice(b"hello");
}

#[test]
fn write_then_read() {
    let ring = TestRing::with_fixed_buffers(1);
    let pool = GroupPool::new_fixed(2, 16, &ring).unwrap();
    let (rx, tx) = pipe::pipe().unwrap();

    let mut out = pool.try_take().unwrap();
    out.extend_from_slice(b"hello");
    let (out, res) = block_on(&ring, pin!(Write::new(&tx, out).run_on(ring.clone())));
    assert_eq!(res, Ok(5));
    assert_eq!(&*out, b"hello");

    let buf = pool.try_take().unwrap();
    let (buf, res) = block_on(&ring, pin!(Read::new(&rx, buf).run_on(ring.clone())));
    assert_eq!(res, Ok(5));
    assert_eq!(&*buf, b"hello");
}

#[test]
fn read_replaces_contents() {
    let ring = TestRing::with_fixed_buffers(1);
    let (rx, tx) = pipe::pipe().unwrap();
    io::write(&tx, b"new").unwrap();

    let mut buf = FixedBuf::new(16, &ring).unwrap();
    buf.extend_from_slice(b"old contents");
    let (buf, res) = block_on(&ring, pin!(Read::new(&rx, buf).run_on(ring.clone())));
    assert_eq!(res, Ok(3));
    assert_eq!(&*buf, b"new");
}

#[test]
fn cancelled_read_returns_buffer_after_final_cqe() {
    let ring = TestRing::with_fixed_buffers(1);
    let pool = GroupPool::new_fixed(1, 16, &ring).unwrap();
    let (rx, _tx) = pipe::pipe().unwrap();

    let mut fut = Box::pin(Read::new(&rx, pool.try_take().unwrap()).run_on(ring.clone()));
    let tw = TestWaker::new();
    assert!(
        fut.as_mut()
            .poll(&mut Context::from_waker(&tw.waker()))
            .is_pending()
    );
    drop(fut);

    // the kernel may still write into it until the cancelled read completes
    assert!(pool.try_take().is_none());

    ring.drain();
    assert!(pool.try_take().is_some());
}

#[test]
fn pool_dropped_while_read_in_flight() {
    let ring = TestRing::with_fixed_buffers(1);
    let pool = GroupPool::new_fixed(1, 16, &ring).unwrap();
    let (rx, _tx) = pipe::pipe().unwrap();

    let mut fut = Box::pin(Read::new(&rx, pool.try_take().unwrap()).run_on(ring.clone()));
    let tw = TestWaker::new();
    let _ = fut.as_mut().poll(&mut Context::from_waker(&tw.waker()));
    drop(fut);
    drop(pool);

    // the cancellation keeps the memory and the slot alive until the read is
    // done
    assert_eq!(GroupPool::new_fixed(1, 16, &ring).err(), Some(Errno::NXIO));
    ring.drain();
    assert!(GroupPool::new_fixed(1, 16, &ring).is_ok());
}

#[test]
fn fixed_write_then_read() {
    let ring = TestRing::with_fixed_buffers(1);
    let pool = GroupPool::new_fixed(2, 16, &ring).unwrap();
    let (rx, tx) = pipe::pipe().unwrap();

    // the second buffer starts in the middle of the slot
    let (a, b) = (pool.try_take().unwrap(), pool.try_take().unwrap());
    drop(a);

    let mut out = b;
    out.extend_from_slice(b"hello");
    let fut = WriteFixed::new(&tx, out).run_on(ring.clone());
    let (out, res) = block_on(&ring, pin!(fut));
    assert_eq!(res, Ok(5));

    let fut = ReadFixed::new(&rx, pool.try_take().unwrap()).run_on(ring.clone());
    let (buf, res) = block_on(&ring, pin!(fut));
    assert_eq!(res, Ok(5));
    assert_eq!(&*buf, b"hello");
    drop(out);
}

#[test]
fn fixed_write_view() {
    let ring = TestRing::with_fixed_buffers(1);
    let (rx, tx) = pipe::pipe().unwrap();

    let mut buf = FixedBuf::new(16, &ring).unwrap();
    buf.extend_from_slice(b"hello");
    let fut = WriteFixed::new(&tx, buf.view(1..4)).run_on(ring.clone());
    let (_, res) = block_on(&ring, pin!(fut));
    assert_eq!(res, Ok(3));

    let mut out = [0u8; 3];
    io::read(&rx, &mut out).unwrap();
    assert_eq!(&out, b"ell");
}

#[test]
fn fixed_read_into_view() {
    let ring = TestRing::with_fixed_buffers(1);
    let (rx, tx) = pipe::pipe().unwrap();
    io::write(&tx, b"abcdef").unwrap();

    // a view doesn't track what was read, so read over initialized bytes
    let mut buf = FixedBuf::new(16, &ring).unwrap();
    buf.extend_from_slice(b"xxxxxxxx");
    let fut = ReadFixed::new(&rx, buf.view(2..6)).run_on(ring.clone());
    let (view, res) = block_on(&ring, pin!(fut));
    assert_eq!(res, Ok(4));
    assert_eq!(&*view.into_inner(), b"xxabcdxx");
}

#[test]
fn cancelled_fixed_read_returns_buffer_after_final_cqe() {
    let ring = TestRing::with_fixed_buffers(1);
    let pool = GroupPool::new_fixed(1, 16, &ring).unwrap();
    let (rx, _tx) = pipe::pipe().unwrap();

    let buf = pool.try_take().unwrap();
    let mut fut = Box::pin(ReadFixed::new(&rx, buf).run_on(ring.clone()));
    let tw = TestWaker::new();
    assert!(
        fut.as_mut()
            .poll(&mut Context::from_waker(&tw.waker()))
            .is_pending()
    );
    drop(fut);
    drop(pool);

    // the cancellation holds the buffer, so also the block and its slot
    assert_eq!(GroupPool::new_fixed(1, 16, &ring).err(), Some(Errno::NXIO));
    ring.drain();
    assert!(GroupPool::new_fixed(1, 16, &ring).is_ok());
}

#[test]
fn ring_drop_with_live_pool() {
    let ring = TestRing::with_fixed_buffers(1);
    let pool = GroupPool::new_fixed(1, 16, &ring).unwrap();
    let buf = pool.try_take().unwrap();
    drop(ring);
    drop(pool);
    drop(buf);
}

fn poll_take(fut: &mut TakeGroupBuf<Fixed>, tw: &Arc<TestWaker>) -> Poll<GroupBuf<Fixed>> {
    Pin::new(fut).poll(&mut Context::from_waker(&tw.waker()))
}

#[test]
fn take_is_ready_with_free_buffers() {
    let ring = TestRing::with_fixed_buffers(1);
    let pool = GroupPool::new_fixed(2, 16, &ring).unwrap();
    let tw = TestWaker::new();

    let a = poll_take(&mut pool.take(), &tw);
    let b = poll_take(&mut pool.take(), &tw);
    assert!(a.is_ready() && b.is_ready());
    assert!(pool.try_take().is_none());
}

#[test]
fn take_waits_until_returned() {
    let ring = TestRing::with_fixed_buffers(1);
    let pool = GroupPool::new_fixed(1, 16, &ring).unwrap();
    let held = pool.try_take().unwrap();
    let ptr = held.as_ptr();

    let tw = TestWaker::new();
    let mut take = pool.take();
    assert!(poll_take(&mut take, &tw).is_pending());
    assert!(poll_take(&mut take, &tw).is_pending());
    assert!(!tw.was_woken());

    drop(held);
    assert!(tw.was_woken());
    let Poll::Ready(buf) = poll_take(&mut take, &tw) else {
        panic!("woken without a buffer");
    };
    assert_eq!(buf.as_ptr(), ptr);
    assert!(buf.is_empty());
}

#[test]
fn take_serves_waiters_in_order() {
    let ring = TestRing::with_fixed_buffers(1);
    let pool = GroupPool::new_fixed(1, 16, &ring).unwrap();
    let held = pool.try_take().unwrap();

    let (tw1, tw2) = (TestWaker::new(), TestWaker::new());
    let (mut t1, mut t2) = (pool.take(), pool.take());
    assert!(poll_take(&mut t1, &tw1).is_pending());
    assert!(poll_take(&mut t2, &tw2).is_pending());

    drop(held);
    assert!(tw1.was_woken() && !tw2.was_woken());
    // the second waiter doesn't get it even if polled first
    assert!(poll_take(&mut t2, &tw2).is_pending());
    let Poll::Ready(buf) = poll_take(&mut t1, &tw1) else {
        panic!("first waiter not served");
    };

    drop(buf);
    assert!(tw2.was_woken());
    assert!(poll_take(&mut t2, &tw2).is_ready());
}

#[test]
fn handed_buffer_skips_try_take() {
    let ring = TestRing::with_fixed_buffers(1);
    let pool = GroupPool::new_fixed(1, 16, &ring).unwrap();
    let held = pool.try_take().unwrap();

    let tw = TestWaker::new();
    let mut take = pool.take();
    assert!(poll_take(&mut take, &tw).is_pending());

    drop(held);
    assert!(pool.try_take().is_none());
    assert!(poll_take(&mut pool.take(), &TestWaker::new()).is_pending());
    assert!(poll_take(&mut take, &tw).is_ready());
}

#[test]
fn dropped_waiter_leaves_the_queue() {
    let ring = TestRing::with_fixed_buffers(1);
    let pool = GroupPool::new_fixed(1, 16, &ring).unwrap();
    let held = pool.try_take().unwrap();

    let (tw1, tw2) = (TestWaker::new(), TestWaker::new());
    let (mut t1, mut t2) = (pool.take(), pool.take());
    assert!(poll_take(&mut t1, &tw1).is_pending());
    assert!(poll_take(&mut t2, &tw2).is_pending());
    drop(t1);

    drop(held);
    assert!(tw2.was_woken());
    assert!(poll_take(&mut t2, &tw2).is_ready());
}

#[test]
fn dropped_notified_waiter_passes_the_buffer_on() {
    let ring = TestRing::with_fixed_buffers(1);
    let pool = GroupPool::new_fixed(1, 16, &ring).unwrap();
    let held = pool.try_take().unwrap();

    let (tw1, tw2) = (TestWaker::new(), TestWaker::new());
    let (mut t1, mut t2) = (pool.take(), pool.take());
    assert!(poll_take(&mut t1, &tw1).is_pending());
    assert!(poll_take(&mut t2, &tw2).is_pending());

    drop(held);
    assert!(tw1.was_woken());
    // e.g. lost a select: the buffer it was handed goes to the next waiter
    drop(t1);
    assert!(tw2.was_woken());
    assert!(poll_take(&mut t2, &tw2).is_ready());
}

#[test]
fn dropped_notified_waiter_frees_the_buffer() {
    let ring = TestRing::with_fixed_buffers(1);
    let pool = GroupPool::new_fixed(1, 16, &ring).unwrap();
    let held = pool.try_take().unwrap();

    let tw = TestWaker::new();
    let mut take = pool.take();
    assert!(poll_take(&mut take, &tw).is_pending());
    drop(held);
    drop(take);

    assert!(pool.try_take().is_some());
}

#[test]
fn take_outlives_the_pool() {
    let ring = TestRing::with_fixed_buffers(1);
    let pool = GroupPool::new_fixed(1, 16, &ring).unwrap();
    let held = pool.try_take().unwrap();

    let tw = TestWaker::new();
    let mut take = pool.take();
    assert!(poll_take(&mut take, &tw).is_pending());
    drop(pool);

    drop(held);
    assert!(poll_take(&mut take, &tw).is_ready());
}

#[test]
fn take_waits_for_cancelled_read() {
    let ring = TestRing::with_fixed_buffers(1);
    let pool = GroupPool::new_fixed(1, 16, &ring).unwrap();
    let (rx, _tx) = pipe::pipe().unwrap();

    let mut fut = Box::pin(Read::new(&rx, pool.try_take().unwrap()).run_on(ring.clone()));
    let tw = TestWaker::new();
    assert!(
        fut.as_mut()
            .poll(&mut Context::from_waker(&tw.waker()))
            .is_pending()
    );
    drop(fut);

    let mut take = pool.take();
    assert!(poll_take(&mut take, &tw).is_pending());

    // the buffer is handed over once the cancelled read's final CQE arrives
    ring.drain();
    assert!(tw.was_woken());
    assert!(poll_take(&mut take, &tw).is_ready());
}

#[test]
fn unfixed_pool_needs_no_ring() {
    let ring = TestRing::new();
    let pool = GroupPool::new(2, 16).unwrap();
    let (rx, tx) = pipe::pipe().unwrap();

    let mut buf = pool.try_take().unwrap();
    buf.extend_from_slice(b"hello");
    let (buf, res) = block_on(&ring, pin!(Write::new(&tx, buf).run_on(ring.clone())));
    assert_eq!(res, Ok(5));
    drop(buf);

    let buf = pool.try_take().unwrap();
    let (buf, res) = block_on(&ring, pin!(Read::new(&rx, buf).run_on(ring.clone())));
    assert_eq!(res, Ok(5));
    assert_eq!(&*buf, b"hello");
}

#[test]
fn pool_needs_room_for_the_free_list() {
    let ring = TestRing::with_fixed_buffers(1);
    assert_eq!(GroupPool::new(2, 1).err(), Some(Errno::INVAL));
    assert_eq!(GroupPool::new(2, 3).err(), Some(Errno::INVAL));
    assert_eq!(
        GroupPool::with_options(BufOptions::new(2, 4).with_align(1)).err(),
        Some(Errno::INVAL)
    );
    assert_eq!(FixedBuf::new(3, &ring).err(), Some(Errno::INVAL));

    // rejected before registering, so the only slot is still free
    assert_eq!(
        GroupPool::with_options_fixed(BufOptions::new(2, 4).with_align(1), &ring).err(),
        Some(Errno::INVAL)
    );
    assert!(FixedBuf::new(2, &ring).is_ok());
}

#[test]
fn fixed_select_pool_takes_a_slot() {
    let ring = TestRing::with_fixed_buffers(1);
    assert_eq!(
        SelectPool::with_options(
            BufOptions::new(2, 1 << 30),
            SelectOptions::new().fixed(),
            &ring
        )
        .err(),
        Some(Errno::INVAL)
    );

    let pool =
        SelectPool::with_options(BufOptions::new(2, 16), SelectOptions::new().fixed(), &ring)
            .unwrap();
    assert_eq!(GroupPool::new_fixed(1, 16, &ring).err(), Some(Errno::NXIO));
    assert_eq!(
        SelectPool::with_options(BufOptions::new(1, 16), SelectOptions::new().fixed(), &ring).err(),
        Some(Errno::NXIO)
    );

    // freed with the group, once the last handle is gone
    drop(pool);
    assert!(
        SelectPool::with_options(BufOptions::new(1, 16), SelectOptions::new().fixed(), &ring)
            .is_ok()
    );
}

#[test]
fn select_then_write_fixed() {
    let ring = TestRing::with_fixed_buffers(1);
    let pool =
        SelectPool::with_options(BufOptions::new(2, 16), SelectOptions::new().fixed(), &ring)
            .unwrap();
    let (rx, tx) = pipe::pipe().unwrap();
    let (out_rx, out_tx) = pipe::pipe().unwrap();
    io::write(&tx, b"hello").unwrap();

    let buf = block_on(&ring, pin!(run_own(ReadSelect::new(&rx, &pool), &ring))).unwrap();
    assert_eq!(&*buf, b"hello");

    let fut = WriteFixed::new(&out_tx, buf.view(1..)).run_on(ring.clone());
    let (buf, res) = block_on(&ring, pin!(fut));
    assert_eq!(res, Ok(4));
    drop(buf);

    let mut out = [0u8; 4];
    io::read(&out_rx, &mut out).unwrap();
    assert_eq!(&out, b"ello");
}

#[test]
#[cfg(debug_assertions)]
fn fixed_buf_on_another_ring_panics() {
    use super::poll_panics;
    use crate::managed::UringProxy;

    let ring = TestRing::with_fixed_buffers(1);
    let other = TestRing::with_fixed_buffers(1);
    let (_rx, tx) = pipe::pipe().unwrap();

    let mut buf = FixedBuf::new(16, &ring).unwrap();
    buf.extend_from_slice(b"hello");
    {
        let fut = pin!(WriteFixed::new(&tx, buf).run_on(other.clone()));
        assert!(poll_panics(fut));
    }
    assert!(other.is_done());
}
