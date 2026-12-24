use core::ptr;
use std::ffi::CStr;

use rustix::{
    fd::{AsRawFd, RawFd},
    fs::{CWD, Mode, OFlags},
    io::Errno,
    io_uring::{IoringSendFlags, RecvFlags, SendFlags},
};

use crate::{
    managed::{
        UringProxy,
        buffer::{InFlight, IoBuf, IoBufBundle, IoBufBundleMut, IoBufFixed, IoBufMut},
        cancellation::Cancellation,
        completion::CompletionResult,
        fd::{DirectFd, IoSrc, RawSrc, UringFd},
        group::{SelectBuf, SelectPool},
        id::UringId,
        key::Hints,
        submission::{AnyRing, MultiOp, Op, Scratch, SingleOp},
    },
    sys::{FILE_INDEX_ALLOC, Sqe},
};

mod private {
    pub trait Sealed {}
}

/// Where a read or write happens in the file.
pub trait Offset: private::Sealed {
    fn position(&self) -> u64;
}

/// At the file's current position, advancing it (offset `-1`). This is also
/// what non-seekable fds (pipes, sockets) use.
pub struct Current;

impl private::Sealed for Current {}

impl Offset for Current {
    fn position(&self) -> u64 {
        u64::MAX
    }
}

/// At a fixed position, leaving the file's current position untouched.
pub struct At(pub usize);

impl private::Sealed for At {}

impl Offset for At {
    fn position(&self) -> u64 {
        self.0 as u64
    }
}

const fn expect_positive(res: &CompletionResult) -> Result<usize, Errno> {
    let ret = res.result();
    if ret < 0 {
        Err(Errno::from_raw_os_error(-ret))
    } else {
        Ok(ret as usize)
    }
}

pub struct Read<'a, B: IoBufMut, O: Offset = Current> {
    src: RawSrc<'a>,
    buf: InFlight<B>,
    offset: O,
}

impl<'a, B: IoBufMut> Read<'a, B> {
    pub fn new(src: &'a impl IoSrc, buf: B) -> Self {
        Self {
            src: src.raw_src(),
            buf: InFlight::new(buf),
            offset: Current,
        }
    }
}

impl<'a, B: IoBufMut> Read<'a, B, At> {
    pub fn new_at(src: &'a impl IoSrc, buf: B, offset: usize) -> Self {
        Self {
            src: src.raw_src(),
            buf: InFlight::new(buf),
            offset: At(offset),
        }
    }
}

// SAFETY: the SQE only references the buffer, which lives behind `InFlight`
// and is handed over on cancel
unsafe impl<B: IoBufMut, O: Offset> Op for Read<'_, B, O> {
    fn prep(&mut self, sqe: &mut Sqe, _hints: &mut Hints, _scratch: &Scratch) {
        let (ptr, len) = self.buf.raw_buf_mut();
        let len = u32::try_from(len).unwrap_or(u32::MAX);
        sqe.prep_read(self.src.raw_fd(), ptr, len, self.offset.position());
        sqe.add_flag(self.src.flags());
    }

    fn cancel(self) -> (Cancellation, bool) {
        (self.buf.into_cancel(), true)
    }

    fn matches(&self, uid: UringId) -> bool {
        self.src.matches(uid)
    }
}

// SAFETY: the only ring-bound resource is the source, and a direct descriptor
// of another ring just names a different file
unsafe impl<B: IoBufMut, O: Offset> AnyRing for Read<'_, B, O> {}

impl<U: UringProxy, B: IoBufMut, O: Offset> SingleOp<U> for Read<'_, B, O> {
    type Output = (B, Result<usize, Errno>);

    fn result(self, cqe: CompletionResult, _: &U) -> Self::Output {
        let res = expect_positive(&cqe);
        // SAFETY: we got the CQE, so the kernel is done with the buffer
        let buf = match res {
            Ok(n) => unsafe { self.buf.into_inner_init(n) },
            Err(_) => unsafe { self.buf.into_inner() },
        };
        (buf, res)
    }
}

pub struct Write<'a, B: IoBuf, O: Offset = Current> {
    src: RawSrc<'a>,
    buf: InFlight<B>,
    offset: O,
}

