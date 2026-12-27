use core::ptr;
use std::ffi::CStr;

use rustix::{
    fd::{AsRawFd, RawFd},
    fs::{CWD, Mode, OFlags},
    io::Errno,
    io_uring::{IoringSendFlags, RecvFlags, SendFlags},
    net::{self, AddressFamily, Protocol, SocketFlags, SocketType, addr::SocketAddrArg},
};

use crate::{
    managed::{
        UringProxy,
        buffer::{InFlight, IoBuf, IoBufBundle, IoBufBundleMut, IoBufFixed, IoBufMut},
        cancellation::Cancellation,
        completion::{CompExtra, CompResult},
        fd::{DirectFd, IoSrc, RawSrc, UringFd},
        group::{Fix, Order, Ordered, SelectBuf, SelectBundle, SelectPool, UnFixed},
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

const fn expect_positive(res: &CompResult) -> Result<usize, Errno> {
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

    fn result(self, cqe: CompResult, _: &U) -> Self::Output {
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

    fn result(self, cqe: CompResult, _: &U) -> Self::Output {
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

    fn result(self, cqe: CompResult, _: &U) -> Self::Output {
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

    fn result(self, cqe: CompResult, _: &U) -> Self::Output {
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
        self.src.matches(uid) && self.buf.raw_matches(uid)
    }
}

// SAFETY: a direct descriptor of another ring just names a different file, and
// the kernel fails the op with `EFAULT` unless the buffer lies within the one
// registered at its index in the ring it runs on
unsafe impl<B: IoBufFixed + IoBufMut, O: Offset> AnyRing for ReadFixed<'_, B, O> {}

impl<U: UringProxy, B: IoBufFixed + IoBufMut, O: Offset> SingleOp<U> for ReadFixed<'_, B, O> {
    type Output = (B, Result<usize, Errno>);

    fn result(self, cqe: CompResult, _: &U) -> Self::Output {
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
        self.src.matches(uid) && self.buf.raw_matches(uid)
    }
}

// SAFETY: a direct descriptor of another ring just names a different file, and
// the kernel fails the op with `EFAULT` unless the buffer lies within the one
// registered at its index in the ring it runs on
unsafe impl<B: IoBufFixed + IoBuf, O: Offset> AnyRing for WriteFixed<'_, B, O> {}

impl<U: UringProxy, B: IoBufFixed + IoBuf, O: Offset> SingleOp<U> for WriteFixed<'_, B, O> {
    type Output = (B, Result<usize, Errno>);

    fn result(self, cqe: CompResult, _: &U) -> Self::Output {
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
        self.src.matches(uid) && self.buf.raw_matches(uid)
    }
}

// SAFETY: a direct descriptor of another ring just names a different file, and
// the kernel fails the op with `EFAULT` unless the buffer lies within the one
// registered at its index in the ring it runs on
unsafe impl<B: IoBufFixed + IoBuf> AnyRing for SendZc<'_, B> {}

impl<U: UringProxy, B: IoBufFixed + IoBuf> SingleOp<U> for SendZc<'_, B> {
    type Output = Result<usize, Errno>;

    fn result(self, cqe: CompResult, _: &U) -> Self::Output {
        // SAFETY: no notification follows (or it was merged in), so the kernel
        // is done with the buffer
        drop(unsafe { self.buf.into_inner() });
        expect_positive(&cqe)
    }

    fn result_more(&mut self, cqe: CompResult) -> Self::Output {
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
pub struct ReadSelect<'a, O: Offset = Current, F: Fix = UnFixed> {
    src: RawSrc<'a>,
    pool: SelectPool<F>,
    offset: O,
}

impl<'a, F: Fix> ReadSelect<'a, Current, F> {
    pub fn new<O: Order>(src: &'a impl IoSrc, pool: &SelectPool<F, O>) -> Self {
        Self {
            src: src.raw_src(),
            pool: pool.forget_order(),
            offset: Current,
        }
    }
}

impl<'a, F: Fix> ReadSelect<'a, At, F> {
    pub fn new_at<O: Order>(src: &'a impl IoSrc, pool: &SelectPool<F, O>, offset: usize) -> Self {
        Self {
            src: src.raw_src(),
            pool: pool.forget_order(),
            offset: At(offset),
        }
    }
}

// SAFETY: the SQE references no memory, the kernel picks a buffer from the
// pool, whose handle is handed over on cancel
unsafe impl<O: Offset, F: Fix> Op for ReadSelect<'_, O, F> {
    fn prep(&mut self, sqe: &mut Sqe, hints: &mut Hints, _scratch: &Scratch) {
        let size = self.pool.buf_size();
        let offset = self.offset.position();
        sqe.prep_read(self.src.raw_fd(), ptr::null_mut(), size, offset);
        sqe.add_flag(self.src.flags());
        sqe.buffer_select(self.pool.gid().get());
        hints.set_used_group(self.pool.gid());
        hints.set_is_incremental(self.pool.is_incremental());
    }

    fn cancel(self) -> (Cancellation, bool) {
        (self.pool.into_cancel(), true)
    }

    fn matches(&self, uid: UringId) -> bool {
        self.src.matches(uid) && self.pool.matches(uid)
    }
}

impl<U: UringProxy, O: Offset, F: Fix> SingleOp<U> for ReadSelect<'_, O, F> {
    type Output = Result<SelectBuf<F>, Errno>;

    fn result(self, cqe: CompResult, _: &U) -> Self::Output {
        match (expect_positive(&cqe), cqe.buffer_id()) {
            // SAFETY: we got the CQE, so the kernel is done with the buffer and
            // wrote exactly the number of bytes it returned
            (Ok(n), Some(bid)) => Ok(unsafe { self.pool.take_buf(bid, n as u32, cqe.offset()) }),
            (Err(err), None) => Err(err),
            (Err(err), Some(bid)) => {
                // SAFETY: the bid comes from this CQE, and 0 bytes are always
                // initialized
                drop(unsafe { self.pool.take_buf(bid, 0, cqe.offset()) });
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
pub struct ReadSelectMulti<'a, F: Fix = UnFixed> {
    src: RawSrc<'a>,
    pool: SelectPool<F>,
}

impl<'a, F: Fix> ReadSelectMulti<'a, F> {
    pub fn new<O: Order>(src: &'a impl IoSrc, pool: &SelectPool<F, O>) -> Self {
        Self {
            src: src.raw_src(),
            pool: pool.forget_order(),
        }
    }
}

// SAFETY: the SQE references no memory, the kernel picks a buffer from the
// pool, whose handle is handed over on cancel
unsafe impl<F: Fix> Op for ReadSelectMulti<'_, F> {
    fn prep(&mut self, sqe: &mut Sqe, hints: &mut Hints, _scratch: &Scratch) {
        // a length of 0 reads up to the size of the picked buffer
        sqe.prep_read_multishot(
            self.src.raw_fd(),
            0,
            Current.position(),
            self.pool.gid().get(),
        );
        sqe.add_flag(self.src.flags());
        hints.set_used_group(self.pool.gid());
        hints.set_is_incremental(self.pool.is_incremental());
    }

    fn cancel(self) -> (Cancellation, bool) {
        (self.pool.into_cancel(), true)
    }

    fn matches(&self, uid: UringId) -> bool {
        self.src.matches(uid) && self.pool.matches(uid)
    }
}

impl<U: UringProxy, F: Fix> MultiOp<U> for ReadSelectMulti<'_, F> {
    type Output = Result<SelectBuf<F>, Errno>;

    fn result(&mut self, cqe: (CompResult, CompExtra), _: &U) -> Option<Self::Output> {
        match (expect_positive(&cqe.0), cqe.0.buffer_id()) {
            // SAFETY: the kernel is done with the buffer and wrote exactly n bytes
            (Ok(n), Some(bid)) => {
                let off = cqe.0.offset();
                Some(Ok(unsafe {
                    self.pool.clone().take_buf(bid, n as u32, off)
                }))
            }
            // EOF, the final CQE carries no buffer
            (Ok(0), None) => None,
            (Err(err), None) => Some(Err(err)),
            (Err(err), Some(bid)) => {
                // SAFETY: the bid comes from this CQE, and 0 bytes are always initialized
                drop(unsafe { self.pool.clone().take_buf(bid, 0, cqe.0.offset()) });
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

    fn result(self, cqe: CompResult, ring: &U) -> Self::Output {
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

    fn result(self, cqe: CompResult, ring: &U) -> Self::Output {
        let slot = expect_positive(&cqe)?;
        // SAFETY: the kernel allocated the slot for this op in `ring`'s table
        // (the one it ran on), and nothing else owns it
        Ok(unsafe { DirectFd::from_raw(slot as u32, ring.clone()) })
    }
}

/// Creates a socket as a [`UringFd`], like `socket`/`socket_with`.
pub struct Socket {
    domain: AddressFamily,
    ty: SocketType,
    flags: SocketFlags,
    protocol: Option<Protocol>,
}

impl Socket {
    pub const fn new(domain: AddressFamily, ty: SocketType, protocol: Option<Protocol>) -> Self {
        Self::with_flags(domain, ty, SocketFlags::empty(), protocol)
    }

    pub const fn with_flags(
        domain: AddressFamily,
        ty: SocketType,
        flags: SocketFlags,
        protocol: Option<Protocol>,
    ) -> Self {
        Self {
            domain,
            ty,
            flags,
            protocol,
        }
    }
}

// SAFETY: the SQE references no memory
unsafe impl Op for Socket {
    fn prep(&mut self, sqe: &mut Sqe, hints: &mut Hints, _scratch: &Scratch) {
        let ty = SocketType::from_raw(self.ty.as_raw() | self.flags.bits());
        sqe.prep_socket(self.domain, ty, self.protocol, 0);
        hints.set_creates_raw_fd();
    }
}

// SAFETY: holds no ring-bound resources
unsafe impl AnyRing for Socket {}

impl<U: UringProxy> SingleOp<U> for Socket {
    type Output = Result<UringFd<U>, Errno>;

    fn result(self, cqe: CompResult, ring: &U) -> Self::Output {
        let fd = expect_positive(&cqe)?;
        // SAFETY: the kernel just created the fd for this op, nothing else owns it
        Ok(unsafe { UringFd::from_raw(fd as RawFd, ring.clone()) })
    }
}

/// Creates a socket as a [`DirectFd`] in a slot the kernel picks.
///
/// Fails with `ENFILE` when the table is full, and with `EINVAL` for
/// `SOCK_CLOEXEC` (direct descriptors aren't inherited anyway).
pub struct SocketDirect {
    domain: AddressFamily,
    ty: SocketType,
    flags: SocketFlags,
    protocol: Option<Protocol>,
}

impl SocketDirect {
    pub const fn new(domain: AddressFamily, ty: SocketType, protocol: Option<Protocol>) -> Self {
        Self::with_flags(domain, ty, SocketFlags::empty(), protocol)
    }

    pub const fn with_flags(
        domain: AddressFamily,
        ty: SocketType,
        flags: SocketFlags,
        protocol: Option<Protocol>,
    ) -> Self {
        Self {
            domain,
            ty,
            flags,
            protocol,
        }
    }
}

// SAFETY: the SQE references no memory
unsafe impl Op for SocketDirect {
    fn prep(&mut self, sqe: &mut Sqe, hints: &mut Hints, _scratch: &Scratch) {
        let ty = SocketType::from_raw(self.ty.as_raw() | self.flags.bits());
        sqe.prep_socket_direct_alloc(self.domain, ty, self.protocol, 0);
        hints.set_creates_direct_fd();
    }
}

// SAFETY: holds no ring-bound resources
unsafe impl AnyRing for SocketDirect {}

impl<U: UringProxy> SingleOp<U> for SocketDirect {
    type Output = Result<DirectFd<U>, Errno>;

    fn result(self, cqe: CompResult, ring: &U) -> Self::Output {
        let slot = expect_positive(&cqe)?;
        // SAFETY: the kernel allocated the slot for this op in `ring`'s table
        // (the one it ran on), and nothing else owns it
        Ok(unsafe { DirectFd::from_raw(slot as u32, ring.clone()) })
    }
}

/// Binds the socket to `addr`.
pub struct Bind<'a, A: SocketAddrArg> {
    src: RawSrc<'a>,
    addr: &'a A,
}

impl<'a, A: SocketAddrArg> Bind<'a, A> {
    pub fn new(src: &'a impl IoSrc, addr: &'a A) -> Self {
        Self {
            src: src.raw_src(),
            addr,
        }
    }
}

// SAFETY: the SQE only references the address' copy in scratch, which the
// kernel copies during submit, so the borrowed address only has to live for prep
unsafe impl<A: SocketAddrArg> Op for Bind<'_, A> {
    fn prep(&mut self, sqe: &mut Sqe, _hints: &mut Hints, scratch: &Scratch) {
        let (addr, len) = scratch.alloc_sockaddr(self.addr);
        sqe.prep_bind(self.src.raw_fd(), addr, len);
        sqe.add_flag(self.src.flags());
    }

    fn matches(&self, uid: UringId) -> bool {
        self.src.matches(uid)
    }
}

// SAFETY: the only ring-bound resource is the source, and a direct descriptor
// of another ring just names a different file
unsafe impl<A: SocketAddrArg> AnyRing for Bind<'_, A> {}

impl<U: UringProxy, A: SocketAddrArg> SingleOp<U> for Bind<'_, A> {
    type Output = Result<(), Errno>;

    fn result(self, cqe: CompResult, _: &U) -> Self::Output {
        expect_positive(&cqe).map(drop)
    }
}

/// Marks the socket as accepting connections, with up to `backlog` pending.
pub struct Listen<'a> {
    src: RawSrc<'a>,
    backlog: i32,
}

impl<'a> Listen<'a> {
    pub fn new(src: &'a impl IoSrc, backlog: i32) -> Self {
        Self {
            src: src.raw_src(),
            backlog,
        }
    }
}

// SAFETY: the SQE references no memory
unsafe impl Op for Listen<'_> {
    fn prep(&mut self, sqe: &mut Sqe, _hints: &mut Hints, _scratch: &Scratch) {
        sqe.prep_listen(self.src.raw_fd(), self.backlog);
        sqe.add_flag(self.src.flags());
    }

    fn matches(&self, uid: UringId) -> bool {
        self.src.matches(uid)
    }
}

// SAFETY: the only ring-bound resource is the source, and a direct descriptor
// of another ring just names a different file
unsafe impl AnyRing for Listen<'_> {}

impl<U: UringProxy> SingleOp<U> for Listen<'_> {
    type Output = Result<(), Errno>;

    fn result(self, cqe: CompResult, _: &U) -> Self::Output {
        expect_positive(&cqe).map(drop)
    }
}

