use std::{
    pin::{Pin, pin},
    task::Context,
};

use rustix::{
    fd::{AsFd, OwnedFd},
    io, pipe,
};

use crate::managed::{
    Op,
    group::GroupPool,
    ops::SendZc,
    tests::{TestRing, TestWaker, block_on},
};

/// A connected pair: TCP on loopback, since the kernel doesn't do zero-copy on
/// unix sockets, but unix under miri, which has no TCP (the fake accepts it).
fn socket_pair() -> (OwnedFd, OwnedFd) {
    #[cfg(not(miri))]
    {
        use std::net::{TcpListener, TcpStream};

        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let tx = TcpStream::connect(listener.local_addr().unwrap()).unwrap();
        let (rx, _) = listener.accept().unwrap();
        (rx.into(), tx.into())
    }
    #[cfg(miri)]
    {
        let (rx, tx) = std::os::unix::net::UnixStream::pair().unwrap();
        (rx.into(), tx.into())
    }
}

/// Reads exactly `len` bytes, which were already sent.
fn read_exact(rx: impl AsFd, len: usize) -> Vec<u8> {
    let mut out = vec![0; len];
    let mut filled = 0;
    while filled < len {
        let n = io::read(&rx, &mut out[filled..]).unwrap();
        assert_ne!(n, 0, "unexpected EOF");
        filled += n;
    }
    out
}

#[test]
fn sends_and_releases_after_notif() {
    let ring = TestRing::with_fixed_buffers(1);
    let (rx, tx) = socket_pair();
    let pool = GroupPool::new_fixed(1, 64, &ring).unwrap();

    let mut buf = pool.try_take().unwrap();
    buf.extend_from_slice(b"hello");
    let res = block_on(&ring, pin!(SendZc::new(&tx, buf).run_on(ring.clone())));
    assert_eq!(res, Ok(5));
    assert_eq!(read_exact(&rx, 5), b"hello");

    // the buffer goes back to the pool once the notification arrives
    ring.drain();
    assert!(pool.try_take().is_some());
}

#[test]
fn reuses_buffer_after_notif() {
    let ring = TestRing::with_fixed_buffers(1);
    let (rx, tx) = socket_pair();
    let pool = GroupPool::new_fixed(1, 64, &ring).unwrap();

    for i in 0..3 {
        // waits for the notification of the previous send
        let mut buf = block_on(&ring, pin!(pool.take()));
        buf.extend_from_slice(&[i]);
        let res = block_on(&ring, pin!(SendZc::new(&tx, buf).run_on(ring.clone())));
        assert_eq!(res, Ok(1));
    }

    assert_eq!(read_exact(&rx, 3), [0, 1, 2]);
    ring.drain();
}

#[test]
fn error_releases_buffer() {
    let ring = TestRing::with_fixed_buffers(1);
    let (rx, _tx) = pipe::pipe().unwrap();
    let pool = GroupPool::new_fixed(1, 64, &ring).unwrap();

    let mut buf = pool.try_take().unwrap();
    buf.extend_from_slice(b"hello");
    // not a socket, and not open for writing either
    let res = block_on(&ring, pin!(SendZc::new(&rx, buf).run_on(ring.clone())));
    assert!(res.is_err());

    ring.drain();
    assert!(pool.try_take().is_some());
}

#[test]
fn dropped_releases_after_completion() {
    let ring = TestRing::with_fixed_buffers(1);
    let (_rx, tx) = socket_pair();
    let pool = GroupPool::new_fixed(1, 64, &ring).unwrap();

    let mut buf = pool.try_take().unwrap();
    buf.extend_from_slice(b"hello");
    {
        let mut fut = pin!(SendZc::new(&tx, buf).run_on(ring.clone()));
        let tw = TestWaker::new();
        let waker = tw.waker();
        let polled = Pin::as_mut(&mut fut).poll(&mut Context::from_waker(&waker));
        assert!(polled.is_pending());
    }

    // kept by the ring until the send (or its cancellation) and notification
    assert!(pool.try_take().is_none());
    ring.drain();
    assert!(pool.try_take().is_some());
}
