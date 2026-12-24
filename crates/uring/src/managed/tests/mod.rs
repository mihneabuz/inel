mod buffer;
mod cancellation;
mod completion;
mod direct;
mod fixed;
mod net;
mod open;
mod read;
mod select;
mod select_multi;
mod send_zc;
mod shutdown;
mod submission;
mod vectored;
mod write;

use std::{
    cell::RefCell,
    marker::PhantomData,
    pin::{Pin, pin},
    rc::Rc,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    task::{Context, Poll, Wake, Waker},
};

use rustix::{
    io::Errno,
    io_uring::{IoringTimeoutFlags, Timespec},
};

use crate::{
    managed::{
        Submission, Uring, UringProxy,
        fd::{IoSrc, RawSrc},
        id::UringId,
        key::Hints,
        ops::{Read, Write},
        submission::{AnyRing, Op, Scratch},
    },
    sys::Sqe,
};

use super::{
    cancellation::Cancellation,
    completion::CompletionResult,
    submission::{MultiOp, SingleOp},
};

/// A real ring (fake under miri) behind the proxy interface.
///
/// The `RefCell` turns any re-entrant access into a panic instead of UB.
#[derive(Clone)]
pub struct TestRing {
    ring: Rc<RefCell<Uring>>,
}

// SAFETY: forwards to the `Rc<RefCell<Uring>>` impl, so every clone reaches
// the same `Uring`
unsafe impl UringProxy for TestRing {
    fn with<F, T>(&self, f: F) -> T
    where
        F: FnOnce(&mut Uring) -> T,
    {
        self.ring.with(f)
    }
}

impl TestRing {
    fn from_uring(uring: Uring) -> Self {
        Self {
            ring: Rc::new(RefCell::new(uring)),
        }
    }

    pub fn new() -> Self {
        Self::from_uring(Uring::new().unwrap())
    }

    pub fn with_direct_files(direct_files: u32) -> Self {
        Self::from_uring(
            Uring::options()
                .with_auto_direct_files(direct_files)
                .build()
                .unwrap(),
        )
    }

    pub fn with_fixed_buffers(fixed_buffers: u32) -> Self {
        Self::from_uring(
            Uring::options()
                .with_fixed_buffers(fixed_buffers)
                .build()
                .unwrap(),
        )
    }

    /// Waits until every op has completed and had its result consumed (or was
    /// cancelled).
    pub fn drain(&self) {
        while !self.is_done() {
            self.wait();
        }
    }
}

/// Runs an op that holds resources of `ring` (like a buffer group) on it.
pub fn run_own<O: Op>(op: O, ring: &TestRing) -> Submission<O, TestRing> {
    // SAFETY: tests only use resources of the ring they run on (checked on
    // submit in debug builds)
    unsafe { op.run_on_unchecked(ring.clone()) }
}

/// Whether polling `fut` once panics, like submitting an op on the wrong ring.
#[cfg(debug_assertions)]
pub fn poll_panics<F: Future>(fut: Pin<&mut F>) -> bool {
    use std::panic::{self, AssertUnwindSafe};

    let tw = TestWaker::new();
    let waker = tw.waker();
    let mut cx = Context::from_waker(&waker);
    panic::catch_unwind(AssertUnwindSafe(|| {
        let _ = fut.poll(&mut cx);
    }))
    .is_err()
}

pub fn block_on<F: Future>(ring: &TestRing, mut fut: Pin<&mut F>) -> F::Output {
    let tw = TestWaker::new();
    let waker = tw.waker();
    let mut cx = Context::from_waker(&waker);
    loop {
        if let Poll::Ready(out) = fut.as_mut().poll(&mut cx) {
            return out;
        }
        ring.wait();
    }
}

/// Reads up to `len` bytes at offset `at`, stopping early only at EOF. Reads
/// may come back short (miri shortens host I/O on purpose).
pub fn read_at(ring: &TestRing, src: &impl IoSrc, len: usize, at: usize) -> Result<Vec<u8>, Errno> {
    let mut out = Vec::with_capacity(len);
    while out.len() < len {
        let op = Read::new_at(src, vec![0; len - out.len()], at + out.len());
        let (buf, res) = block_on(ring, pin!(op.run_on(ring.clone())));
        match res? {
            0 => break,
            n => out.extend_from_slice(&buf[..n]),
        }
    }
    Ok(out)
}

/// Writes all of `data` at offset `at`, retrying short writes.
pub fn write_at(
    ring: &TestRing,
    src: &impl IoSrc,
    data: &'static [u8],
    at: usize,
) -> Result<(), Errno> {
    let mut done = 0;
    while done < data.len() {
        let op = Write::new_at(src, &data[done..], at + done);
        let (_, res) = block_on(ring, pin!(op.run_on(ring.clone())));
        done += res?;
    }
    Ok(())
}

/// An fd that is never valid, for error paths: a direct descriptor slot far
/// past the end of any table (`-1` can't be a `BorrowedFd`).
pub struct BadFd(UringId);

