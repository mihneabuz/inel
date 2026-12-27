use std::{
    pin::{Pin, pin},
    sync::Arc,
    task::{Context, Poll},
    thread,
    time::Duration,
};

use rustix::{
    fs::{self, Mode, OFlags},
    io::{self, Errno},
    pipe,
};

use crate::managed::{
    Op, UringProxy,
    fd::IoSrc,
    group::{BufOptions, Fixed, Ordered, RecycledSince, SelectBuf, SelectOptions, SelectPool},
    ops::{ReadSelect, Write},
    tests::{BadFd, Nop, TestRing, TestWaker, block_on, run_own},
};

fn read(ring: &TestRing, src: &impl IoSrc, group: &SelectPool) -> ReadResult {
    let fut = pin!(run_own(ReadSelect::new(src, group), ring));
    block_on(ring, fut)
}

type ReadResult = Result<SelectBuf, Errno>;

/// Polls `fut` once, which submits it.
fn submit<F: Future>(fut: Pin<&mut F>) {
    let tw = TestWaker::new();
    let waker = tw.waker();
    assert!(fut.poll(&mut Context::from_waker(&waker)).is_pending());
}

#[test]
fn read_select() {
    let ring = TestRing::new();
    let group = SelectPool::new(4, 16, &ring).unwrap();
    let (rx, tx) = pipe::pipe().unwrap();
    io::write(&tx, b"hello").unwrap();

    let buf = read(&ring, &rx, &group).unwrap();
    assert_eq!(&*buf, b"hello");
}

#[test]
fn echo() {
    let ring = TestRing::new();
    let group = SelectPool::new(1, 16, &ring).unwrap();
    let (rx, tx) = pipe::pipe().unwrap();
    let (out_rx, out_tx) = pipe::pipe().unwrap();
    io::write(&tx, b"hello").unwrap();

    let buf = read(&ring, &rx, &group).unwrap();
    let fut = pin!(Write::new(&out_tx, buf).run_on(ring.clone()));
    let (buf, res) = block_on(&ring, fut);
    assert_eq!(res, Ok(5));
    assert_eq!(&*buf, b"hello");

    let mut out = [0u8; 5];
    io::read(&out_rx, &mut out).unwrap();
    assert_eq!(&out, b"hello");

    // the only buffer goes back to the ring
    drop(buf);
    io::write(&tx, b"again").unwrap();
    assert_eq!(&*read(&ring, &rx, &group).unwrap(), b"again");
}

#[test]
fn cancelled_write_keeps_buffer_until_final_cqe() {
    let ring = TestRing::new();
    let group = SelectPool::new(1, 16, &ring).unwrap();
    let gid = group.gid();
    let (rx, tx) = pipe::pipe().unwrap();
    io::write(&tx, b"hello").unwrap();
    let buf = read(&ring, &rx, &group).unwrap();

    // a full pipe blocks the write
    let (_out_rx, out_tx) = pipe::pipe().unwrap();
    rustix::fs::fcntl_setfl(&out_tx, rustix::fs::OFlags::NONBLOCK).unwrap();
    while io::write(&out_tx, &[0; 4096]).is_ok() {}
    rustix::fs::fcntl_setfl(&out_tx, rustix::fs::OFlags::empty()).unwrap();

    let mut fut = Box::pin(Write::new(&out_tx, buf).run_on(ring.clone()));
    submit(fut.as_mut());
    drop(fut);
    drop(group);

    // the kernel may still read the buffer, so the cancellation holds it, and
    // with it the last handle to the group
    let other = SelectPool::new(1, 16, &ring).unwrap();
    assert_ne!(other.gid(), gid);
    drop(other);

    ring.drain();
    assert_eq!(SelectPool::new(1, 16, &ring).unwrap().gid(), gid);
}

#[test]
fn waits_for_data() {
    let ring = TestRing::new();
    let group = SelectPool::new(1, 16, &ring).unwrap();
    let (rx, tx) = pipe::pipe().unwrap();

    let writer = thread::spawn(move || {
        thread::sleep(Duration::from_millis(5));
        io::write(&tx, b"abc").unwrap();
    });

    let buf = read(&ring, &rx, &group).unwrap();
    writer.join().unwrap();
    assert_eq!(&*buf, b"abc");
}

