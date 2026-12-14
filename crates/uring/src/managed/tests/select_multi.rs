use std::{
    pin::{Pin, pin},
    task::{Context, Poll},
    thread,
    time::Duration,
};

use futures::Stream;
use rustix::{
    io::{self, Errno},
    pipe,
};

use crate::managed::{
    Op, ReadSelect, ReadSelectMulti, SelectBuf, SelectPool, UringProxy,
    tests::{TestRing, TestWaker, block_on},
};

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
    assert!(
        stream
            .poll_next(&mut Context::from_waker(&waker))
            .is_pending()
    );
}

fn data(item: Option<Result<SelectBuf, Errno>>) -> Vec<u8> {
    item.expect("stream ended").unwrap().to_vec()
}

fn err(item: Option<Result<SelectBuf, Errno>>) -> Errno {
    item.expect("stream ended").err().expect("read succeeded")
}

#[test]
fn reads_until_eof() {
    let ring = TestRing::new();
    let pool = SelectPool::new(8, 16, &ring).unwrap();
    let (rx, tx) = pipe::pipe().unwrap();

    let writer = thread::spawn(move || {
        for chunk in [b"abc", b"def", b"ghi"] {
            io::write(&tx, chunk).unwrap();
            thread::sleep(Duration::from_millis(2));
        }
    });

    let mut stream = pin!(ReadSelectMulti::new(&rx, &pool).run_on(ring.clone()));
    // the chunks may be read together, but all arrive, then EOF ends the stream
    let mut read = Vec::new();
    while let Some(buf) = next(&ring, stream.as_mut()) {
        read.extend_from_slice(&buf.unwrap());
    }
    writer.join().unwrap();
    assert_eq!(read, b"abcdefghi");
    assert!(next(&ring, stream.as_mut()).is_none());
}

#[test]
fn eof_without_data_ends_the_stream() {
    let ring = TestRing::new();
    let pool = SelectPool::new(1, 16, &ring).unwrap();
    let (rx, tx) = pipe::pipe().unwrap();
    drop(tx);

    let mut stream = pin!(ReadSelectMulti::new(&rx, &pool).run_on(ring.clone()));
    assert!(next(&ring, stream.as_mut()).is_none());
}

#[test]
fn each_read_gets_its_own_buffer() {
    let ring = TestRing::new();
    let pool = SelectPool::new(2, 4, &ring).unwrap();
    let (rx, tx) = pipe::pipe().unwrap();
    io::write(&tx, b"abcdef").unwrap();

    let mut stream = Box::pin(ReadSelectMulti::new(&rx, &pool).run_on(ring.clone()));
    let first = next(&ring, stream.as_mut()).unwrap().unwrap();
    let second = next(&ring, stream.as_mut()).unwrap().unwrap();
    assert_eq!(&*first, b"abcd");
    assert_eq!(&*second, b"ef");
    assert_ne!(first.as_ptr(), second.as_ptr());

    // still reading, its cancellation holds the pool until the final CQE
    drop(stream);
    ring.drain();
}

#[test]
fn running_out_of_buffers_ends_the_stream() {
    let ring = TestRing::new();
    let pool = SelectPool::new(1, 16, &ring).unwrap();
    let (rx, tx) = pipe::pipe().unwrap();
    io::write(&tx, b"hello").unwrap();

    let mut stream = pin!(ReadSelectMulti::new(&rx, &pool).run_on(ring.clone()));
    let held = next(&ring, stream.as_mut()).unwrap().unwrap();
    assert_eq!(&*held, b"hello");

    // after a read, the kernel waits for data before it looks for a buffer
    io::write(&tx, b"again").unwrap();
    assert_eq!(err(next(&ring, stream.as_mut())), Errno::NOBUFS);
    assert!(next(&ring, stream.as_mut()).is_none());

    // nothing was read, so a new stream gets the data once the buffer is back
    drop(held);
    let mut stream = Box::pin(ReadSelectMulti::new(&rx, &pool).run_on(ring.clone()));
    assert_eq!(data(next(&ring, stream.as_mut())), b"again");

    drop(stream);
    ring.drain();
}

#[test]
fn no_buffers_fails_without_waiting() {
    let ring = TestRing::new();
    let pool = SelectPool::new(1, 16, &ring).unwrap();
    let (rx, tx) = pipe::pipe().unwrap();
    io::write(&tx, b"hello").unwrap();
    let held = block_on(
        &ring,
        pin!(ReadSelect::new(&rx, &pool).run_on(ring.clone())),
    )
    .unwrap();

    let mut stream = pin!(ReadSelectMulti::new(&rx, &pool).run_on(ring.clone()));
    assert_eq!(err(next(&ring, stream.as_mut())), Errno::NOBUFS);
    assert!(next(&ring, stream.as_mut()).is_none());
    drop(held);
}

#[test]
fn regular_file_fails() {
    let ring = TestRing::new();
    let pool = SelectPool::new(1, 16, &ring).unwrap();
    let file = std::fs::File::open("Cargo.toml").unwrap();

    let mut stream = pin!(ReadSelectMulti::new(&file, &pool).run_on(ring.clone()));
    assert_eq!(err(next(&ring, stream.as_mut())), Errno::BADFD);
    assert!(next(&ring, stream.as_mut()).is_none());
}

#[test]
fn drop_blocked() {
    let ring = TestRing::new();
    let pool = SelectPool::new(1, 16, &ring).unwrap();
    let (rx, _tx) = pipe::pipe().unwrap();

    let mut stream = Box::pin(ReadSelectMulti::new(&rx, &pool).run_on(ring.clone()));
    submit(stream.as_mut());
    drop(stream);
    ring.drain();
}

#[test]
fn drop_with_unread_results_recycles_them() {
    let ring = TestRing::new();
    let pool = SelectPool::new(1, 16, &ring).unwrap();
    let (rx, tx) = pipe::pipe().unwrap();

    let mut stream = Box::pin(ReadSelectMulti::new(&rx, &pool).run_on(ring.clone()));
    submit(stream.as_mut());
    io::write(&tx, b"hello").unwrap();
    // reaps the read's CQE (or, under the fake, maybe only a later one)
    ring.wait();
    drop(stream);
    ring.drain();

    // the only buffer is back, whether it was read into or not
    io::write(&tx, b"!").unwrap();
    let buf = block_on(
        &ring,
        pin!(ReadSelect::new(&rx, &pool).run_on(ring.clone())),
    );
    assert!(buf.is_ok());
}

#[test]
fn drop_after_items_keeps_taken_buffers() {
    let ring = TestRing::new();
    let pool = SelectPool::new(2, 16, &ring).unwrap();
    let (rx, tx) = pipe::pipe().unwrap();
    io::write(&tx, b"hello").unwrap();

    let mut stream = Box::pin(ReadSelectMulti::new(&rx, &pool).run_on(ring.clone()));
    let buf = next(&ring, stream.as_mut()).unwrap().unwrap();
    drop(stream);
    ring.drain();
    drop(pool);

    // the buffer keeps the pool's memory alive
    assert_eq!(&*buf, b"hello");
}