impl BadFd {
    pub fn on(ring: &TestRing) -> Self {
        Self(UringId::of(ring))
    }
}

impl IoSrc for BadFd {
    fn raw_src(&self) -> RawSrc<'_> {
        RawSrc::Direct(i32::MAX as u32, self.0, PhantomData)
    }
}

pub struct Nop;

// SAFETY: test op, see its docs
unsafe impl Op for Nop {
    fn prep(&mut self, sqe: &mut Sqe, _hints: &mut Hints, _scratch: &Scratch) {
        sqe.prep_nop();
    }
}

// SAFETY: holds no ring-bound resources
unsafe impl AnyRing for Nop {}

impl<U: UringProxy> SingleOp<U> for Nop {
    type Output = i32;
    fn result(self, cqe: CompletionResult, _: &U) -> i32 {
        cqe.result()
    }
}

impl<U: UringProxy> MultiOp<U> for Nop {
    type Output = i32;
    fn result(&mut self, cqe: CompletionResult, _: &U) -> Option<i32> {
        Some(cqe.result())
    }
}

/// Op that holds a resource moved into Cancellation on cancel.
pub struct OwnedOp {
    resource: Box<DropFlag>,
}

impl OwnedOp {
    pub fn new(df: DropFlag) -> Self {
        Self {
            resource: Box::new(df),
        }
    }
}

// SAFETY: test op, see its docs
unsafe impl Op for OwnedOp {
    fn prep(&mut self, sqe: &mut Sqe, _hints: &mut Hints, _scratch: &Scratch) {
        sqe.prep_nop();
    }

    fn cancel(self) -> (Cancellation, bool) {
        (self.resource.into(), true)
    }
}

// SAFETY: holds no ring-bound resources
unsafe impl AnyRing for OwnedOp {}

impl<U: UringProxy> SingleOp<U> for OwnedOp {
    type Output = ();
    fn result(self, _: CompletionResult, _: &U) {}
}

impl<U: UringProxy> MultiOp<U> for OwnedOp {
    type Output = ();
    fn result(&mut self, _: CompletionResult, _: &U) -> Option<()> {
        Some(())
    }
}

/// Timeout; the kernel copies the timespec during submission.
pub struct Timeout {
    ts: Box<Timespec>,
    count: u32,
    flags: IoringTimeoutFlags,
}

impl Timeout {
    pub fn new(ms: u64, count: u32, flags: IoringTimeoutFlags) -> Self {
        Self {
            ts: Box::new(Timespec {
                tv_sec: (ms / 1000) as _,
                tv_nsec: ((ms % 1000) * 1_000_000) as _,
            }),
            count,
            flags,
        }
    }
}

// SAFETY: test op, see its docs
unsafe impl Op for Timeout {
    fn prep(&mut self, sqe: &mut Sqe, _hints: &mut Hints, _scratch: &Scratch) {
        sqe.prep_timeout(&*self.ts, self.count, self.flags);
    }

    fn cancel(self) -> (Cancellation, bool) {
        (self.ts.into(), true)
    }
}

// SAFETY: holds no ring-bound resources
unsafe impl AnyRing for Timeout {}

impl<U: UringProxy> SingleOp<U> for Timeout {
    type Output = i32;
    fn result(self, cqe: CompletionResult, _: &U) -> i32 {
        cqe.result()
    }
}

impl<U: UringProxy> MultiOp<U> for Timeout {
    type Output = i32;
    fn result(&mut self, cqe: CompletionResult, _: &U) -> Option<i32> {
        Some(cqe.result())
    }
}

pub struct TestWaker {
    woken: AtomicBool,
}

impl TestWaker {
    pub fn new() -> Arc<Self> {
        Arc::new(Self {
            woken: AtomicBool::new(false),
        })
    }

    pub fn waker(self: &Arc<Self>) -> Waker {
        Waker::from(self.clone())
    }

    pub fn was_woken(&self) -> bool {
        self.woken.swap(false, Ordering::Relaxed)
    }
}

impl Wake for TestWaker {
    fn wake(self: Arc<Self>) {
        self.woken.store(true, Ordering::Relaxed);
    }
}

pub fn ok(res: i32) -> CompletionResult {
    CompletionResult::raw(res, rustix::io_uring::IoringCqeFlags::empty())
}

pub fn ok_more(res: i32) -> CompletionResult {
    CompletionResult::raw(res, rustix::io_uring::IoringCqeFlags::MORE)
}

/// The notification of a zero-copy send.
pub fn notif() -> CompletionResult {
    CompletionResult::raw(0, rustix::io_uring::IoringCqeFlags::NOTIF)
}

pub struct DropFlag(Arc<AtomicBool>);

impl Drop for DropFlag {
    fn drop(&mut self) {
        self.0.store(true, Ordering::Relaxed);
    }
}

pub fn flag() -> (Arc<AtomicBool>, DropFlag) {
    let f = Arc::new(AtomicBool::new(false));
    (f.clone(), DropFlag(f))
}

pub fn dropped(f: &AtomicBool) -> bool {
    f.load(Ordering::Relaxed)
}