impl<'a, B: IoBuf> Write<'a, B> {
    pub fn new(src: &'a impl IoSrc, buf: B) -> Self {
        Self {
            src: src.raw_src(),
            buf: InFlight::new(buf),
            offset: Current,
        }
    }
}

impl<'a, B: IoBuf> Write<'a, B, At> {
    pub fn new_at(src: &'a impl IoSrc, buf: B, offset: usize) -> Self {
        Self {
            src: src.raw_src(),
            buf: InFlight::new(buf),
            offset: At(offset),
        }
    }
}

// SAFETY: the SQE only references the buffer, which lives behind `InFlight`
// and is handed over on cancel
unsafe impl<B: IoBuf, O: Offset> Op for Write<'_, B, O> {
    fn prep(&mut self, sqe: &mut Sqe, _hints: &mut Hints, _scratch: &Scratch) {
        let (ptr, len) = self.buf.raw_buf();
        let len = u32::try_from(len).unwrap_or(u32::MAX);
        sqe.prep_write(self.src.raw_fd(), ptr, len, self.offset.position());
        sqe.add_flag(self.src.flags());
    }

    fn cancel(self) -> (Cancellation, bool) {
        (self.buf.into_cancel(), true)
    }

    fn matches(&self, uid: UringId) -> bool {
        self.src.matches(uid)
    }
}

// SAFETY: the only ring-bound resource is the source, and a direct descriptor
// of another ring just names a different file
unsafe impl<B: IoBuf, O: Offset> AnyRing for Write<'_, B, O> {}

impl<U: UringProxy, B: IoBuf, O: Offset> SingleOp<U> for Write<'_, B, O> {
    type Output = (B, Result<usize, Errno>);

    fn result(self, cqe: CompletionResult, _: &U) -> Self::Output {
        // SAFETY: we got the CQE, so the kernel is done with the buffer
        let buf = unsafe { self.buf.into_inner() };
        (buf, expect_positive(&cqe))
    }
}

/// A vectored [`Read`], filling several buffers one after the other.
///
/// The bytes read are spread over the buffers in order, so for buffers that
/// track their length (like `Vec<u8>`), the ones after the last byte read come
/// back empty.
pub struct ReadVectored<'a, T: IoBufBundleMut, O: Offset = Current> {
    src: RawSrc<'a>,
    bufs: T::Bundle,
    offset: O,
}

impl<'a, T: IoBufBundleMut> ReadVectored<'a, T> {
    pub fn new(src: &'a impl IoSrc, bufs: T) -> Self {
        Self {
            src: src.raw_src(),
            bufs: bufs.into_bundle(),
            offset: Current,
        }
    }
}

impl<'a, T: IoBufBundleMut> ReadVectored<'a, T, At> {
    pub fn new_at(src: &'a impl IoSrc, bufs: T, offset: usize) -> Self {
        Self {
            src: src.raw_src(),
            bufs: bufs.into_bundle(),
            offset: At(offset),
        }
    }
}

// SAFETY: the SQE references the iovec array, which the kernel copies during
// submission so it lives in scratch, and the buffers, which live behind
// `InFlight` and are handed over (boxed) on cancel
unsafe impl<T: IoBufBundleMut, O: Offset> Op for ReadVectored<'_, T, O> {
    fn prep(&mut self, sqe: &mut Sqe, _hints: &mut Hints, scratch: &Scratch) {
        let iovecs = T::iovecs_mut(&mut self.bufs);
        let iov = scratch.alloc_slice_copy(iovecs.as_ref());
        let off = self.offset.position();
        sqe.prep_readv(self.src.raw_fd(), iov.cast(), iov.len() as u32, off);
        sqe.add_flag(self.src.flags());
    }

    fn cancel(self) -> (Cancellation, bool) {
        (Cancellation::boxed(self.bufs), true)
    }

    fn matches(&self, uid: UringId) -> bool {
        self.src.matches(uid)
    }
}

// SAFETY: the only ring-bound resource is the source, and a direct descriptor
// of another ring just names a different file
unsafe impl<T: IoBufBundleMut, O: Offset> AnyRing for ReadVectored<'_, T, O> {}