/// Connects the socket to `addr`.
pub struct Connect<'a, A: SocketAddrArg> {
    src: RawSrc<'a>,
    addr: &'a A,
}

impl<'a, A: SocketAddrArg> Connect<'a, A> {
    pub fn new(src: &'a impl IoSrc, addr: &'a A) -> Self {
        Self {
            src: src.raw_src(),
            addr,
        }
    }
}

// SAFETY: the SQE only references the address' copy in scratch, which the
// kernel copies during submit, so the borrowed address only has to live for prep
unsafe impl<A: SocketAddrArg> Op for Connect<'_, A> {
    fn prep(&mut self, sqe: &mut Sqe, _hints: &mut Hints, scratch: &Scratch) {
        let (addr, len) = scratch.alloc_sockaddr(self.addr);
        sqe.prep_connect(self.src.raw_fd(), addr, len);
        sqe.add_flag(self.src.flags());
    }

    fn matches(&self, uid: UringId) -> bool {
        self.src.matches(uid)
    }
}

// SAFETY: the only ring-bound resource is the source, and a direct descriptor
// of another ring just names a different file
unsafe impl<A: SocketAddrArg> AnyRing for Connect<'_, A> {}

impl<U: UringProxy, A: SocketAddrArg> SingleOp<U> for Connect<'_, A> {
    type Output = Result<(), Errno>;

    fn result(self, cqe: CompResult, _: &U) -> Self::Output {
        expect_positive(&cqe).map(drop)
    }
}

