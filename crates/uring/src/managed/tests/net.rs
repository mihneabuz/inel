// Sockets need -Zmiri-disable-isolation under miri.

use std::{
    net::{Ipv4Addr, SocketAddrV4, TcpListener},
    pin::{Pin, pin},
    task::{Context, Poll},
};

use futures::Stream;
use rustix::{
    fs::{self, OFlags},
    io::{self, Errno, FdFlags},
    net::{self, AddressFamily, SendFlags, SocketFlags, SocketType},
};

use crate::managed::{
    Op, UringProxy,
    fd::{DirectFd, IoSrc, UringFd},
    group::{BufOptions, Ordered, SelectBundle, SelectOptions, SelectPool, UnFixed},
    ops::{
        Accept, AcceptDirect, AcceptDirectMulti, AcceptMulti, Bind, Connect, Listen, Recv,
        RecvBundle, RecvBundleMulti, RecvMulti, Send, SendTo, Shutdown, Socket, SocketDirect,
    },
    submission::{AnyRing, SingleOp},
    tests::{TestRing, TestWaker, block_on, run_own},
};

const LOCALHOST: SocketAddrV4 = SocketAddrV4::new(Ipv4Addr::LOCALHOST, 0);

fn run<O: SingleOp<TestRing> + AnyRing>(ring: &TestRing, op: O) -> O::Output {
    block_on(ring, pin!(op.run_on(ring.clone())))
}

fn socket(ring: &TestRing) -> UringFd<TestRing> {
    run(
        ring,
        Socket::new(AddressFamily::INET, SocketType::STREAM, None),
    )
    .unwrap()
}

fn socket_direct(ring: &TestRing) -> DirectFd<TestRing> {
    run(
        ring,
        SocketDirect::new(AddressFamily::INET, SocketType::STREAM, None),
    )
    .unwrap()
}

fn local_addr(fd: &UringFd<TestRing>) -> SocketAddrV4 {
    net::getsockname(fd).unwrap().try_into().unwrap()
}

/// A listener on an ephemeral loopback port, and its address.
fn listener(ring: &TestRing) -> (UringFd<TestRing>, SocketAddrV4) {
    let fd = socket(ring);
    run(ring, Bind::new(&fd, &LOCALHOST)).unwrap();
    run(ring, Listen::new(&fd, 8)).unwrap();
    let addr = local_addr(&fd);
    (fd, addr)
}

/// A connected pair: client, server.
fn connected(ring: &TestRing) -> (UringFd<TestRing>, UringFd<TestRing>) {
    let (listener, addr) = listener(ring);
    let client = socket(ring);
    run(ring, Connect::new(&client, &addr)).unwrap();
    let server = run(ring, Accept::new(&listener)).unwrap();
    (client, server)
}

/// A loopback address nothing is bound to (at least right now).
fn free_addr() -> SocketAddrV4 {
    let probe = TcpListener::bind(LOCALHOST).unwrap();
    let std::net::SocketAddr::V4(addr) = probe.local_addr().unwrap() else {
        unreachable!()
    };
    addr
}

/// Polls `stream` until its next item (or its end), waiting on the ring.
fn next<S: Stream>(ring: &TestRing, mut stream: Pin<&mut S>) -> Option<S::Item> {
    let tw = TestWaker::new();
    let waker = tw.waker();
    let mut cx = Context::from_waker(&waker);
    loop {
        match stream.as_mut().poll_next(&mut cx) {
            Poll::Ready(item) => return item,
            Poll::Pending => ring.wait(),
        }
    }
}

/// Polls `stream` once, which submits it.
fn submit<S: Stream>(stream: Pin<&mut S>) {
    let tw = TestWaker::new();
    let waker = tw.waker();
    let polled = stream.poll_next(&mut Context::from_waker(&waker));
    assert!(polled.is_pending());
}