#[test]
fn reads_at_most_one_buffer() {
    let ring = TestRing::new();
    let group = SelectPool::new(2, 4, &ring).unwrap();
    let (rx, tx) = pipe::pipe().unwrap();
    io::write(&tx, b"abcdef").unwrap();

    let first = read(&ring, &rx, &group).unwrap();
    let second = read(&ring, &rx, &group).unwrap();
    assert_eq!(&*first, b"abcd");
    assert_eq!(&*second, b"ef");
}

#[test]
fn eof_gives_empty_buffer() {
    let ring = TestRing::new();
    let group = SelectPool::new(1, 16, &ring).unwrap();
    let (rx, tx) = pipe::pipe().unwrap();
    drop(tx);

    let buf = read(&ring, &rx, &group).unwrap();
    assert!(buf.is_empty());
}

#[test]
fn buffers_are_recycled() {
    let ring = TestRing::new();
    let group = SelectPool::new(2, 16, &ring).unwrap();
    let (rx, tx) = pipe::pipe().unwrap();

    for i in 0..10 {
        io::write(&tx, &[i; 3]).unwrap();
        let buf = read(&ring, &rx, &group).unwrap();
        assert_eq!(&*buf, &[i; 3]);
        drop(buf);
    }
}

#[test]
fn held_buffers_are_not_reused() {
    let ring = TestRing::new();
    let group = SelectPool::new(4, 16, &ring).unwrap();
    let (rx, tx) = pipe::pipe().unwrap();

    let held = (0..4)
        .map(|i| {
            io::write(&tx, &[i; 8]).unwrap();
            read(&ring, &rx, &group).unwrap()
        })
        .collect::<Vec<_>>();

    for (i, buf) in (0..).zip(&held) {
        assert_eq!(&**buf, &[i; 8]);
    }
}

#[test]
fn concurrent_reads_get_different_buffers() {
    let ring = TestRing::new();
    let group = SelectPool::new(2, 16, &ring).unwrap();
    let (rx1, tx1) = pipe::pipe().unwrap();
    let (rx2, tx2) = pipe::pipe().unwrap();

    let mut first = pin!(run_own(ReadSelect::new(&rx1, &group), &ring));
    let mut second = pin!(run_own(ReadSelect::new(&rx2, &group), &ring));
    submit(first.as_mut());
    submit(second.as_mut());

    io::write(&tx2, b"two").unwrap();
    io::write(&tx1, b"one").unwrap();

    let first = block_on(&ring, first).unwrap();
    let second = block_on(&ring, second).unwrap();
    assert_eq!(&*first, b"one");
    assert_eq!(&*second, b"two");
}

#[test]
fn two_groups() {
    let ring = TestRing::new();
    let small = SelectPool::new(1, 2, &ring).unwrap();
    let big = SelectPool::new(1, 16, &ring).unwrap();
    let (rx, tx) = pipe::pipe().unwrap();
    io::write(&tx, b"abcdef").unwrap();

    assert_eq!(&*read(&ring, &rx, &small).unwrap(), b"ab");
    assert_eq!(&*read(&ring, &rx, &big).unwrap(), b"cdef");
}

#[test]
fn no_buffers() {
    let ring = TestRing::new();
    let group = SelectPool::new(1, 8, &ring).unwrap();
    let (rx, tx) = pipe::pipe().unwrap();
    io::write(&tx, b"one").unwrap();

    let held = read(&ring, &rx, &group).unwrap();
    io::write(&tx, b"two").unwrap();
    assert_eq!(read(&ring, &rx, &group).err(), Some(Errno::NOBUFS));

    // nothing was read, so the data is still there once a buffer is back
    drop(held);
    assert_eq!(&*read(&ring, &rx, &group).unwrap(), b"two");
}

#[test]
fn no_buffers_fails_without_waiting() {
    let ring = TestRing::new();
    let group = SelectPool::new(1, 8, &ring).unwrap();
    let (rx, tx) = pipe::pipe().unwrap();
    io::write(&tx, b"one").unwrap();
    let _held = read(&ring, &rx, &group).unwrap();

    // the pipe is empty, but the kernel needs a buffer before it waits
    assert_eq!(read(&ring, &rx, &group).err(), Some(Errno::NOBUFS));
}

