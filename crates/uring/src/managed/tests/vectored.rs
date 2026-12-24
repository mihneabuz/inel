use std::{fs, fs::File, pin::pin, task::Context};

use rustix::{
    io::{self, Errno},
    pipe,
};

use crate::managed::{
    Op,
    ops::{ReadVectored, WriteVectored},
    tests::{BadFd, Nop, TestRing, TestWaker, block_on},
};

fn boxed(len: usize) -> Box<[u8]> {
    vec![0; len].into_boxed_slice()
}

#[test]
fn writev_sends_in_order() {
    let ring = TestRing::new();
    let (rx, tx) = pipe::pipe().unwrap();

    let bufs = ("ab", b"cd".to_vec(), String::from("ef"));
    let fut = pin!(WriteVectored::new(&tx, bufs).run_on(ring.clone()));
    let ((a, b, c), res) = block_on(&ring, fut);
    assert_eq!(res, Ok(6));
    assert_eq!((a, &*b, &*c), ("ab", &b"cd"[..], "ef"));

    let mut out = [0; 16];
    let n = io::read(&rx, &mut out).unwrap();
    assert_eq!(&out[..n], b"abcdef");
}

#[test]
fn writev_six_buffers() {
    let ring = TestRing::new();
    let (rx, tx) = pipe::pipe().unwrap();

    let bufs = ("a", "bc", "", "d", "ef", "g");
    let fut = pin!(WriteVectored::new(&tx, bufs).run_on(ring.clone()));
    let (_, res) = block_on(&ring, fut);
    assert_eq!(res, Ok(7));

    let mut out = [0; 16];
    let n = io::read(&rx, &mut out).unwrap();
    assert_eq!(&out[..n], b"abcdefg");
}

#[test]
fn readv_fills_in_order() {
    let ring = TestRing::new();
    let (rx, tx) = pipe::pipe().unwrap();
    io::write(&tx, b"hello world").unwrap();

    let fut = pin!(ReadVectored::new(&rx, (boxed(4), boxed(3), boxed(8))).run_on(ring.clone()));
    let ((a, b, c), res) = block_on(&ring, fut);
    assert_eq!(res, Ok(11));
    assert_eq!(&*a, b"hell");
    assert_eq!(&*b, b"o w");
    assert_eq!(&c[..4], b"orld");
}

#[test]
fn readv_vecs_hold_their_share() {
    let ring = TestRing::new();
    let (rx, tx) = pipe::pipe().unwrap();
    io::write(&tx, b"hello").unwrap();

    // like `Read`, a vec's previous contents are replaced, even when the read
    // didn't reach it
    let mut last = Vec::with_capacity(8);
    last.extend_from_slice(b"old");
    let bufs = (boxed(2), Vec::with_capacity(8), last);

    let fut = pin!(ReadVectored::new(&rx, bufs).run_on(ring.clone()));
    let ((a, b, c), res) = block_on(&ring, fut);
    assert_eq!(res, Ok(5));
    assert_eq!(&*a, b"he");
    assert_eq!(b, b"llo");
    assert!(c.is_empty());
}

#[test]
fn readv_error_keeps_buffers() {
    let ring = TestRing::new();
    let bad = BadFd::on(&ring);

    let fut = pin!(ReadVectored::new(&bad, (b"keep".to_vec(), boxed(2))).run_on(ring.clone()));
    let ((a, _), res) = block_on(&ring, fut);
    assert_eq!(res, Err(Errno::BADF));
    assert_eq!(a, b"keep");
}

#[test]
fn readv_at_offset() {
    let ring = TestRing::new();
    let file = File::open("Cargo.toml").unwrap();
    let expected = fs::read("Cargo.toml").unwrap();

    let fut = pin!(ReadVectored::new_at(&file, (boxed(3), boxed(5)), 2).run_on(ring.clone()));
    let ((a, b), res) = block_on(&ring, fut);

    // under miri, host reads may come back short
    let n = res.unwrap();
    assert!(n > 0);
    let got = [&a[..], &b[..]].concat();
    assert_eq!(&got[..n], &expected[2..2 + n]);
}

#[test]
fn readv_drop_blocked() {
    let ring = TestRing::new();
    let (rx, _tx) = pipe::pipe().unwrap();
    let tw = TestWaker::new();
    let waker = tw.waker();
    let mut cx = Context::from_waker(&waker);

    {
        let bufs = (boxed(8), Vec::<u8>::with_capacity(8));
        let mut fut = pin!(ReadVectored::new(&rx, bufs).run_on(ring.clone()));
        assert!(fut.as_mut().poll(&mut cx).is_pending());
    }

    // only returns once the cancellation reached the kernel
    ring.drain();
}

/// Drops a read that reached the kernel while data is available, so the
/// kernel may still be writing into the buffers while they are boxed into a
/// `Cancellation`.
#[test]
fn readv_drop_in_flight() {
    let ring = TestRing::new();
    let (rx, tx) = pipe::pipe().unwrap();
    let tw = TestWaker::new();
    let waker = tw.waker();
    let mut cx = Context::from_waker(&waker);

    io::write(&tx, &[1; 64]).unwrap();
    let bufs = (boxed(16), Vec::<u8>::with_capacity(16), boxed(32));
    let mut read = Box::pin(ReadVectored::new(&rx, bufs).run_on(ring.clone()));
    assert!(read.as_mut().poll(&mut cx).is_pending());

    // enter the ring so the read reaches the kernel, without reaping it
    let nop = pin!(Nop.run_on(ring.clone()));
    assert_eq!(block_on(&ring, nop), 0);

    drop(read);
    ring.drain();
}

#[test]
fn writev_drop_unsubmitted() {
    let ring = TestRing::new();
    let (_rx, tx) = pipe::pipe().unwrap();
    drop(WriteVectored::new(&tx, (b"ab".to_vec(), String::from("cd"))).run_on(ring));
}