/// Sends all of `data` and receives it on the other side.
fn roundtrip(ring: &TestRing, tx: &impl IoSrc, rx: &impl IoSrc, data: &'static [u8]) {
    let (_, res) = run(ring, Send::new(tx, data));
    assert_eq!(res, Ok(data.len()));

    let mut received = Vec::new();
    while received.len() < data.len() {
        let (buf, res) = run(ring, Recv::new(rx, Vec::with_capacity(64)));
        assert_ne!(res.unwrap(), 0, "unexpected EOF");
        received.extend_from_slice(&buf);
    }
    assert_eq!(received, data);
}

#[test]
fn connect_and_accept() {
    let ring = TestRing::new();
    let (listener, addr) = listener(&ring);

    // the backlog completes the connection before it is accepted
    let client = socket(&ring);
    run(&ring, Connect::new(&client, &addr)).unwrap();
    let server = run(&ring, Accept::new(&listener)).unwrap();

    let peer: SocketAddrV4 = net::getpeername(&server)
        .unwrap()
        .unwrap()
        .try_into()
        .unwrap();
    assert_eq!(peer, local_addr(&client));

    roundtrip(&ring, &client, &server, b"hello");
    roundtrip(&ring, &server, &client, b"world");
}

#[test]
fn direct_sockets() {
    let ring = TestRing::with_direct_files(4);
    let addr = free_addr();

    let listener = socket_direct(&ring);
    run(&ring, Bind::new(&listener, &addr)).unwrap();
    run(&ring, Listen::new(&listener, 8)).unwrap();

    let client = socket_direct(&ring);
    run(&ring, Connect::new(&client, &addr)).unwrap();
    let server = run(&ring, AcceptDirect::new(&listener)).unwrap();

    roundtrip(&ring, &client, &server, b"hello");
    roundtrip(&ring, &server, &client, b"world");
}

#[test]
fn accept_direct_from_regular_listener() {
    let ring = TestRing::with_direct_files(1);
    let (listener, addr) = listener(&ring);

    let client = socket(&ring);
    run(&ring, Connect::new(&client, &addr)).unwrap();
    let server = run(&ring, AcceptDirect::new(&listener)).unwrap();

    roundtrip(&ring, &client, &server, b"hello");
}

#[test]
fn accept_direct_table_full() {
    let ring = TestRing::with_direct_files(1);
    let (listener, addr) = listener(&ring);

    let clients = [socket(&ring), socket(&ring)];
    for client in &clients {
        run(&ring, Connect::new(client, &addr)).unwrap();
    }
    let _server = run(&ring, AcceptDirect::new(&listener)).unwrap();
    let res = run(&ring, AcceptDirect::new(&listener));
    assert_eq!(res.err(), Some(Errno::NFILE));
}

#[test]
fn accept_waits_for_connection() {
    let ring = TestRing::new();
    let (listener, addr) = listener(&ring);

    let mut accept = pin!(Accept::new(&listener).run_on(ring.clone()));
    let tw = TestWaker::new();
    let waker = tw.waker();
    assert!(
        Pin::as_mut(&mut accept)
            .poll(&mut Context::from_waker(&waker))
            .is_pending()
    );

    let client = socket(&ring);
    run(&ring, Connect::new(&client, &addr)).unwrap();
    let server = block_on(&ring, accept).unwrap();

    roundtrip(&ring, &client, &server, b"hello");
}

#[test]
fn accept_dropped_in_flight() {
    let ring = TestRing::new();
    let (listener, addr) = listener(&ring);
    {
        let mut accept = pin!(Accept::new(&listener).run_on(ring.clone()));
        let tw = TestWaker::new();
        let waker = tw.waker();
        let polled = Pin::as_mut(&mut accept).poll(&mut Context::from_waker(&waker));
        assert!(polled.is_pending());
    }
    ring.drain();

    // still accepts afterwards
    let client = socket(&ring);
    run(&ring, Connect::new(&client, &addr)).unwrap();
    let server = run(&ring, Accept::new(&listener)).unwrap();
    roundtrip(&ring, &client, &server, b"hello");
}