#[test]
fn bad_fd_keeps_buffer() {
    let ring = TestRing::new();
    let group = SelectPool::new(1, 8, &ring).unwrap();
    assert_eq!(
        read(&ring, &BadFd::on(&ring), &group).err(),
        Some(Errno::BADF)
    );

    let (rx, tx) = pipe::pipe().unwrap();
    io::write(&tx, b"abc").unwrap();
    assert_eq!(&*read(&ring, &rx, &group).unwrap(), b"abc");
}

#[test]
fn write_only_fd() {
    let ring = TestRing::new();
    let group = SelectPool::new(1, 8, &ring).unwrap();
    let (rx, tx) = pipe::pipe().unwrap();
    assert_eq!(read(&ring, &tx, &group).err(), Some(Errno::BADF));

    io::write(&tx, b"abc").unwrap();
    assert_eq!(&*read(&ring, &rx, &group).unwrap(), b"abc");
}

#[test]
// opening a directory needs -Zmiri-disable-isolation, and miri can't read it
#[cfg_attr(miri, ignore = "miri can't open directories")]
fn error_after_pick_recycles_buffer() {
    let ring = TestRing::new();
    let group = SelectPool::new(1, 8, &ring).unwrap();
    let dir = rustix::fd::OwnedFd::from(std::fs::File::open(".").unwrap());

    // the kernel picks the buffer before the read fails, and hands it back
    // with the error
    for _ in 0..3 {
        let fut = pin!(run_own(ReadSelect::new_at(&dir, &group, 0), &ring));
        assert_eq!(block_on(&ring, fut).err(), Some(Errno::ISDIR));
    }
}

#[test]
fn drop_blocked() {
    let ring = TestRing::new();
    let group = SelectPool::new(1, 8, &ring).unwrap();
    let (rx, tx) = pipe::pipe().unwrap();

    submit(pin!(run_own(ReadSelect::new(&rx, &group), &ring)));
    ring.drain();

    io::write(&tx, b"abc").unwrap();
    assert_eq!(&*read(&ring, &rx, &group).unwrap(), b"abc");
}

#[test]
fn drop_in_flight() {
    let ring = TestRing::new();
    let group = SelectPool::new(1, 128, &ring).unwrap();
    let (rx, tx) = pipe::pipe().unwrap();
    io::write(&tx, &[1; 64]).unwrap();

    let mut fut = Box::pin(run_own(ReadSelect::new(&rx, &group), &ring));
    submit(fut.as_mut());

    // enter the ring so the read reaches the kernel, without reaping it
    let nop = pin!(Nop.run_on(ring.clone()));
    assert_eq!(block_on(&ring, nop), 0);

    drop(fut);
    ring.drain();

    // the read may or may not have happened, but the buffer is back
    io::write(&tx, &[2; 4]).unwrap();
    let buf = read(&ring, &rx, &group).unwrap();
    assert!(buf.ends_with(&[2; 4]));
}

#[test]
fn drop_completed_unread() {
    let ring = TestRing::new();
    let group = SelectPool::new(1, 8, &ring).unwrap();
    let (rx, tx) = pipe::pipe().unwrap();
    io::write(&tx, b"abc").unwrap();

    let tw = TestWaker::new();
    let waker = tw.waker();
    let mut cx = Context::from_waker(&waker);
    {
        let mut fut = pin!(run_own(ReadSelect::new(&rx, &group), &ring));
        assert!(fut.as_mut().poll(&mut cx).is_pending());
        while !tw.was_woken() {
            ring.wait();
        }
    }

    io::write(&tx, b"def").unwrap();
    assert_eq!(&*read(&ring, &rx, &group).unwrap(), b"def");
}

#[test]
fn drop_completed_unread_last_handle() {
    let ring = TestRing::new();
    let group = SelectPool::new(1, 8, &ring).unwrap();
    let (rx, tx) = pipe::pipe().unwrap();
    io::write(&tx, b"abc").unwrap();

    let tw = TestWaker::new();
    let waker = tw.waker();
    let mut cx = Context::from_waker(&waker);
    {
        // the op holds the only handle, so dropping it frees the group while
        // its unread CQE still holds a buffer
        let mut fut = pin!(run_own(ReadSelect::new(&rx, &group), &ring));
        drop(group);
        assert!(fut.as_mut().poll(&mut cx).is_pending());
        while !tw.was_woken() {
            ring.wait();
        }
    }

    ring.drain();
}