/// Accepts a connection on a listening socket, as a [`UringFd`], like
/// `accept`/`accept_with`.
///
/// The peer address isn't returned: the kernel writes it when the op runs, so
/// it would need memory that outlives a cancelled op. `getpeername` has it.
pub struct Accept<'a> {
    src: RawSrc<'a>,
    flags: SocketFlags,
}

impl<'a> Accept<'a> {
    pub fn new(src: &'a impl IoSrc) -> Self {
        Self::with_flags(src, SocketFlags::empty())
    }

    pub fn with_flags(src: &'a impl IoSrc, flags: SocketFlags) -> Self {
        Self {
            src: src.raw_src(),
            flags,
        }
    }
}

// SAFETY: the SQE references no memory
unsafe impl Op for Accept<'_> {
    fn prep(&mut self, sqe: &mut Sqe, hints: &mut Hints, _scratch: &Scratch) {
        let (addr, len) = (ptr::null_mut(), ptr::null_mut());
        sqe.prep_accept(self.src.raw_fd(), addr, len, self.flags);
        sqe.add_flag(self.src.flags());
        hints.set_creates_raw_fd();
    }

    fn matches(&self, uid: UringId) -> bool {
        self.src.matches(uid)
    }
}

// SAFETY: the only ring-bound resource is the source, and a direct descriptor
// of another ring just names a different file
unsafe impl AnyRing for Accept<'_> {}