#[test]
fn recv_dropped_in_flight() {
    let ring = TestRing::new();
    let (listener, addr) = listener(&ring);
    let client = socket(&ring);
    run(&ring, Connect::new(&client, &addr)).unwrap();
    let server = run(&ring, Accept::new(&listener)).unwrap();
    {
        let mut recv = pin!(Recv::new(&server, vec![0u8; 64]).run_on(ring.clone()));
        let tw = TestWaker::new();
        let waker = tw.waker();
        let polled = Pin::as_mut(&mut recv).poll(&mut Context::from_waker(&waker));
        assert!(polled.is_pending());
    }
    // kept by the ring until the recv (or its cancellation) completes
    ring.drain();

    roundtrip(&ring, &client, &server, b"hello");
}

#[test]
fn recv_eof_after_peer_closes() {
    let ring = TestRing::new();
    let (listener, addr) = listener(&ring);
    let client = socket(&ring);
    run(&ring, Connect::new(&client, &addr)).unwrap();
    let server = run(&ring, Accept::new(&listener)).unwrap();

    drop(client);
    let (buf, res) = run(&ring, Recv::new(&server, Vec::with_capacity(8)));
    assert_eq!(res, Ok(0));
    assert!(buf.is_empty());
}

#[test]
fn connect_refused() {
    let ring = TestRing::new();
    let client = socket(&ring);
    let res = run(&ring, Connect::new(&client, &free_addr()));
    assert_eq!(res, Err(Errno::CONNREFUSED));
}

#[test]
fn bind_in_use() {
    let ring = TestRing::new();
    let (_listener, addr) = listener(&ring);
    let other = socket(&ring);
    let res = run(&ring, Bind::new(&other, &addr));
    assert_eq!(res, Err(Errno::ADDRINUSE));
}

#[test]
fn send_unconnected() {
    let ring = TestRing::new();
    let fd = socket(&ring);
    let send = Send::with_flags(&fd, &b"hello"[..], SendFlags::NOSIGNAL);
    let (buf, res) = run(&ring, send);
    assert_eq!(buf, b"hello");
    assert!(res.is_err());
}

#[test]
fn accept_multi_each_connection() {
    let ring = TestRing::new();
    let (listener, addr) = listener(&ring);
    let mut accept = pin!(AcceptMulti::new(&listener).run_on(ring.clone()));
    submit(accept.as_mut());

    for _ in 0..3 {
        let client = socket(&ring);
        run(&ring, Connect::new(&client, &addr)).unwrap();
        let server = next(&ring, accept.as_mut()).unwrap().unwrap();
        roundtrip(&ring, &client, &server, b"hello");
    }
}

#[test]
fn accept_direct_multi_each_connection() {
    let ring = TestRing::with_direct_files(4);
    let (listener, addr) = listener(&ring);
    let mut accept = pin!(AcceptDirectMulti::new(&listener).run_on(ring.clone()));
    submit(accept.as_mut());

    let mut servers = Vec::new();
    for _ in 0..3 {
        let client = socket(&ring);
        run(&ring, Connect::new(&client, &addr)).unwrap();
        let server = next(&ring, accept.as_mut()).unwrap().unwrap();
        roundtrip(&ring, &client, &server, b"hello");
        servers.push(server);
    }
    let mut slots: Vec<_> = servers.iter().map(DirectFd::index).collect();
    slots.sort_unstable();
    slots.dedup();
    assert_eq!(slots.len(), 3);
}

#[test]
fn accept_direct_multi_table_full_ends_stream() {
    let ring = TestRing::with_direct_files(1);
    let (listener, addr) = listener(&ring);
    let clients = [socket(&ring), socket(&ring)];
    for client in &clients {
        run(&ring, Connect::new(client, &addr)).unwrap();
    }

    let mut accept = pin!(AcceptDirectMulti::new(&listener).run_on(ring.clone()));
    let _server = next(&ring, accept.as_mut()).unwrap().unwrap();
    let res = next(&ring, accept.as_mut()).unwrap();
    assert_eq!(res.err(), Some(Errno::NFILE));
    assert!(next(&ring, accept.as_mut()).is_none());
}

#[test]
fn accept_multi_dropped_blocked() {
    let ring = TestRing::new();
    let (listener, addr) = listener(&ring);
    {
        let accept = pin!(AcceptMulti::new(&listener).run_on(ring.clone()));
        submit(accept);
    }
    ring.drain();

    // still accepts afterwards
    let client = socket(&ring);
    run(&ring, Connect::new(&client, &addr)).unwrap();
    let server = run(&ring, Accept::new(&listener)).unwrap();
    roundtrip(&ring, &client, &server, b"hello");
}