#[test]
fn drop_unsubmitted() {
    let ring = TestRing::new();
    let group = SelectPool::new(1, 8, &ring).unwrap();
    let (rx, _tx) = pipe::pipe().unwrap();
    drop(run_own(ReadSelect::new(&rx, &group), &ring));
    // nothing was submitted, so nothing is left to wait for
    ring.drain();
}

#[test]
fn invalid_group() {
    let ring = TestRing::new();
    for (count, size) in [(0, 8), (1, 0), ((1 << 15) + 1, 8)] {
        let group = SelectPool::new(count, size, &ring);
        assert_eq!(group.err(), Some(Errno::INVAL));
    }
}

#[test]
fn clone_outlives_original() {
    let ring = TestRing::new();
    let group = SelectPool::new(1, 8, &ring).unwrap();
    let other = group.clone();
    drop(group);

    let (rx, tx) = pipe::pipe().unwrap();
    for _ in 0..3 {
        io::write(&tx, b"abc").unwrap();
        assert_eq!(&*read(&ring, &rx, &other).unwrap(), b"abc");
    }
}

#[test]
fn buf_outlives_group() {
    let ring = TestRing::new();
    let group = SelectPool::new(2, 8, &ring).unwrap();
    let (rx, tx) = pipe::pipe().unwrap();
    io::write(&tx, b"abc").unwrap();

    let buf = read(&ring, &rx, &group).unwrap();
    drop(group);
    assert_eq!(&*buf, b"abc");
}

#[test]
#[cfg_attr(miri, ignore = "leaks the group on purpose")]
fn buf_outlives_ring() {
    let ring = TestRing::new();
    let group = SelectPool::new(2, 8, &ring).unwrap();
    let (rx, tx) = pipe::pipe().unwrap();
    io::write(&tx, b"abc").unwrap();

    let buf = read(&ring, &rx, &group).unwrap();
    drop(group);
    ring.drain();
    drop(ring);

    // the buffer still holds a handle, so the ring leaked the group
    assert_eq!(&*buf, b"abc");
}

#[test]
fn op_outlives_group() {
    let ring = TestRing::new();
    let group = SelectPool::new(1, 8, &ring).unwrap();
    let (rx, tx) = pipe::pipe().unwrap();

    // an op that was never submitted keeps the group alive too
    let op = ReadSelect::new(&rx, &group);
    drop(group);

    io::write(&tx, b"abc").unwrap();
    let fut = pin!(run_own(op, &ring));
    assert_eq!(&*block_on(&ring, fut).unwrap(), b"abc");
}

#[test]
fn in_flight_op_outlives_group() {
    let ring = TestRing::new();
    let group = SelectPool::new(1, 8, &ring).unwrap();
    let (rx, tx) = pipe::pipe().unwrap();

    let mut fut = pin!(run_own(ReadSelect::new(&rx, &group), &ring));
    submit(fut.as_mut());
    drop(group);

    io::write(&tx, b"abc").unwrap();
    let buf = block_on(&ring, fut).unwrap();
    assert_eq!(&*buf, b"abc");
}

#[test]
fn group_dropped_with_blocked_op() {
    let ring = TestRing::new();
    let group = SelectPool::new(1, 8, &ring).unwrap();
    let (rx, _tx) = pipe::pipe().unwrap();

    let mut fut = Box::pin(run_own(ReadSelect::new(&rx, &group), &ring));
    submit(fut.as_mut());
    drop(group);
    drop(fut);
    ring.drain();
}