impl<U: UringProxy, T: IoBufBundleMut, O: Offset> SingleOp<U> for ReadVectored<'_, T, O> {
    type Output = (T, Result<usize, Errno>);

    fn result(self, cqe: CompletionResult, _: &U) -> Self::Output {
        let res = expect_positive(&cqe);
        // SAFETY: we got the CQE, so the kernel is done with the buffers, and
        // it filled them in order
        let bufs = match res {
            Ok(n) => unsafe { T::from_bundle_init(self.bufs, n) },
            Err(_) => unsafe { T::from_bundle(self.bufs) },
        };
        (bufs, res)
    }
}

/// A vectored [`Write`], sending several buffers one after the other.
pub struct WriteVectored<'a, T: IoBufBundle, O: Offset = Current> {
    src: RawSrc<'a>,
    bufs: T::Bundle,
    offset: O,
}

impl<'a, T: IoBufBundle> WriteVectored<'a, T> {
    pub fn new(src: &'a impl IoSrc, bufs: T) -> Self {
        Self {
            src: src.raw_src(),
            bufs: bufs.into_bundle(),
            offset: Current,
        }
    }
}

impl<'a, T: IoBufBundle> WriteVectored<'a, T, At> {
    pub fn new_at(src: &'a impl IoSrc, bufs: T, offset: usize) -> Self {
        Self {
            src: src.raw_src(),
            bufs: bufs.into_bundle(),
            offset: At(offset),
        }
    }
}

// SAFETY: the SQE references the iovec array, which the kernel copies during
// submission so it lives in scratch, and the buffers, which live behind
// `InFlight` and are handed over (boxed) on cancel
unsafe impl<T: IoBufBundle, O: Offset> Op for WriteVectored<'_, T, O> {
    fn prep(&mut self, sqe: &mut Sqe, _hints: &mut Hints, scratch: &Scratch) {
        let iovecs = T::iovecs(&self.bufs);
        let iov = scratch.alloc_slice_copy(iovecs.as_ref());
        let off = self.offset.position();
        sqe.prep_writev(self.src.raw_fd(), iov.cast(), iov.len() as u32, off);
        sqe.add_flag(self.src.flags());
    }

    fn cancel(self) -> (Cancellation, bool) {
        (Cancellation::boxed(self.bufs), true)
    }

    fn matches(&self, uid: UringId) -> bool {
        self.src.matches(uid)
    }
}

// SAFETY: the only ring-bound resource is the source, and a direct descriptor
// of another ring just names a different file
unsafe impl<T: IoBufBundle, O: Offset> AnyRing for WriteVectored<'_, T, O> {}

impl<U: UringProxy, T: IoBufBundle, O: Offset> SingleOp<U> for WriteVectored<'_, T, O> {
    type Output = (T, Result<usize, Errno>);

    fn result(self, cqe: CompletionResult, _: &U) -> Self::Output {
        // SAFETY: we got the CQE, so the kernel is done with the buffers
        let bufs = unsafe { T::from_bundle(self.bufs) };
        (bufs, expect_positive(&cqe))
    }
}

/// A [`Read`] into a fixed buffer, which saves the kernel from mapping the
/// buffer's pages on every read.
pub struct ReadFixed<'a, B: IoBufFixed + IoBufMut, O: Offset = Current> {
    src: RawSrc<'a>,
    buf: InFlight<B>,
    offset: O,
}

impl<'a, B: IoBufFixed + IoBufMut> ReadFixed<'a, B> {
    pub fn new(src: &'a impl IoSrc, buf: B) -> Self {
        Self {
            src: src.raw_src(),
            buf: InFlight::new(buf),
            offset: Current,
        }
    }
}

impl<'a, B: IoBufFixed + IoBufMut> ReadFixed<'a, B, At> {
    pub fn new_at(src: &'a impl IoSrc, buf: B, offset: usize) -> Self {
        Self {
            src: src.raw_src(),
            buf: InFlight::new(buf),
            offset: At(offset),
        }
    }
}