impl<U: UringProxy> SingleOp<U> for Accept<'_> {
    type Output = Result<UringFd<U>, Errno>;

    fn result(self, cqe: CompResult, ring: &U) -> Self::Output {
        let fd = expect_positive(&cqe)?;
        // SAFETY: the kernel just created the fd for this op, nothing else owns it
        Ok(unsafe { UringFd::from_raw(fd as RawFd, ring.clone()) })
    }
}

/// Accepts a connection on a listening socket, as a [`DirectFd`] in a slot the
/// kernel picks.
///
/// Like [`Accept`], the peer address isn't returned. Fails with `ENFILE` when
/// the table is full, and with `EINVAL` for `SOCK_CLOEXEC`.
pub struct AcceptDirect<'a> {
    src: RawSrc<'a>,
    flags: SocketFlags,
}

impl<'a> AcceptDirect<'a> {
    pub fn new(src: &'a impl IoSrc) -> Self {
        Self::with_flags(src, SocketFlags::empty())
    }

    pub fn with_flags(src: &'a impl IoSrc, flags: SocketFlags) -> Self {
        Self {
            src: src.raw_src(),
            flags,
        }
    }
}

// SAFETY: the SQE references no memory
unsafe impl Op for AcceptDirect<'_> {
    fn prep(&mut self, sqe: &mut Sqe, hints: &mut Hints, _scratch: &Scratch) {
        let (addr, len) = (ptr::null_mut(), ptr::null_mut());
        let (fd, flags) = (self.src.raw_fd(), self.flags);
        sqe.prep_accept_direct(fd, addr, len, flags, FILE_INDEX_ALLOC);
        sqe.add_flag(self.src.flags());
        hints.set_creates_direct_fd();
    }

    fn matches(&self, uid: UringId) -> bool {
        self.src.matches(uid)
    }
}

// SAFETY: a direct descriptor source of another ring just names a different
// file, and the accepted one is created in the ring the op runs on
unsafe impl AnyRing for AcceptDirect<'_> {}