#[test]
fn cancelled_op_keeps_group_until_final_cqe() {
    let ring = TestRing::new();
    let group = SelectPool::new(1, 8, &ring).unwrap();
    let gid = group.gid();
    let (rx, _tx) = pipe::pipe().unwrap();

    let mut fut = Box::pin(run_own(ReadSelect::new(&rx, &group), &ring));
    submit(fut.as_mut());
    drop(group);
    drop(fut);

    // the cancellation still holds the last handle, so the slot is taken
    let other = SelectPool::new(1, 8, &ring).unwrap();
    assert_ne!(other.gid(), gid);
    drop(other);

    // the final CQE drops the cancellation from inside `wait`, and the group
    // is freed before the next one is created
    ring.drain();
    let reused = SelectPool::new(1, 8, &ring).unwrap();
    assert_eq!(reused.gid(), gid);
}

fn poll_recycled(fut: &mut RecycledSince, tw: &Arc<TestWaker>) -> Poll<()> {
    Pin::new(fut).poll(&mut Context::from_waker(&tw.waker()))
}

#[test]
fn retry_after_no_buffers() {
    let ring = TestRing::new();
    let group = SelectPool::new(1, 8, &ring).unwrap();
    let (rx, tx) = pipe::pipe().unwrap();
    io::write(&tx, b"one").unwrap();
    let held = read(&ring, &rx, &group).unwrap();
    io::write(&tx, b"two").unwrap();

    let epoch = group.recycle_epoch();
    assert_eq!(read(&ring, &rx, &group).err(), Some(Errno::NOBUFS));

    let tw = TestWaker::new();
    let mut wait = group.recycled_since(epoch);
    assert!(poll_recycled(&mut wait, &tw).is_pending());
    assert!(!tw.was_woken());

    drop(held);
    assert!(tw.was_woken());
    assert!(poll_recycled(&mut wait, &tw).is_ready());
    assert_eq!(&*read(&ring, &rx, &group).unwrap(), b"two");
}

#[test]
fn recycled_before_waiting_is_not_missed() {
    let ring = TestRing::new();
    let group = SelectPool::new(1, 8, &ring).unwrap();
    let (rx, tx) = pipe::pipe().unwrap();
    io::write(&tx, b"one").unwrap();
    let held = read(&ring, &rx, &group).unwrap();

    let epoch = group.recycle_epoch();
    assert_eq!(read(&ring, &rx, &group).err(), Some(Errno::NOBUFS));
    // returned after the failed read, before anyone waits
    drop(held);

    let tw = TestWaker::new();
    assert!(poll_recycled(&mut group.recycled_since(epoch), &tw).is_ready());
}

#[test]
fn recycled_since_waits_for_new_epoch() {
    let ring = TestRing::new();
    let group = SelectPool::new(2, 8, &ring).unwrap();
    let tw = TestWaker::new();

    // the initial buffers count, but only before the snapshot
    let mut wait = group.recycled_since(group.recycle_epoch());
    assert!(poll_recycled(&mut wait, &tw).is_pending());
}

#[test]
fn recycled_wakes_one_waiter_per_buffer() {
    let ring = TestRing::new();
    let group = SelectPool::new(2, 8, &ring).unwrap();
    let (rx, tx) = pipe::pipe().unwrap();
    io::write(&tx, b"a").unwrap();
    let a = read(&ring, &rx, &group).unwrap();
    io::write(&tx, b"b").unwrap();
    let b = read(&ring, &rx, &group).unwrap();

    let epoch = group.recycle_epoch();
    let (tw1, tw2) = (TestWaker::new(), TestWaker::new());
    let (mut w1, mut w2) = (group.recycled_since(epoch), group.recycled_since(epoch));
    assert!(poll_recycled(&mut w1, &tw1).is_pending());
    assert!(poll_recycled(&mut w2, &tw2).is_pending());

    drop(a);
    assert!(tw1.was_woken() && !tw2.was_woken());
    drop(b);
    assert!(tw2.was_woken());
    assert!(poll_recycled(&mut w1, &tw1).is_ready());
    assert!(poll_recycled(&mut w2, &tw2).is_ready());
}

#[test]
fn dropped_woken_waiter_passes_it_on() {
    let ring = TestRing::new();
    let group = SelectPool::new(1, 8, &ring).unwrap();
    let (rx, tx) = pipe::pipe().unwrap();
    io::write(&tx, b"a").unwrap();
    let held = read(&ring, &rx, &group).unwrap();

    let epoch = group.recycle_epoch();
    let (tw1, tw2) = (TestWaker::new(), TestWaker::new());
    let (mut w1, mut w2) = (group.recycled_since(epoch), group.recycled_since(epoch));
    assert!(poll_recycled(&mut w1, &tw1).is_pending());
    assert!(poll_recycled(&mut w2, &tw2).is_pending());

    drop(held);
    assert!(tw1.was_woken());
    drop(w1);
    assert!(tw2.was_woken());
    assert!(poll_recycled(&mut w2, &tw2).is_ready());
}