// SAFETY: the SQE only references the buffer, which lives behind `InFlight`
// and is handed over on cancel; `IoBufFixed` keeps it inside its slot
unsafe impl<B: IoBufFixed + IoBufMut, O: Offset> Op for ReadFixed<'_, B, O> {
    fn prep(&mut self, sqe: &mut Sqe, _hints: &mut Hints, _scratch: &Scratch) {
        let slot = self.buf.raw_fixed_slot();
        let (ptr, len) = self.buf.raw_buf_mut();
        let len = u32::try_from(len).unwrap_or(u32::MAX);
        sqe.prep_read_fixed(self.src.raw_fd(), ptr, len, self.offset.position(), slot);
        sqe.add_flag(self.src.flags());
    }

    fn cancel(self) -> (Cancellation, bool) {
        (self.buf.into_cancel(), true)
    }

    fn matches(&self, uid: UringId) -> bool {
        self.src.matches(uid)
    }
}

// SAFETY: a direct descriptor of another ring just names a different file, and
// the kernel fails the op with `EFAULT` unless the buffer lies within the one
// registered at its index in the ring it runs on
unsafe impl<B: IoBufFixed + IoBufMut, O: Offset> AnyRing for ReadFixed<'_, B, O> {}

impl<U: UringProxy, B: IoBufFixed + IoBufMut, O: Offset> SingleOp<U> for ReadFixed<'_, B, O> {
    type Output = (B, Result<usize, Errno>);

    fn result(self, cqe: CompletionResult, _: &U) -> Self::Output {
        let res = expect_positive(&cqe);
        // SAFETY: we got the CQE, so the kernel is done with the buffer
        let buf = match res {
            Ok(n) => unsafe { self.buf.into_inner_init(n) },
            Err(_) => unsafe { self.buf.into_inner() },
        };
        (buf, res)
    }
}

/// A [`Write`] from a fixed buffer, which saves the kernel from mapping the
/// buffer's pages on every write.
pub struct WriteFixed<'a, B: IoBufFixed + IoBuf, O: Offset = Current> {
    src: RawSrc<'a>,
    buf: InFlight<B>,
    offset: O,
}

impl<'a, B: IoBufFixed + IoBuf> WriteFixed<'a, B> {
    pub fn new(src: &'a impl IoSrc, buf: B) -> Self {
        Self {
            src: src.raw_src(),
            buf: InFlight::new(buf),
            offset: Current,
        }
    }
}

impl<'a, B: IoBufFixed + IoBuf> WriteFixed<'a, B, At> {
    pub fn new_at(src: &'a impl IoSrc, buf: B, offset: usize) -> Self {
        Self {
            src: src.raw_src(),
            buf: InFlight::new(buf),
            offset: At(offset),
        }
    }
}

// SAFETY: the SQE only references the buffer, which lives behind `InFlight`
// and is handed over on cancel; `IoBufFixed` keeps it inside its slot
unsafe impl<B: IoBufFixed + IoBuf, O: Offset> Op for WriteFixed<'_, B, O> {
    fn prep(&mut self, sqe: &mut Sqe, _hints: &mut Hints, _scratch: &Scratch) {
        let slot = self.buf.raw_fixed_slot();
        let (ptr, len) = self.buf.raw_buf();
        let len = u32::try_from(len).unwrap_or(u32::MAX);
        sqe.prep_write_fixed(self.src.raw_fd(), ptr, len, self.offset.position(), slot);
        sqe.add_flag(self.src.flags());
    }

    fn cancel(self) -> (Cancellation, bool) {
        (self.buf.into_cancel(), true)
    }

    fn matches(&self, uid: UringId) -> bool {
        self.src.matches(uid)
    }
}

// SAFETY: a direct descriptor of another ring just names a different file, and
// the kernel fails the op with `EFAULT` unless the buffer lies within the one
// registered at its index in the ring it runs on
unsafe impl<B: IoBufFixed + IoBuf, O: Offset> AnyRing for WriteFixed<'_, B, O> {}

impl<U: UringProxy, B: IoBufFixed + IoBuf, O: Offset> SingleOp<U> for WriteFixed<'_, B, O> {
    type Output = (B, Result<usize, Errno>);

    fn result(self, cqe: CompletionResult, _: &U) -> Self::Output {
        // SAFETY: we got the CQE, so the kernel is done with the buffer
        let buf = unsafe { self.buf.into_inner() };
        (buf, expect_positive(&cqe))
    }
}