impl<U: UringProxy> SingleOp<U> for AcceptDirect<'_> {
    type Output = Result<DirectFd<U>, Errno>;

    fn result(self, cqe: CompResult, ring: &U) -> Self::Output {
        let slot = expect_positive(&cqe)?;
        // SAFETY: the kernel allocated the slot for this op in `ring`'s table
        // (the one it ran on), and nothing else owns it
        Ok(unsafe { DirectFd::from_raw(slot as u32, ring.clone()) })
    }
}

/// The multishot variant of [`Accept`]: a stream of accepted connections, as
/// [`UringFd`]s, from a single submission.
///
/// The stream ends after the first error. Connections accepted but not taken
/// out when the stream is dropped are closed.
pub struct AcceptMulti<'a> {
    src: RawSrc<'a>,
    flags: SocketFlags,
}

impl<'a> AcceptMulti<'a> {
    pub fn new(src: &'a impl IoSrc) -> Self {
        Self::with_flags(src, SocketFlags::empty())
    }

    pub fn with_flags(src: &'a impl IoSrc, flags: SocketFlags) -> Self {
        Self {
            src: src.raw_src(),
            flags,
        }
    }
}

// SAFETY: the SQE references no memory
unsafe impl Op for AcceptMulti<'_> {
    fn prep(&mut self, sqe: &mut Sqe, hints: &mut Hints, _scratch: &Scratch) {
        let (addr, len) = (ptr::null_mut(), ptr::null_mut());
        sqe.prep_multishot_accept(self.src.raw_fd(), addr, len, self.flags);
        sqe.add_flag(self.src.flags());
        hints.set_creates_raw_fd();
    }

    fn matches(&self, uid: UringId) -> bool {
        self.src.matches(uid)
    }
}

// SAFETY: the only ring-bound resource is the source, and a direct descriptor
// of another ring just names a different file
unsafe impl AnyRing for AcceptMulti<'_> {}

impl<U: UringProxy> MultiOp<U> for AcceptMulti<'_> {
    type Output = Result<UringFd<U>, Errno>;

    fn result(&mut self, cqe: (CompResult, CompExtra), ring: &U) -> Option<Self::Output> {
        let res = expect_positive(&cqe.0).map(|fd| {
            // SAFETY: the kernel just created the fd for this op, nothing else owns it
            unsafe { UringFd::from_raw(fd as RawFd, ring.clone()) }
        });
        Some(res)
    }
}

/// The multishot variant of [`AcceptDirect`]: a stream of accepted
/// connections, as [`DirectFd`]s in slots the kernel picks, from a single
/// submission.
///
/// The stream ends after the first error, which includes `ENFILE` when the
/// table is full. Fails with `EINVAL` for `SOCK_CLOEXEC`. Connections accepted but not taken out when the stream is
/// dropped are closed.
pub struct AcceptDirectMulti<'a> {
    src: RawSrc<'a>,
    flags: SocketFlags,
}

impl<'a> AcceptDirectMulti<'a> {
    pub fn new(src: &'a impl IoSrc) -> Self {
        Self::with_flags(src, SocketFlags::empty())
    }

    pub fn with_flags(src: &'a impl IoSrc, flags: SocketFlags) -> Self {
        Self {
            src: src.raw_src(),
            flags,
        }
    }
}

// SAFETY: the SQE references no memory
unsafe impl Op for AcceptDirectMulti<'_> {
    fn prep(&mut self, sqe: &mut Sqe, hints: &mut Hints, _scratch: &Scratch) {
        let (addr, len) = (ptr::null_mut(), ptr::null_mut());
        sqe.prep_multishot_accept_direct(self.src.raw_fd(), addr, len, self.flags);
        sqe.add_flag(self.src.flags());
        hints.set_creates_direct_fd();
    }

    fn matches(&self, uid: UringId) -> bool {
        self.src.matches(uid)
    }
}

// SAFETY: a direct descriptor source of another ring just names a different
// file, and the accepted ones are created in the ring the op runs on
unsafe impl AnyRing for AcceptDirectMulti<'_> {}

impl<U: UringProxy> MultiOp<U> for AcceptDirectMulti<'_> {
    type Output = Result<DirectFd<U>, Errno>;

    fn result(&mut self, cqe: (CompResult, CompExtra), ring: &U) -> Option<Self::Output> {
        let res = expect_positive(&cqe.0).map(|slot| {
            // SAFETY: the kernel allocated the slot for this op in `ring`'s
            // table (the one it ran on), and nothing else owns it
            unsafe { DirectFd::from_raw(slot as u32, ring.clone()) }
        });
        Some(res)
    }
}

/// Sends a buffer on a connected socket, like `send`.
pub struct Send<'a, B: IoBuf> {
    src: RawSrc<'a>,
    buf: InFlight<B>,
    flags: SendFlags,
}

impl<'a, B: IoBuf> Send<'a, B> {
    pub fn new(src: &'a impl IoSrc, buf: B) -> Self {
        Self::with_flags(src, buf, SendFlags::empty())
    }