#[test]
fn lost_result_recycle_wakes_waiter() {
    let ring = TestRing::new();
    let group = SelectPool::new(1, 8, &ring).unwrap();
    let (rx, tx) = pipe::pipe().unwrap();
    io::write(&tx, b"abc").unwrap();

    let tw = TestWaker::new();
    let mut fut = Box::pin(run_own(ReadSelect::new(&rx, &group), &ring));
    assert!(
        fut.as_mut()
            .poll(&mut Context::from_waker(&tw.waker()))
            .is_pending()
    );
    while !tw.was_woken() {
        ring.wait();
    }

    // the result holds the only buffer, until the ring recycles it unread
    let epoch = group.recycle_epoch();
    let mut wait = group.recycled_since(epoch);
    assert!(poll_recycled(&mut wait, &tw).is_pending());
    drop(fut);
    ring.drain();

    assert!(tw.was_woken());
    assert!(poll_recycled(&mut wait, &tw).is_ready());
}

#[test]
fn wait_outlives_the_pool() {
    let ring = TestRing::new();
    let group = SelectPool::new(1, 8, &ring).unwrap();
    let (rx, tx) = pipe::pipe().unwrap();
    io::write(&tx, b"a").unwrap();
    let held = read(&ring, &rx, &group).unwrap();

    let tw = TestWaker::new();
    let mut wait = group.recycled_since(group.recycle_epoch());
    assert!(poll_recycled(&mut wait, &tw).is_pending());
    drop(group);

    drop(held);
    assert!(poll_recycled(&mut wait, &tw).is_ready());
    drop(wait);
    ring.drain();
}

#[test]
#[cfg(debug_assertions)]
fn pool_of_another_ring_panics() {
    use super::poll_panics;

    let ring = TestRing::new();
    let other = TestRing::new();
    let group = SelectPool::new(1, 8, &ring).unwrap();
    let (rx, _tx) = pipe::pipe().unwrap();

    // SAFETY: never submitted, the debug check panics first
    let fut = pin!(unsafe { ReadSelect::new(&rx, &group).run_on_unchecked(other.clone()) });
    assert!(poll_panics(fut));
    assert!(other.is_done());
}

#[test]
fn options_pick_the_pool_type() {
    let ring = TestRing::with_fixed_buffers(1);
    let pool = SelectPool::with_options(
        BufOptions::new(4, 64),
        SelectOptions::new().fixed().ordered(),
        &ring,
    )
    .unwrap();
    let _: &SelectPool<Fixed, Ordered> = &pool;
}

#[test]
fn ordered_pool_works_with_single_buffer_ops() {
    let ring = TestRing::new();
    let pool = SelectPool::with_options(
        BufOptions::new(2, 64),
        SelectOptions::new().ordered(),
        &ring,
    )
    .unwrap();
    let (rx, tx) = pipe::pipe().unwrap();

    // more reads than buffers, so the ring has to be refilled in order
    for msg in [&b"one"[..], b"two", b"three"] {
        io::write(&tx, msg).unwrap();
        let fut = pin!(run_own(ReadSelect::new(&rx, &pool), &ring));
        let buf = block_on(&ring, fut).unwrap();
        assert_eq!(&*buf, msg);
    }
}

fn incremental_pool(ring: &TestRing, count: u16, size: u32) -> SelectPool {
    SelectPool::with_options(
        BufOptions::new(count, size),
        SelectOptions::new().incremental(),
        ring,
    )
    .unwrap()
}

#[test]
fn incremental_reads_share_a_buffer() {
    let ring = TestRing::new();
    let pool = incremental_pool(&ring, 2, 8);
    let (rx, tx) = pipe::pipe().unwrap();

    io::write(&tx, b"abc").unwrap();
    let first = read(&ring, &rx, &pool).unwrap();
    io::write(&tx, b"de").unwrap();
    let second = read(&ring, &rx, &pool).unwrap();

    // the second read went on where the first stopped, in the same buffer
    assert_eq!(&*first, b"abc");
    assert_eq!(&*second, b"de");
    assert_eq!(second.as_ptr(), first.as_ptr().wrapping_add(3));
}