/// `MSG_WAITALL` makes the kernel retry a short send on stream sockets, and
/// `MSG_NOSIGNAL` reports a closed peer as `EPIPE` instead of raising `SIGPIPE`.
const SEND_ZC_FLAGS: SendFlags =
    SendFlags::from_bits_retain(RecvFlags::WAITALL.bits() | SendFlags::NOSIGNAL.bits());

/// A zero-copy send from a fixed buffer.
///
/// The send completes once the data is queued, but the kernel may read the
/// buffer until the network stack is done with it (for TCP, until the data is
/// acknowledged). So the buffer is given up: it is released (back to its pool)
/// only once the kernel posts the notification that it no longer uses it.
///
/// Stream sockets retry until the whole buffer is sent, so a short send means
/// the connection failed. Some paths (loopback, devices without scatter-gather
/// or checksum offload) copy anyway, and unix sockets don't support it at all.
pub struct SendZc<'a, B: IoBufFixed + IoBuf> {
    src: RawSrc<'a>,
    buf: InFlight<B>,
}

impl<'a, B: IoBufFixed + IoBuf> SendZc<'a, B> {
    pub fn new(src: &'a impl IoSrc, buf: B) -> Self {
        Self {
            src: src.raw_src(),
            buf: InFlight::new(buf),
        }
    }
}

// SAFETY: the SQE only references the buffer, which lives behind `InFlight` and
// is handed over on cancel, or after a result with more to come;
// `IoBufFixed` keeps it inside its slot
unsafe impl<B: IoBufFixed + IoBuf> Op for SendZc<'_, B> {
    fn prep(&mut self, sqe: &mut Sqe, _hints: &mut Hints, _scratch: &Scratch) {
        let slot = self.buf.raw_fixed_slot();
        let (ptr, len) = self.buf.raw_buf();
        let fd = self.src.raw_fd();
        let zc_flags = IoringSendFlags::empty();
        sqe.prep_send_zc_fixed(fd, ptr, len, SEND_ZC_FLAGS, zc_flags, slot);
        sqe.add_flag(self.src.flags());
    }

    fn cancel(self) -> (Cancellation, bool) {
        (self.buf.into_cancel(), true)
    }

    fn matches(&self, uid: UringId) -> bool {
        self.src.matches(uid)
    }
}

// SAFETY: a direct descriptor of another ring just names a different file, and
// the kernel fails the op with `EFAULT` unless the buffer lies within the one
// registered at its index in the ring it runs on
unsafe impl<B: IoBufFixed + IoBuf> AnyRing for SendZc<'_, B> {}

impl<U: UringProxy, B: IoBufFixed + IoBuf> SingleOp<U> for SendZc<'_, B> {
    type Output = Result<usize, Errno>;

    fn result(self, cqe: CompletionResult, _: &U) -> Self::Output {
        // SAFETY: no notification follows (or it was merged in), so the kernel
        // is done with the buffer
        drop(unsafe { self.buf.into_inner() });
        expect_positive(&cqe)
    }

    fn result_more(&mut self, cqe: CompletionResult) -> Self::Output {
        expect_positive(&cqe)
    }
}

/// A read into a buffer the kernel picks from `pool` once data is available,
/// so idle reads don't tie up memory.
///
/// Holds its own handle to the pool, which is kept until the op's final CQE
/// (also when cancelled), so the pool stays alive while the kernel may pick
/// from it.
///
/// Fails with `ENOBUFS` if the pool has no free buffer at that point; on
/// pollable fds nothing was read then, so the read can simply be retried.
///
/// Doesn't implement [`AnyRing`], since on another ring the picked buffer id
/// would be looked up in the wrong group, so it has to be run with
/// [`Op::run_on_unchecked`], on the ring the pool was created on.
pub struct ReadSelect<'a, O: Offset = Current> {
    src: RawSrc<'a>,
    pool: SelectPool,
    offset: O,
}