#[test]
fn accept_multi_dropped_closes_unread() {
    let ring = TestRing::new();
    let (listener, addr) = listener(&ring);
    let client = socket(&ring);
    {
        let accept = pin!(AcceptMulti::new(&listener).run_on(ring.clone()));
        let tw = TestWaker::new();
        let waker = tw.waker();
        let polled = accept.poll_next(&mut Context::from_waker(&waker));
        assert!(polled.is_pending());

        run(&ring, Connect::new(&client, &addr)).unwrap();
        // the connection may already have been accepted while connecting
        while !tw.was_woken() {
            ring.wait();
        }
    }
    ring.drain();

    // the accepted fd was closed, so the client sees EOF
    let (_, res) = run(&ring, Recv::new(&client, Vec::with_capacity(8)));
    assert_eq!(res, Ok(0));
}

#[test]
fn socket_flags() {
    let ring = TestRing::new();
    let plain = socket(&ring);
    // miri reports every fd as close-on-exec
    #[cfg(not(miri))]
    assert!(!io::fcntl_getfd(&plain).unwrap().contains(FdFlags::CLOEXEC));
    assert!(!fs::fcntl_getfl(&plain).unwrap().contains(OFlags::NONBLOCK));

    let flags = SocketFlags::CLOEXEC | SocketFlags::NONBLOCK;
    let op = Socket::with_flags(AddressFamily::INET, SocketType::STREAM, flags, None);
    let fd = run(&ring, op).unwrap();
    assert!(io::fcntl_getfd(&fd).unwrap().contains(FdFlags::CLOEXEC));
    assert!(fs::fcntl_getfl(&fd).unwrap().contains(OFlags::NONBLOCK));
}

#[test]
fn accept_flags() {
    let ring = TestRing::new();
    let (listener, addr) = listener(&ring);
    let client = socket(&ring);
    run(&ring, Connect::new(&client, &addr)).unwrap();

    let flags = SocketFlags::CLOEXEC | SocketFlags::NONBLOCK;
    let server = run(&ring, Accept::with_flags(&listener, flags)).unwrap();
    assert!(io::fcntl_getfd(&server).unwrap().contains(FdFlags::CLOEXEC));
    assert!(fs::fcntl_getfl(&server).unwrap().contains(OFlags::NONBLOCK));
    roundtrip(&ring, &client, &server, b"hello");
}

#[test]
fn direct_cloexec_fails() {
    let ring = TestRing::with_direct_files(1);
    let op = SocketDirect::with_flags(
        AddressFamily::INET,
        SocketType::STREAM,
        SocketFlags::CLOEXEC,
        None,
    );
    assert_eq!(run(&ring, op).err(), Some(Errno::INVAL));

    let (listener, _) = listener(&ring);
    let op = AcceptDirect::with_flags(&listener, SocketFlags::CLOEXEC);
    assert_eq!(run(&ring, op).err(), Some(Errno::INVAL));
}

#[test]
fn recv_multi_until_shutdown() {
    let ring = TestRing::new();
    let pool = SelectPool::new(4, 4, &ring).unwrap();
    let (client, server) = connected(&ring);
    let mut stream = pin!(run_own(RecvMulti::new(&server, &pool), &ring));
    submit(stream.as_mut());

    let (_, res) = run(&ring, Send::new(&client, &b"hello world"[..]));
    assert_eq!(res, Ok(11));
    run(&ring, Shutdown::new(&client, net::Shutdown::Write)).unwrap();

    // in buffers of up to 4 bytes, recycled as they are dropped
    let mut received = Vec::new();
    while let Some(buf) = next(&ring, stream.as_mut()) {
        let buf = buf.unwrap();
        assert!(buf.len() <= 4);
        received.extend_from_slice(&buf);
    }
    assert_eq!(received, b"hello world");
}