    pub fn with_flags(src: &'a impl IoSrc, buf: B, flags: SendFlags) -> Self {
        Self {
            src: src.raw_src(),
            buf: InFlight::new(buf),
            flags,
        }
    }
}

// SAFETY: the SQE only references the buffer, which lives behind `InFlight`
// and is handed over on cancel
unsafe impl<B: IoBuf> Op for Send<'_, B> {
    fn prep(&mut self, sqe: &mut Sqe, _hints: &mut Hints, _scratch: &Scratch) {
        let (ptr, len) = self.buf.raw_buf();
        let len = len.min(u32::MAX as usize);
        sqe.prep_send(self.src.raw_fd(), ptr, len, self.flags);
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
unsafe impl<B: IoBuf> AnyRing for Send<'_, B> {}

impl<U: UringProxy, B: IoBuf> SingleOp<U> for Send<'_, B> {
    type Output = (B, Result<usize, Errno>);

    fn result(self, cqe: CompResult, _: &U) -> Self::Output {
        // SAFETY: we got the CQE, so the kernel is done with the buffer
        let buf = unsafe { self.buf.into_inner() };
        (buf, expect_positive(&cqe))
    }
}

/// Receives into a buffer from a connected socket, like `recv`. A result of 0
/// means the peer shut down its side (or the buffer was empty).
pub struct Recv<'a, B: IoBufMut> {
    src: RawSrc<'a>,
    buf: InFlight<B>,
    flags: RecvFlags,
}

impl<'a, B: IoBufMut> Recv<'a, B> {
    pub fn new(src: &'a impl IoSrc, buf: B) -> Self {
        Self::with_flags(src, buf, RecvFlags::empty())
    }

    pub fn with_flags(src: &'a impl IoSrc, buf: B, flags: RecvFlags) -> Self {
        Self {
            src: src.raw_src(),
            buf: InFlight::new(buf),
            flags,
        }
    }
}

// SAFETY: the SQE only references the buffer, which lives behind `InFlight`
// and is handed over on cancel
unsafe impl<B: IoBufMut> Op for Recv<'_, B> {
    fn prep(&mut self, sqe: &mut Sqe, _hints: &mut Hints, _scratch: &Scratch) {
        let (ptr, len) = self.buf.raw_buf_mut();
        let len = len.min(u32::MAX as usize);
        sqe.prep_recv(self.src.raw_fd(), ptr, len, self.flags);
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
unsafe impl<B: IoBufMut> AnyRing for Recv<'_, B> {}

impl<U: UringProxy, B: IoBufMut> SingleOp<U> for Recv<'_, B> {
    type Output = (B, Result<usize, Errno>);

    fn result(self, cqe: CompResult, _: &U) -> Self::Output {
        let res = expect_positive(&cqe);
        // SAFETY: we got the CQE, so the kernel is done with the buffer
        let buf = match res {
            Ok(n) => unsafe { self.buf.into_inner_init(n) },
            Err(_) => unsafe { self.buf.into_inner() },
        };
        (buf, res)
    }
}

/// Sends a buffer to `addr`, like `sendto`, for unconnected (datagram)
/// sockets.
pub struct SendTo<'a, B: IoBuf, A: SocketAddrArg> {
    src: RawSrc<'a>,
    buf: InFlight<B>,
    addr: &'a A,
    flags: SendFlags,
}

impl<'a, B: IoBuf, A: SocketAddrArg> SendTo<'a, B, A> {
    pub fn new(src: &'a impl IoSrc, buf: B, addr: &'a A) -> Self {
        Self::with_flags(src, buf, addr, SendFlags::empty())
    }

    pub fn with_flags(src: &'a impl IoSrc, buf: B, addr: &'a A, flags: SendFlags) -> Self {
        Self {
            src: src.raw_src(),
            buf: InFlight::new(buf),
            addr,
            flags,
        }
    }
}

// SAFETY: the SQE references the buffer, which lives behind `InFlight` and is
// handed over on cancel, and the address' copy in scratch, which the kernel
// copies during submit, so the borrowed address only has to live for prep
unsafe impl<B: IoBuf, A: SocketAddrArg> Op for SendTo<'_, B, A> {
    fn prep(&mut self, sqe: &mut Sqe, _hints: &mut Hints, scratch: &Scratch) {
        let (ptr, len) = self.buf.raw_buf();
        let len = len.min(u32::MAX as usize);
        let (addr, addr_len) = scratch.alloc_sockaddr(self.addr);
        sqe.prep_sendto(self.src.raw_fd(), ptr, len, self.flags, addr, addr_len);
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
unsafe impl<B: IoBuf, A: SocketAddrArg> AnyRing for SendTo<'_, B, A> {}

impl<U: UringProxy, B: IoBuf, A: SocketAddrArg> SingleOp<U> for SendTo<'_, B, A> {
    type Output = (B, Result<usize, Errno>);

    fn result(self, cqe: CompResult, _: &U) -> Self::Output {
        // SAFETY: we got the CQE, so the kernel is done with the buffer
        let buf = unsafe { self.buf.into_inner() };
        (buf, expect_positive(&cqe))
    }
}