impl<'a> ReadSelect<'a> {
    pub fn new(src: &'a impl IoSrc, pool: &SelectPool) -> Self {
        Self {
            src: src.raw_src(),
            pool: pool.clone(),
            offset: Current,
        }
    }
}

impl<'a> ReadSelect<'a, At> {
    pub fn new_at(src: &'a impl IoSrc, pool: &SelectPool, offset: usize) -> Self {
        Self {
            src: src.raw_src(),
            pool: pool.clone(),
            offset: At(offset),
        }
    }
}

// SAFETY: the SQE references no memory, the kernel picks a buffer from the
// pool, whose handle is handed over on cancel
unsafe impl<O: Offset> Op for ReadSelect<'_, O> {
    fn prep(&mut self, sqe: &mut Sqe, hints: &mut Hints, _scratch: &Scratch) {
        let size = self.pool.buf_size();
        let offset = self.offset.position();
        sqe.prep_read(self.src.raw_fd(), ptr::null_mut(), size, offset);
        sqe.add_flag(self.src.flags());
        sqe.buffer_select(self.pool.gid().get());
        hints.set_used_group_id(self.pool.gid());
    }

    fn cancel(self) -> (Cancellation, bool) {
        (self.pool.into_cancel(), true)
    }

    fn matches(&self, uid: UringId) -> bool {
        self.src.matches(uid) && self.pool.matches(uid)
    }
}

impl<U: UringProxy, O: Offset> SingleOp<U> for ReadSelect<'_, O> {
    type Output = Result<SelectBuf, Errno>;

    fn result(self, cqe: CompletionResult, _: &U) -> Self::Output {
        match (expect_positive(&cqe), cqe.buffer_id()) {
            // SAFETY: we got the CQE, so the kernel is done with the buffer and
            // wrote exactly the number of bytes it returned
            (Ok(n), Some(bid)) => Ok(unsafe { self.pool.take(bid, n as u32) }),
            (Err(err), None) => Err(err),
            (Err(err), Some(bid)) => {
                // SAFETY: the bid comes from this CQE, and 0 bytes are always
                // initialized
                drop(unsafe { self.pool.take(bid, 0) });
                Err(err)
            }
            (Ok(_), None) => unreachable!("buffer select read completed without a buffer"),
        }
    }
}

/// The multishot variant of [`ReadSelect`]: a stream of buffers picked from
/// `pool`, one per read, for as long as data keeps arriving. Only for pollable
/// fds (pipes, sockets, ...); others fail with `EBADFD`.
///
/// The stream ends at EOF, or after the first error. Running out of buffers
/// is an error too (`ENOBUFS`), after which a new read has to be submitted.
///
/// Holds its own handle to the pool, like [`ReadSelect`]. Buffers read but not
/// taken out when the stream is dropped go back to the pool. Also like
/// [`ReadSelect`], it has to be run with [`Op::run_on_unchecked`].
pub struct ReadSelectMulti<'a> {
    src: RawSrc<'a>,
    pool: SelectPool,
}

impl<'a> ReadSelectMulti<'a> {
    pub fn new(src: &'a impl IoSrc, pool: &SelectPool) -> Self {
        Self {
            src: src.raw_src(),
            pool: pool.clone(),
        }
    }
}

// SAFETY: the SQE references no memory, the kernel picks a buffer from the
// pool, whose handle is handed over on cancel
unsafe impl Op for ReadSelectMulti<'_> {
    fn prep(&mut self, sqe: &mut Sqe, hints: &mut Hints, _scratch: &Scratch) {
        // a length of 0 reads up to the size of the picked buffer
        sqe.prep_read_multishot(
            self.src.raw_fd(),
            0,
            Current.position(),
            self.pool.gid().get(),
        );
        sqe.add_flag(self.src.flags());
        hints.set_used_group_id(self.pool.gid());
    }

    fn cancel(self) -> (Cancellation, bool) {
        (self.pool.into_cancel(), true)
    }

    fn matches(&self, uid: UringId) -> bool {
        self.src.matches(uid) && self.pool.matches(uid)
    }
}