#[test]
fn recv_multi_running_out_of_buffers_ends_the_stream() {
    let ring = TestRing::new();
    let pool = SelectPool::new(1, 16, &ring).unwrap();
    let (client, server) = connected(&ring);
    run(&ring, Send::new(&client, &b"hello"[..])).1.unwrap();

    let mut stream = pin!(run_own(RecvMulti::new(&server, &pool), &ring));
    let held = next(&ring, stream.as_mut()).unwrap().unwrap();
    assert_eq!(&*held, b"hello");

    // after a receive, the kernel waits for data before it looks for a buffer
    run(&ring, Send::new(&client, &b"again"[..])).1.unwrap();
    let res = next(&ring, stream.as_mut()).unwrap();
    assert_eq!(res.err(), Some(Errno::NOBUFS));
    assert!(next(&ring, stream.as_mut()).is_none());

    // nothing was received, so a new stream gets the data once the buffer is back
    drop(held);
    let mut stream = Box::pin(run_own(RecvMulti::new(&server, &pool), &ring));
    assert_eq!(&*next(&ring, stream.as_mut()).unwrap().unwrap(), b"again");

    // still receiving, so it must be cancelled before the ring goes away
    drop(stream);
    ring.drain();
}

#[test]
fn recv_multi_dropped_blocked() {
    let ring = TestRing::new();
    let pool = SelectPool::new(1, 16, &ring).unwrap();
    let (client, server) = connected(&ring);
    {
        let stream = pin!(run_own(RecvMulti::new(&server, &pool), &ring));
        submit(stream);
    }
    ring.drain();

    roundtrip(&ring, &client, &server, b"hello");
}

#[test]
fn shutdown_write_gives_peer_eof() {
    let ring = TestRing::new();
    let (client, server) = connected(&ring);
    run(&ring, Shutdown::new(&client, net::Shutdown::Write)).unwrap();

    let (_, res) = run(&ring, Recv::new(&server, Vec::with_capacity(8)));
    assert_eq!(res, Ok(0));
    // the other direction still works
    roundtrip(&ring, &server, &client, b"hello");
}

#[test]
fn shutdown_unconnected() {
    let ring = TestRing::new();
    let fd = socket(&ring);
    let res = run(&ring, Shutdown::new(&fd, net::Shutdown::Both));
    assert_eq!(res, Err(Errno::NOTCONN));
}

#[test]
fn send_to_datagram() {
    let ring = TestRing::new();
    let udp = || {
        run(
            &ring,
            Socket::new(AddressFamily::INET, SocketType::DGRAM, None),
        )
        .unwrap()
    };
    let (rx, tx) = (udp(), udp());
    run(&ring, Bind::new(&rx, &LOCALHOST)).unwrap();
    let addr = local_addr(&rx);

    let (_, res) = run(&ring, SendTo::new(&tx, &b"hello"[..], &addr));
    assert_eq!(res, Ok(5));
    let (buf, res) = run(&ring, Recv::new(&rx, Vec::with_capacity(16)));
    assert_eq!(res, Ok(5));
    assert_eq!(buf, b"hello");
}

#[test]
fn send_to_unconnected_stream_fails() {
    let ring = TestRing::new();
    let fd = socket(&ring);
    let addr = free_addr();
    let send = SendTo::with_flags(&fd, &b"hello"[..], &addr, SendFlags::NOSIGNAL);
    let (_, res) = run(&ring, send);
    assert!(res.is_err());
}

fn ordered_pool(ring: &TestRing, count: u16, size: u32) -> SelectPool<UnFixed, Ordered> {
    SelectPool::with_options(
        BufOptions::new(count, size),
        SelectOptions::new().ordered(),
        ring,
    )
    .unwrap()
}

/// Takes the buffers out of `bundle`, checking they are filled in order.
fn drain_bundle(bundle: SelectBundle, size: usize, out: &mut Vec<u8>) {
    let len = bundle.len();
    let start = out.len();
    let mut bufs = bundle.enumerate().peekable();
    while let Some((idx, buf)) = bufs.next() {
        // every buffer but the last is filled to its end, and all but the
        // first (which may start into an incremental buffer) are whole
        if bufs.peek().is_some() {
            assert!(idx == 0 || buf.len() == size);
            assert_eq!(buf.as_ptr().addr() % size + buf.len(), size);
        }
        out.extend_from_slice(&buf);
    }
    assert_eq!(out.len() - start, len);
}