/// The multishot, buffer select variant of [`Recv`]: a stream of buffers
/// picked from `pool`, one per receive, for as long as data keeps arriving.
///
/// The stream ends when the peer shuts down its side, or after the first
/// error. Running out of buffers is an error too (`ENOBUFS`), after which a
/// new receive has to be submitted.
///
/// Holds its own handle to the pool, like [`ReadSelect`]. Buffers received but
/// not taken out when the stream is dropped go back to the pool. Also like
/// [`ReadSelect`], it has to be run with [`Op::run_on_unchecked`].
pub struct RecvMulti<'a, F: Fix = UnFixed> {
    src: RawSrc<'a>,
    pool: SelectPool<F>,
    flags: RecvFlags,
}

impl<'a, F: Fix> RecvMulti<'a, F> {
    pub fn new<O: Order>(src: &'a impl IoSrc, pool: &SelectPool<F, O>) -> Self {
        Self::with_flags(src, pool, RecvFlags::empty())
    }

    pub fn with_flags<O: Order>(
        src: &'a impl IoSrc,
        pool: &SelectPool<F, O>,
        flags: RecvFlags,
    ) -> Self {
        Self {
            src: src.raw_src(),
            pool: pool.forget_order(),
            flags,
        }
    }
}

// SAFETY: the SQE references no memory, the kernel picks a buffer from the
// pool, whose handle is handed over on cancel
unsafe impl<F: Fix> Op for RecvMulti<'_, F> {
    fn prep(&mut self, sqe: &mut Sqe, hints: &mut Hints, _scratch: &Scratch) {
        // a length of 0 receives up to the size of the picked buffer
        sqe.prep_recv_multishot(self.src.raw_fd(), ptr::null_mut(), 0, self.flags);
        sqe.buffer_select(self.pool.gid().get());
        sqe.add_flag(self.src.flags());
        hints.set_used_group(self.pool.gid());
        hints.set_is_incremental(self.pool.is_incremental());
    }

    fn cancel(self) -> (Cancellation, bool) {
        (self.pool.into_cancel(), true)
    }

    fn matches(&self, uid: UringId) -> bool {
        self.src.matches(uid) && self.pool.matches(uid)
    }
}

impl<U: UringProxy, F: Fix> MultiOp<U> for RecvMulti<'_, F> {
    type Output = Result<SelectBuf<F>, Errno>;

    fn result(&mut self, cqe: (CompResult, CompExtra), _: &U) -> Option<Self::Output> {
        match (expect_positive(&cqe.0), cqe.0.buffer_id()) {
            // SAFETY: the kernel is done with the buffer and wrote exactly n bytes
            (Ok(n), Some(bid)) => {
                let off = cqe.0.offset();
                Some(Ok(unsafe {
                    self.pool.clone().take_buf(bid, n as u32, off)
                }))
            }
            // the peer shut down, the final CQE carries no buffer
            (Ok(0), None) => None,
            (Err(err), None) => Some(Err(err)),
            (Err(err), Some(bid)) => {
                // SAFETY: the bid comes from this CQE, and 0 bytes are always initialized
                drop(unsafe { self.pool.clone().take_buf(bid, 0, cqe.0.offset()) });
                Some(Err(err))
            }
            (Ok(_), None) => unreachable!("buffer select recv completed without a buffer"),
        }
    }
}

/// A receive into as many buffers of `pool` as the available data fills, in
/// one completion, handed out as a [`SelectBundle`]. Needs Linux 6.10.
///
/// The pool must be [`Ordered`]: the kernel only reports the first buffer, and
/// in an ordered pool the others are the ones after it.
///
/// Fails with `ENOBUFS` if the pool has no free buffer. Holds its own handle to
/// the pool, like [`ReadSelect`], and has to be run with
/// [`Op::run_on_unchecked`] too.
pub struct RecvBundle<'a, F: Fix = UnFixed> {
    src: RawSrc<'a>,
    pool: SelectPool<F>,
    flags: RecvFlags,
}

impl<'a, F: Fix> RecvBundle<'a, F> {
    pub fn new(src: &'a impl IoSrc, pool: &SelectPool<F, Ordered>) -> Self {
        Self::with_flags(src, pool, RecvFlags::empty())
    }

    pub fn with_flags(
        src: &'a impl IoSrc,
        pool: &SelectPool<F, Ordered>,
        flags: RecvFlags,
    ) -> Self {
        Self {
            src: src.raw_src(),
            pool: pool.forget_order(),
            flags,
        }
    }
}