#[test]
fn incremental_buffer_waits_for_every_slice() {
    let ring = TestRing::new();
    let pool = incremental_pool(&ring, 1, 8);
    let (rx, tx) = pipe::pipe().unwrap();

    // three reads fill the only buffer: a read never goes past its end
    io::write(&tx, b"abcdefgh").unwrap();
    let mut slices = Vec::new();
    let mut received = Vec::new();
    while received.len() < 8 {
        let buf = read(&ring, &rx, &pool).unwrap();
        received.extend_from_slice(&buf);
        slices.push(buf);
    }
    assert_eq!(received, b"abcdefgh");

    // the buffer only goes back once the kernel is done and every slice dropped
    io::write(&tx, b"x").unwrap();
    let first = slices.remove(0);
    drop(slices);
    assert_eq!(read(&ring, &rx, &pool).err(), Some(Errno::NOBUFS));
    drop(first);
    assert_eq!(&*read(&ring, &rx, &pool).unwrap(), b"x");
}

#[test]
fn incremental_pool_keeps_its_buffers_in_use() {
    let ring = TestRing::new();
    let pool = incremental_pool(&ring, 2, 8);
    let (rx, tx) = pipe::pipe().unwrap();

    // much more than the pool holds, in pieces that don't line up with it
    let data: Vec<u8> = (0..100).collect();
    let mut received = Vec::new();
    for chunk in data.chunks(5) {
        io::write(&tx, chunk).unwrap();
        let mut got = 0;
        while got < chunk.len() {
            let buf = read(&ring, &rx, &pool).unwrap();
            got += buf.len();
            received.extend_from_slice(&buf);
        }
    }
    assert_eq!(received, data);

    // EOF leaves the buffer with the kernel, which goes on with it later
    drop(tx);
    assert!(read(&ring, &rx, &pool).unwrap().is_empty());
    let (rx, tx) = pipe::pipe().unwrap();
    io::write(&tx, b"0123456789").unwrap();
    let mut received = Vec::new();
    while received.len() < 10 {
        received.extend_from_slice(&read(&ring, &rx, &pool).unwrap());
    }
    assert_eq!(received, b"0123456789");
}

/// A read of a directory fails after the kernel picked a buffer, and (since it
/// can't be polled) committed all of it.
fn read_dir(ring: &TestRing, pool: &SelectPool) -> ReadResult {
    let dir = fs::open(std::env::temp_dir(), OFlags::DIRECTORY, Mode::empty()).unwrap();
    let fut = pin!(run_own(ReadSelect::new_at(&dir, pool, 0), ring));
    block_on(ring, fut)
}

#[test]
fn failed_read_returns_its_buffer() {
    let ring = TestRing::new();
    let (rx, tx) = pipe::pipe().unwrap();

    for pool in [
        SelectPool::new(1, 8, &ring).unwrap(),
        incremental_pool(&ring, 1, 8),
    ] {
        assert_eq!(read_dir(&ring, &pool).err(), Some(Errno::ISDIR));
        // the only buffer is back
        io::write(&tx, b"abc").unwrap();
        assert_eq!(&*read(&ring, &rx, &pool).unwrap(), b"abc");
    }
}

#[test]
fn failed_read_finishes_a_partly_used_incremental_buffer() {
    let ring = TestRing::new();
    let pool = incremental_pool(&ring, 1, 8);
    let (rx, tx) = pipe::pipe().unwrap();

    io::write(&tx, b"abc").unwrap();
    let start = read(&ring, &rx, &pool).unwrap().as_ptr();
    // takes the rest of the buffer, so the next read starts it over
    assert_eq!(read_dir(&ring, &pool).err(), Some(Errno::ISDIR));
    io::write(&tx, b"de").unwrap();
    let buf = read(&ring, &rx, &pool).unwrap();
    assert_eq!(&*buf, b"de");
    assert_eq!(buf.as_ptr(), start);
}