/// Receives bundles until `len` bytes came in.
fn recv_bundles(
    ring: &TestRing,
    rx: &impl IoSrc,
    pool: &SelectPool<UnFixed, Ordered>,
    len: usize,
) -> Vec<u8> {
    let mut received = Vec::new();
    while received.len() < len {
        let bundle = block_on(ring, pin!(run_own(RecvBundle::new(rx, pool), ring))).unwrap();
        assert!(!bundle.is_empty());
        drain_bundle(bundle, pool.buf_size() as usize, &mut received);
    }
    received
}

#[test]
fn recv_bundle_fills_consecutive_buffers() {
    let ring = TestRing::new();
    let pool = ordered_pool(&ring, 4, 4);
    let (client, server) = connected(&ring);

    // more than the pool holds at once, so it has to be recycled in between
    for msg in [&b"hello world"[..], b"0123456789abcdef", b"xyz"] {
        run(&ring, Send::new(&client, msg)).1.unwrap();
        assert_eq!(recv_bundles(&ring, &server, &pool, msg.len()), msg);
    }
}

#[test]
fn recv_bundle_at_eof_is_empty() {
    let ring = TestRing::new();
    let pool = ordered_pool(&ring, 4, 4);
    let (client, server) = connected(&ring);
    run(&ring, Shutdown::new(&client, net::Shutdown::Write)).unwrap();

    let bundle = block_on(&ring, pin!(run_own(RecvBundle::new(&server, &pool), &ring))).unwrap();
    assert!(bundle.is_empty());
    assert_eq!(bundle.count(), 0);

    // no buffer was lost or put back twice: all of them still fill in order
    let (client, server) = connected(&ring);
    run(&ring, Send::new(&client, &b"0123456789abcdef"[..]))
        .1
        .unwrap();
    assert_eq!(recv_bundles(&ring, &server, &pool, 16), b"0123456789abcdef");
}

#[test]
fn dropped_bundle_returns_its_buffers() {
    let ring = TestRing::new();
    let pool = ordered_pool(&ring, 4, 4);
    let (client, server) = connected(&ring);

    for _ in 0..3 {
        run(&ring, Send::new(&client, &b"0123456789abcdef"[..]))
            .1
            .unwrap();
        let mut left = 16;
        while left > 0 {
            // taking only the first buffer, the rest go back with the bundle
            let mut bundle =
                block_on(&ring, pin!(run_own(RecvBundle::new(&server, &pool), &ring))).unwrap();
            left -= bundle.len();
            drop(bundle.next());
        }
    }
}

#[test]
fn recv_bundle_multi_until_eof() {
    let ring = TestRing::new();
    let pool = ordered_pool(&ring, 4, 4);
    let (client, server) = connected(&ring);
    let mut stream = pin!(run_own(RecvBundleMulti::new(&server, &pool), &ring));
    submit(stream.as_mut());

    run(&ring, Send::new(&client, &b"hello world"[..]))
        .1
        .unwrap();
    run(&ring, Shutdown::new(&client, net::Shutdown::Write)).unwrap();

    let mut received = Vec::new();
    while let Some(bundle) = next(&ring, stream.as_mut()) {
        drain_bundle(bundle.unwrap(), 4, &mut received);
    }
    assert_eq!(received, b"hello world");
}

#[test]
fn recv_bundle_incremental() {
    let ring = TestRing::new();
    let pool = SelectPool::with_options(
        BufOptions::new(4, 4),
        SelectOptions::new().ordered().incremental(),
        &ring,
    )
    .unwrap();
    let (client, server) = connected(&ring);

    // bundles that start and end inside buffers, and wrap around the ring
    for msg in [&b"abc"[..], b"defgh", b"0123456789abcdef", b"x", b"yz"] {
        run(&ring, Send::new(&client, msg)).1.unwrap();
        assert_eq!(recv_bundles(&ring, &server, &pool, msg.len()), msg);
    }
}