// SAFETY: the SQE references no memory, the kernel picks buffers from the
// pool, whose handle is handed over on cancel
unsafe impl<F: Fix> Op for RecvBundle<'_, F> {
    fn prep(&mut self, sqe: &mut Sqe, hints: &mut Hints, _scratch: &Scratch) {
        sqe.prep_recv_bundle(self.src.raw_fd(), 0, self.flags);
        sqe.buffer_select(self.pool.gid().get());
        sqe.add_flag(self.src.flags());
        hints.set_used_group(self.pool.gid());
        hints.set_is_incremental(self.pool.is_incremental());
    }

    fn cancel(self) -> (Cancellation, bool) {
        (self.pool.into_cancel(), true)
    }

    fn matches(&self, uid: UringId) -> bool {
        self.src.matches(uid) && self.pool.matches(uid)
    }
}

/// The bundle of a bundle receive's CQE: empty when the peer shut down.
fn take_bundle<F: Fix>(pool: SelectPool<F>, cqe: &CompResult) -> Result<SelectBundle<F>, Errno> {
    let n = expect_positive(cqe)?;
    match cqe.buffer_id() {
        // SAFETY: the kernel is done with the buffers and filled exactly n
        // bytes, in order, from the offset in the first one
        Some(bid) => Ok(unsafe { pool.take_bundle(bid, n as u32, cqe.offset()) }),
        None if n == 0 => Ok(SelectBundle::empty(pool)),
        None => unreachable!("bundle recv completed without a buffer"),
    }
}

impl<U: UringProxy, F: Fix> SingleOp<U> for RecvBundle<'_, F> {
    type Output = Result<SelectBundle<F>, Errno>;

    fn result(self, cqe: CompResult, _: &U) -> Self::Output {
        take_bundle(self.pool, &cqe)
    }
}

/// The multishot variant of [`RecvBundle`]: a stream of bundles, one per
/// receive, for as long as data keeps arriving.
///
/// The stream ends when the peer shuts down its side, or after the first
/// error, like [`RecvMulti`].
pub struct RecvBundleMulti<'a, F: Fix = UnFixed> {
    src: RawSrc<'a>,
    pool: SelectPool<F>,
    flags: RecvFlags,
}

impl<'a, F: Fix> RecvBundleMulti<'a, F> {
    pub fn new(src: &'a impl IoSrc, pool: &SelectPool<F, Ordered>) -> Self {
        Self::with_flags(src, pool, RecvFlags::empty())
    }

    pub fn with_flags(
        src: &'a impl IoSrc,
        pool: &SelectPool<F, Ordered>,
        flags: RecvFlags,
    ) -> Self {
        Self {
            src: src.raw_src(),
            pool: pool.forget_order(),
            flags,
        }
    }
}

// SAFETY: the SQE references no memory, the kernel picks buffers from the
// pool, whose handle is handed over on cancel
unsafe impl<F: Fix> Op for RecvBundleMulti<'_, F> {
    fn prep(&mut self, sqe: &mut Sqe, hints: &mut Hints, _scratch: &Scratch) {
        sqe.prep_recv_bundle_multishot(self.src.raw_fd(), self.flags);
        sqe.buffer_select(self.pool.gid().get());
        sqe.add_flag(self.src.flags());
        hints.set_used_group(self.pool.gid());
        hints.set_is_incremental(self.pool.is_incremental());
    }

    fn cancel(self) -> (Cancellation, bool) {
        (self.pool.into_cancel(), true)
    }

    fn matches(&self, uid: UringId) -> bool {
        self.src.matches(uid) && self.pool.matches(uid)
    }
}

impl<U: UringProxy, F: Fix> MultiOp<U> for RecvBundleMulti<'_, F> {
    type Output = Result<SelectBundle<F>, Errno>;

    fn result(&mut self, cqe: (CompResult, CompExtra), _: &U) -> Option<Self::Output> {
        match take_bundle(self.pool.clone(), &cqe.0) {
            // the peer shut down
            Ok(bundle) if bundle.is_empty() && !cqe.0.has_more() => None,
            res => Some(res),
        }
    }
}

/// Shuts down part of a full-duplex connection, like `shutdown`.
pub struct Shutdown<'a> {
    src: RawSrc<'a>,
    how: net::Shutdown,
}

impl<'a> Shutdown<'a> {
    pub fn new(src: &'a impl IoSrc, how: net::Shutdown) -> Self {
        Self {
            src: src.raw_src(),
            how,
        }
    }
}

// SAFETY: the SQE references no memory
unsafe impl Op for Shutdown<'_> {
    fn prep(&mut self, sqe: &mut Sqe, _hints: &mut Hints, _scratch: &Scratch) {
        sqe.prep_shutdown(self.src.raw_fd(), self.how);
        sqe.add_flag(self.src.flags());
    }

    fn matches(&self, uid: UringId) -> bool {
        self.src.matches(uid)
    }
}

// SAFETY: the only ring-bound resource is the source, and a direct descriptor
// of another ring just names a different file
unsafe impl AnyRing for Shutdown<'_> {}

impl<U: UringProxy> SingleOp<U> for Shutdown<'_> {
    type Output = Result<(), Errno>;

    fn result(self, cqe: CompResult, _: &U) -> Self::Output {
        expect_positive(&cqe).map(drop)
    }
}