impl<U: UringProxy> MultiOp<U> for ReadSelectMulti<'_> {
    type Output = Result<SelectBuf, Errno>;

    fn result(&mut self, cqe: CompletionResult, _: &U) -> Option<Self::Output> {
        match (expect_positive(&cqe), cqe.buffer_id()) {
            // SAFETY: the kernel is done with the buffer and wrote exactly n bytes
            (Ok(n), Some(bid)) => Some(Ok(unsafe { self.pool.clone().take(bid, n as u32) })),
            // EOF, the final CQE carries no buffer
            (Ok(0), None) => None,
            (Err(err), None) => Some(Err(err)),
            (Err(err), Some(bid)) => {
                // SAFETY: the bid comes from this CQE, and 0 bytes are always initialized
                drop(unsafe { self.pool.clone().take(bid, 0) });
                Some(Err(err))
            }
            (Ok(_), None) => unreachable!("buffer select read completed without a buffer"),
        }
    }
}

/// Opens a file (relative to the current directory) as a [`UringFd`].
///
/// `O_CLOEXEC` is always added, like `std` does.
pub struct Open<'a> {
    path: &'a CStr,
    flags: OFlags,
    mode: Mode,
}

impl<'a> Open<'a> {
    pub const fn new(path: &'a CStr, flags: OFlags, mode: Mode) -> Self {
        Self {
            path,
            flags: flags.union(OFlags::CLOEXEC),
            mode,
        }
    }
}

// SAFETY: the SQE only references the path's copy in scratch, which the
// kernel reads during submit, so the borrowed path only has to live for prep
unsafe impl Op for Open<'_> {
    fn prep(&mut self, sqe: &mut Sqe, hints: &mut Hints, scratch: &Scratch) {
        sqe.prep_openat(
            CWD.as_raw_fd(),
            scratch.alloc_cstr(self.path),
            self.flags,
            self.mode.bits(),
        );
        hints.set_creates_raw_fd();
    }
}

// SAFETY: holds no ring-bound resources
unsafe impl AnyRing for Open<'_> {}

impl<U: UringProxy> SingleOp<U> for Open<'_> {
    type Output = Result<UringFd<U>, Errno>;

    fn result(self, cqe: CompletionResult, ring: &U) -> Self::Output {
        let fd = expect_positive(&cqe)?;
        // SAFETY: the kernel just opened the fd for this op, nothing else owns it
        Ok(unsafe { UringFd::from_raw(fd as RawFd, ring.clone()) })
    }
}

/// Opens a file (relative to the current directory) as a [`DirectFd`] in a
/// slot the kernel picks.
///
/// `O_CLOEXEC` is ignored: direct descriptors aren't inherited anyway. Fails
/// with `ENFILE` when the table is full.
pub struct OpenDirect<'a> {
    path: &'a CStr,
    flags: OFlags,
    mode: Mode,
}

impl<'a> OpenDirect<'a> {
    pub const fn new(path: &'a CStr, flags: OFlags, mode: Mode) -> Self {
        Self {
            path,
            flags: flags.difference(OFlags::CLOEXEC),
            mode,
        }
    }
}

// SAFETY: the SQE only references the path's copy in scratch, which the
// kernel reads during submit, so the borrowed path only has to live for prep
unsafe impl Op for OpenDirect<'_> {
    fn prep(&mut self, sqe: &mut Sqe, hints: &mut Hints, scratch: &Scratch) {
        sqe.prep_openat(
            CWD.as_raw_fd(),
            scratch.alloc_cstr(self.path),
            self.flags,
            self.mode.bits(),
        );
        sqe.set_file_index(FILE_INDEX_ALLOC);
        hints.set_creates_direct_fd();
    }
}

// SAFETY: holds no ring-bound resources
unsafe impl AnyRing for OpenDirect<'_> {}

impl<U: UringProxy> SingleOp<U> for OpenDirect<'_> {
    type Output = Result<DirectFd<U>, Errno>;

    fn result(self, cqe: CompletionResult, ring: &U) -> Self::Output {
        let slot = expect_positive(&cqe)?;
        // SAFETY: the kernel allocated the slot for this op in `ring`'s table
        // (the one it ran on), and nothing else owns it
        Ok(unsafe { DirectFd::from_raw(slot as u32, ring.clone()) })
    }
}
