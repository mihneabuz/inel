use std::{mem::size_of, pin::pin, task::Context};

use rustix::{
    io::{self, Errno},
    param::page_size,
    pipe,
};

use crate::managed::{
    BufPool, Op, PoolBuf, Read, Write,
    tests::{TestRing, TestWaker, block_on},
};

#[test]
fn lease_is_small() {
    assert_eq!(size_of::<PoolBuf>(), 32);
}

#[test]
fn rejects_unaligned_size() {
    assert_eq!(BufPool::new(1, 100).err(), Some(Errno::INVAL));
    assert_eq!(BufPool::with_align(1, 100, 3).err(), Some(Errno::INVAL));
}

#[test]
fn buffers_are_aligned_and_distinct() {
    let pool = BufPool::new(2, page_size() as u32).unwrap();
    let a = pool.try_take().unwrap();
    let b = pool.try_take().unwrap();

    assert_eq!(a.as_ptr().addr() % page_size(), 0);
    assert_eq!(b.as_ptr().addr() % page_size(), 0);
    assert_ne!(a.as_ptr(), b.as_ptr());
    assert_eq!(a.capacity(), page_size());
}

#[test]
fn empty_until_returned() {
    let pool = BufPool::with_align(2, 16, 16).unwrap();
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
    let pool = BufPool::with_align(1, 8, 8).unwrap();
    let mut buf = pool.try_take().unwrap();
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
    let pool = BufPool::with_align(1, 4, 4).unwrap();
    pool.try_take().unwrap().extend_from_slice(b"hello");
}

#[test]
fn buffer_outlives_pool_handle() {
    let pool = BufPool::with_align(1, 8, 8).unwrap();
    let mut buf = pool.try_take().unwrap();
    drop(pool);

    buf.extend_from_slice(b"still");
    assert_eq!(&*buf, b"still");
}

#[test]
fn write_then_read() {
    let ring = TestRing::new();
    let pool = BufPool::with_align(2, 16, 16).unwrap();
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
    let ring = TestRing::new();
    let pool = BufPool::with_align(1, 16, 16).unwrap();
    let (rx, tx) = pipe::pipe().unwrap();
    io::write(&tx, b"new").unwrap();

    let mut buf = pool.try_take().unwrap();
    buf.extend_from_slice(b"old contents");
    let (buf, res) = block_on(&ring, pin!(Read::new(&rx, buf).run_on(ring.clone())));
    assert_eq!(res, Ok(3));
    assert_eq!(&*buf, b"new");
}

#[test]
fn cancelled_read_returns_buffer_after_final_cqe() {
    let ring = TestRing::new();
    let pool = BufPool::with_align(1, 16, 16).unwrap();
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
    let ring = TestRing::new();
    let pool = BufPool::with_align(1, 16, 16).unwrap();
    let (rx, _tx) = pipe::pipe().unwrap();

    let mut fut = Box::pin(Read::new(&rx, pool.try_take().unwrap()).run_on(ring.clone()));
    let tw = TestWaker::new();
    let _ = fut.as_mut().poll(&mut Context::from_waker(&tw.waker()));
    drop(fut);
    drop(pool);

    // the cancellation keeps the memory alive until the read is done
    ring.drain();
}
