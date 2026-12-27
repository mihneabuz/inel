//! In-process emulation of the kernel side of io_uring.
//!
//! Miri can't run io_uring (or `mmap` a ring), so under miri (or with
//! `--cfg inel_fake`) the syscalls used by [`super::IoUring`] are served by
//! this module instead. Everything above the syscalls runs unchanged: the
//! ring memory is laid out like the kernel's and shared with the user side the
//! same way, with the same atomic protocol on the head/tail indices.
//!
//! Requests are executed asynchronously by a dedicated kernel thread, so miri
//! sees the "kernel" accessing user memory concurrently with the program and
//! reports use-after-free, aliasing violations and data races on buffers that
//! are still owned by in-flight operations.
//!
//! The emulation is deliberately adversarial where the kernel is allowed to be:
//! - requests are picked from the queue in random order, and every request
//!   (including NOPs) completes asynchronously;
//! - user memory is accessed as late as possible (buffers when the op runs,
//!   not at submission), except for what a real kernel copies while preparing
//!   the request: that must be read during submission, exactly like the
//!   kernel, since the user side may free it as soon as `io_uring_enter`
//!   returns (e.g. the managed layer's `Scratch` memory). This covers the
//!   openat path, the timeout timespec, the readv/writev iovec array and the
//!   bind/connect address;
//! - consumed SQE slots are filled with garbage, so `prep_*` functions that
//!   rely on stale fields fail with `-EINVAL`;
//! - cancellation may return `-EALREADY` and let the request run to
//!   completion anyway;
//! - zero-copy sends post their notification as a separate request, which
//!   reads the buffer once more when it runs, so releasing the buffer before
//!   the notification is reported as a race.
//!
//! Randomness comes from `INEL_FAKE_SEED`. Miri hides the host environment,
//! so forward it:
//!
//! ```sh
//! INEL_FAKE_SEED=2 MIRIFLAGS="-Zmiri-env-forward=INEL_FAKE_SEED -Zmiri-seed=2" \
//!     cargo +nightly miri test -p uring
//! ```
//!
//! I/O on stream fds (offset `-1`) is gated on readiness through epoll, like
//! the kernel's internal poll arming, so blocked requests don't hold up the
//! kernel thread and can be cancelled. Positioned I/O (any other offset) runs
//! directly. Under miri, regular files must therefore use explicit offsets
//! (miri can't poll them), and non-seekable fds must use offset `-1` (miri
//! can't `pread` them). Socket requests also run non-blocking after readiness,
//! since miri reports a host socket that was ever readable as readable for
//! good (they spin until it really is).

// The kernel state lock is deliberately held across whole sections.
#![allow(clippy::significant_drop_tightening)]

use core::{
    alloc::Layout,
    ffi::{CStr, c_void},
    mem::{self, MaybeUninit},
    ptr::{self, NonNull},
    slice,
    sync::atomic::{AtomicU16, AtomicU32, AtomicU64, Ordering},
    time::Duration,
};
use std::{
    alloc,
    collections::{BTreeMap, BTreeSet, VecDeque},
    env,
    ffi::CString,
    sync::{Arc, Condvar, Mutex, MutexGuard, PoisonError},
    thread::{self, JoinHandle},
    time::Instant,
};

use rustix::{
    buffer::spare_capacity,
    event::{self, EventfdFlags, Timespec as EventTimespec, epoll},
    fd::{AsFd, AsRawFd, BorrowedFd, FromRawFd, IntoRawFd, OwnedFd, RawFd},
    fs::{self, Mode, OFlags},
    io::{self, Errno},
    io_uring::*,
    net::{self, AddressFamily, Protocol, SocketAddrAny, SocketFlags, SocketType},
};

use super::{FILE_INDEX_ALLOC, IORING_CQE_F_BUF_MORE, IOU_PBUF_RING_INC, TIMEOUT_MULTISHOT};

// Ring layout. Both rings share one allocation (IORING_FEAT_SINGLE_MMAP).
const SQ_HEAD: u32 = 0;
const SQ_TAIL: u32 = 4;
const SQ_MASK: u32 = 8;
const SQ_ENTRIES: u32 = 12;
const SQ_FLAGS: u32 = 16;
const SQ_DROPPED: u32 = 20;
const CQ_HEAD: u32 = 64;
const CQ_TAIL: u32 = 68;
const CQ_MASK: u32 = 72;
const CQ_ENTRIES: u32 = 76;
const CQ_OVERFLOW: u32 = 80;
const CQ_FLAGS: u32 = 84;
const CQ_CQES: u32 = 128;

const MAX_ENTRIES: u32 = 32768;
const POISON: u8 = 0xA5;
/// `IORING_MAX_FIXED_FILES`
const MAX_FIXED_FILES: u32 = 1 << 20;
/// `IORING_MAX_REG_BUFFERS`
const MAX_FIXED_BUFFERS: u32 = 1 << 14;
/// The kernel's limit on the size of one fixed buffer (`SZ_1G`).
const MAX_FIXED_BUFFER_LEN: usize = 1 << 30;
/// The most iovecs a vectored read or write takes.
const UIO_MAXIOV: u32 = 1024;
const WAKE_TOKEN: u64 = u64::MAX;

/// `IORING_NOP_INJECT_RESULT`
const NOP_INJECT_RESULT: u32 = 1 << 0;

const SUPPORTED_SETUP: IoringSetupFlags = IoringSetupFlags::NO_SQARRAY
    .union(IoringSetupFlags::CQSIZE)
    .union(IoringSetupFlags::SINGLE_ISSUER)
    .union(IoringSetupFlags::DEFER_TASKRUN)
    .union(IoringSetupFlags::COOP_TASKRUN)
    .union(IoringSetupFlags::TASKRUN_FLAG)
    .union(IoringSetupFlags::SUBMIT_ALL)
    .union(IoringSetupFlags::CLAMP)
    // sharing the async backend only matters for performance
    .union(IoringSetupFlags::ATTACH_WQ);

const SUPPORTED_SQE_FLAGS: IoringSqeFlags = IoringSqeFlags::ASYNC
    .union(IoringSqeFlags::FIXED_FILE)
    .union(IoringSqeFlags::CQE_SKIP_SUCCESS)
    .union(IoringSqeFlags::BUFFER_SELECT);

const SUPPORTED_SEND_FLAGS: u32 = RecvFlags::WAITALL.bits() | SendFlags::NOSIGNAL.bits();

/// `SOCK_TYPE_MASK`: the socket type passed to `socket` may also carry flags.
const SOCK_TYPE_MASK: u32 = 0xf;
const SUPPORTED_SOCKET_FLAGS: SocketFlags = SocketFlags::CLOEXEC.union(SocketFlags::NONBLOCK);

const SUPPORTED_TIMEOUT: IoringTimeoutFlags =
    TIMEOUT_MULTISHOT.union(IoringTimeoutFlags::ETIME_SUCCESS);

/// Handle to a fake ring. Dropping it shuts the kernel down: pending requests
/// are discarded and a running one is waited for.
pub struct RingFd {
    kernel: Arc<Kernel>,
    thread: Option<JoinHandle<()>>,
}

impl AsFd for RingFd {
    fn as_fd(&self) -> BorrowedFd<'_> {
        // a stand-in fd, so the ring has an identity like a real one
        self.kernel.epoll.as_fd()
    }
}

impl Drop for RingFd {
    fn drop(&mut self) {
        self.kernel.shutdown();
        if let Some(thread) = self.thread.take()
            && let Err(panic) = thread.join()
            && !thread::panicking()
        {
            std::panic::resume_unwind(panic);
        }
    }
}

pub struct Mapping {
    addr: NonNull<u8>,
    _kernel: Arc<Kernel>,
}

impl Mapping {
    #[inline]
    pub const fn addr(&self) -> NonNull<u8> {
        self.addr
    }
}

pub struct Backing {
    pub rings: Mapping,
    pub sqes: Mapping,
}

/// # Safety
///
/// Same contract as the real `io_uring_setup`.
pub unsafe fn io_uring_setup(entries: u32, p: &mut io_uring_params) -> Result<RingFd, Errno> {
    if !SUPPORTED_SETUP.contains(p.flags) {
        return Err(Errno::INVAL);
    }

    // `IoUring` never fills the SQ index array
    if !p.flags.contains(IoringSetupFlags::NO_SQARRAY) {
        return Err(Errno::INVAL);
    }

    if p.flags.contains(IoringSetupFlags::DEFER_TASKRUN)
        && !p.flags.contains(IoringSetupFlags::SINGLE_ISSUER)
    {
        return Err(Errno::INVAL);
    }

    let clamp = |entries: u32, max: u32| match entries {
        0 => Err(Errno::INVAL),
        n if n <= max => Ok(n),
        _ if p.flags.contains(IoringSetupFlags::CLAMP) => Ok(max),
        _ => Err(Errno::INVAL),
    };

    let sq_entries = clamp(entries, MAX_ENTRIES)?.next_power_of_two();
    let cq_entries = if p.flags.contains(IoringSetupFlags::CQSIZE) {
        let cq_entries = clamp(p.cq_entries, 2 * MAX_ENTRIES)?.next_power_of_two();
        if cq_entries < sq_entries {
            return Err(Errno::INVAL);
        }
        cq_entries
    } else {
        2 * sq_entries
    };

    p.sq_entries = sq_entries;
    p.cq_entries = cq_entries;
    p.features = IoringFeatureFlags::SINGLE_MMAP
        | IoringFeatureFlags::NODROP
        | IoringFeatureFlags::SUBMIT_STABLE
        | IoringFeatureFlags::RW_CUR_POS
        | IoringFeatureFlags::CQE_SKIP;

    p.sq_off.head = SQ_HEAD;
    p.sq_off.tail = SQ_TAIL;
    p.sq_off.ring_mask = SQ_MASK;
    p.sq_off.ring_entries = SQ_ENTRIES;
    p.sq_off.flags = SQ_FLAGS;
    p.sq_off.dropped = SQ_DROPPED;
    p.sq_off.array = 0;

    p.cq_off.head = CQ_HEAD;
    p.cq_off.tail = CQ_TAIL;
    p.cq_off.ring_mask = CQ_MASK;
    p.cq_off.ring_entries = CQ_ENTRIES;
    p.cq_off.overflow = CQ_OVERFLOW;
    p.cq_off.flags = CQ_FLAGS;
    p.cq_off.cqes = CQ_CQES;

    let kernel = Arc::new(Kernel::new(sq_entries, cq_entries, p.flags)?);

    let thread = {
        let kernel = kernel.clone();
        thread::Builder::new()
            .name("fake-uring-kernel".into())
            .spawn(move || kernel.run())
            .expect("fake io_uring: failed to spawn the kernel thread")
    };

    Ok(RingFd {
        kernel,
        thread: Some(thread),
    })
}

/// # Safety
///
/// Same contract as the real `mmap` of the rings.
pub unsafe fn io_uring_map_rings(fd: &RingFd, p: &io_uring_params) -> Result<Backing, Errno> {
    let sq_ring_size = p.sq_off.array as usize + p.sq_entries as usize * mem::size_of::<u32>();
    let cq_ring_size =
        p.cq_off.cqes as usize + p.cq_entries as usize * mem::size_of::<io_uring_cqe>();
    let sqes_size = p.sq_entries as usize * mem::size_of::<io_uring_sqe>();

    Ok(Backing {
        rings: map(fd, IORING_OFF_SQ_RING, sq_ring_size.max(cq_ring_size))?,
        sqes: map(fd, IORING_OFF_SQES, sqes_size)?,
    })
}

fn map(fd: &RingFd, offset: u64, len: usize) -> Result<Mapping, Errno> {
    let kernel = &fd.kernel;
    let region = match offset {
        IORING_OFF_SQ_RING | IORING_OFF_CQ_RING => &kernel.rings,
        IORING_OFF_SQES => &kernel.sqes,
        _ => return Err(Errno::INVAL),
    };

    if len == 0 || len > region.layout.size() {
        return Err(Errno::INVAL);
    }

    Ok(Mapping {
        addr: region.ptr,
        _kernel: kernel.clone(),
    })
}

/// # Safety
///
/// Same contract as the real `io_uring_enter`.
pub unsafe fn io_uring_enter(
    fd: &RingFd,
    to_submit: u32,
    min_complete: u32,
    flags: IoringEnterFlags,
) -> Result<u32, Errno> {
    // without SQPOLL, SQ_WAKEUP is ignored by the kernel
    if !(IoringEnterFlags::GETEVENTS | IoringEnterFlags::SQ_WAKEUP).contains(flags) {
        return Err(Errno::INVAL);
    }

    let kernel = &fd.kernel;
    let mut state = kernel.lock();

    let submitted = kernel.submit(&mut state, to_submit);

    if flags.contains(IoringEnterFlags::GETEVENTS) {
        loop {
            kernel.flush(&mut state);

            if kernel.cq_ready() >= min_complete {
                break;
            }

            // The real kernel would block forever here; panicking is friendlier.
            // (If requests are in flight but can never complete, miri reports a
            // deadlock instead.)
            assert!(
                !state.requests.is_empty(),
                "fake io_uring: waiting for {min_complete} completions with no requests in \
                 flight, io_uring_enter would block forever"
            );

            state = kernel
                .completions
                .wait(state)
                .unwrap_or_else(PoisonError::into_inner);
        }
    }

    Ok(submitted)
}

/// # Safety
///
/// Same contract as the real `io_uring_register`.
pub unsafe fn io_uring_register(
    fd: &RingFd,
    opcode: IoringRegisterOp,
    arg: *const c_void,
    nr_args: u32,
) -> Result<u32, Errno> {
    let kernel = &fd.kernel;
    match opcode {
        IoringRegisterOp::RegisterBuffers2 => {
            if nr_args as usize != mem::size_of::<io_uring_rsrc_register>() {
                return Err(Errno::INVAL);
            }
            if arg.is_null() {
                return Err(Errno::FAULT);
            }
            // SAFETY: the caller passes a valid `io_uring_rsrc_register`
            let reg = unsafe { arg.cast::<io_uring_rsrc_register>().read() };
            kernel.register_buffers(&reg).map(|()| 0)
        }
        IoringRegisterOp::RegisterBuffersUpdate => {
            if nr_args as usize != mem::size_of::<io_uring_rsrc_update2>() {
                return Err(Errno::INVAL);
            }
            if arg.is_null() {
                return Err(Errno::FAULT);
            }
            // SAFETY: the caller passes a valid `io_uring_rsrc_update2`
            let up = unsafe { arg.cast::<io_uring_rsrc_update2>().read() };
            // SAFETY: the caller passes `up.nr` valid iovecs in `up.data`
            unsafe { kernel.update_buffers(&up) }
        }
        IoringRegisterOp::UnregisterBuffers => {
            if !arg.is_null() || nr_args != 0 {
                return Err(Errno::INVAL);
            }
            kernel.unregister_buffers().map(|()| 0)
        }
        IoringRegisterOp::RegisterFiles2 => {
            if nr_args as usize != mem::size_of::<io_uring_rsrc_register>() {
                return Err(Errno::INVAL);
            }
            if arg.is_null() {
                return Err(Errno::FAULT);
            }
            // SAFETY: the caller passes a valid `io_uring_rsrc_register`
            let reg = unsafe { arg.cast::<io_uring_rsrc_register>().read() };
            kernel.register_files(&reg).map(|()| 0)
        }
        IoringRegisterOp::RegisterFileAllocRange => {
            if nr_args != 0 {
                return Err(Errno::INVAL);
            }
            if arg.is_null() {
                return Err(Errno::FAULT);
            }
            // SAFETY: the caller passes a valid `io_uring_file_index_range`:
            // `{ off: u32, len: u32, resv: u64 }`
            let (off, len, resv) = unsafe {
                let range = arg.cast::<u32>();
                (
                    range.read(),
                    range.add(1).read(),
                    range.add(2).cast::<u64>().read(),
                )
            };
            if resv != 0 {
                return Err(Errno::INVAL);
            }
            kernel.register_file_alloc_range(off, len).map(|()| 0)
        }
        IoringRegisterOp::UnregisterFiles => {
            if !arg.is_null() || nr_args != 0 {
                return Err(Errno::INVAL);
            }
            kernel.unregister_files().map(|()| 0)
        }
        IoringRegisterOp::RegisterPbufRing | IoringRegisterOp::UnregisterPbufRing => {
            if nr_args != 1 {
                return Err(Errno::INVAL);
            }
            if arg.is_null() {
                return Err(Errno::FAULT);
            }
            // SAFETY: the caller passes a valid `io_uring_buf_reg`
            let reg = unsafe { arg.cast::<io_uring_buf_reg>().read() };
            if opcode == IoringRegisterOp::RegisterPbufRing {
                kernel.register_buf_ring(&reg).map(|()| 0)
            } else {
                kernel.unregister_buf_ring(&reg).map(|()| 0)
            }
        }
        // TODO: non-sparse tables and file updates
        _ => Err(Errno::INVAL),
    }
}

fn seed() -> u64 {
    static RINGS: AtomicU64 = AtomicU64::new(0);
    let base = env::var("INEL_FAKE_SEED")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(0x5EED);
    let ring = RINGS.fetch_add(1, Ordering::Relaxed);
    base ^ ring.wrapping_mul(0x9E37_79B9_7F4A_7C15)
}

/// Zero-initialized (or poisoned) memory shared with the user side.
struct Region {
    ptr: NonNull<u8>,
    layout: Layout,
}

// SAFETY: shared with the user side, which accesses it only through atomics or
// under the ring protocol
unsafe impl Send for Region {}
unsafe impl Sync for Region {}

impl Region {
    fn new(len: usize, fill: u8) -> Self {
        let layout = Layout::from_size_align(len, 64).expect("fake io_uring: bad region size");
        // SAFETY: `len` is non-zero
        let ptr = unsafe { alloc::alloc(layout) };
        let Some(ptr) = NonNull::new(ptr) else {
            alloc::handle_alloc_error(layout);
        };
        // SAFETY: freshly allocated `len` bytes
        unsafe { ptr.write_bytes(fill, len) };
        Self { ptr, layout }
    }

    const fn at<T>(&self, offset: u32) -> *mut T {
        // SAFETY: offsets are within the region by construction
        unsafe { self.ptr.add(offset as usize).cast().as_ptr() }
    }
}

impl Drop for Region {
    fn drop(&mut self) {
        // SAFETY: allocated in `new` with the same layout
        unsafe { alloc::dealloc(self.ptr.as_ptr(), self.layout) };
    }
}

/// A user pointer taken from an SQE. Carries the provenance of the user's
/// pointer, so miri checks the kernel's accesses like any other.
#[derive(Clone, Copy)]
struct UserPtr(*mut u8);

// SAFETY: the kernel accesses user memory from any thread
unsafe impl Send for UserPtr {}

#[derive(Clone, Copy)]
struct RawCqe {
    user_data: u64,
    res: i32,
    flags: IoringCqeFlags,
}

#[derive(Clone)]
enum Op {
    Nop {
        res: i32,
    },
    Timeout {
        interval: Duration,
        multishot: bool,
        /// Multishot only, 0 = infinite.
        shots_left: u64,
        /// Completes successfully once this many CQEs were posted in total.
        target: Option<u64>,
    },
    Openat {
        dfd: RawFd,
        path: CString,
        flags: OFlags,
        mode: Mode,
        /// 0 for a regular fd, otherwise the direct descriptor slot plus one,
        /// or `FILE_INDEX_ALLOC`.
        file_index: u32,
    },
    Close {
        fd: RawFd,
        /// The direct descriptor slot plus one, 0 to close `fd` instead.
        file_index: u32,
    },
    Read {
        fd: Resolved,
        buf: UserPtr,
        len: u32,
        off: u64,
        /// Buffer group to pick the buffer from when the read runs.
        select: Option<u16>,
        /// Keeps reading (into a new buffer each time) until EOF or an error.
        multishot: bool,
    },
    Write {
        fd: Resolved,
        buf: UserPtr,
        len: u32,
        off: u64,
    },
    /// The iovec array is copied at submission, the buffers it points to are
    /// only accessed when the request runs.
    Readv {
        fd: Resolved,
        iovs: Vec<(UserPtr, u32)>,
        off: u64,
    },
    Writev {
        fd: Resolved,
        iovs: Vec<(UserPtr, u32)>,
        off: u64,
    },
    /// Only `MSG_WAITALL` and `MSG_NOSIGNAL`, but a short send isn't retried.
    /// Also accepts unix sockets (the kernel doesn't), since miri can't open
    /// TCP ones.
    SendZc {
        fd: Resolved,
        buf: UserPtr,
        len: u32,
    },
    /// The notification of a zero-copy send, which can't be cancelled.
    Notif {
        buf: UserPtr,
        len: u32,
    },
    Socket {
        domain: AddressFamily,
        ty: SocketType,
        flags: SocketFlags,
        protocol: Option<Protocol>,
        /// Like [`Op::Openat`].
        file_index: u32,
    },
    /// The address is copied at submission.
    Bind {
        fd: Resolved,
        addr: SocketAddrAny,
    },
    Listen {
        fd: Resolved,
        backlog: i32,
    },
    /// The address is copied at submission. Blocks the kernel thread instead
    /// of waiting for the connection to be established, which is fine for
    /// loopback.
    Connect {
        fd: Resolved,
        addr: SocketAddrAny,
    },
    /// Doesn't return the peer address.
    Accept {
        fd: Resolved,
        flags: SocketFlags,
        /// Like [`Op::Openat`].
        file_index: u32,
        /// Keeps accepting until an error.
        multishot: bool,
    },
    /// Only `MSG_WAITALL` and `MSG_NOSIGNAL`, but a short send isn't retried.
    Send {
        fd: Resolved,
        buf: UserPtr,
        len: u32,
        flags: u32,
        /// The destination, copied at submission.
        addr: Option<SocketAddrAny>,
    },
    /// No flags supported yet.
    Recv {
        fd: Resolved,
        buf: UserPtr,
        len: u32,
        /// Like [`Op::Read`].
        select: Option<u16>,
        /// Keeps receiving (into a new buffer each time) until EOF or an error.
        multishot: bool,
        /// Receives into several buffers of the group (`IORING_RECVSEND_BUNDLE`):
        /// after `buf`, the ones in `more`, picked with it.
        bundle: bool,
        more: Vec<(UserPtr, u32)>,
    },
    Shutdown {
        fd: Resolved,
        how: net::Shutdown,
    },
}

/// The file a request works on. Direct descriptors are looked up when the
/// request is submitted, as the kernel does when issuing it (SQEs are issued
/// in order), and the request holds the file, so closing the slot afterwards
/// doesn't pull it from under the request.
#[derive(Clone)]
enum Resolved {
    Fd(RawFd),
    Fixed(Arc<OwnedFd>),
}

impl Resolved {
    fn as_fd(&self) -> Result<BorrowedFd<'_>, Errno> {
        match self {
            Self::Fd(fd) => borrow_fd(*fd),
            Self::Fixed(file) => Ok(file.as_fd()),
        }
    }
}

/// A registered fixed buffer, which `*_FIXED` ops address by slot.
struct FixedBuffer {
    base: UserPtr,
    len: usize,
}

/// The registered direct descriptor table.
struct FileTable {
    slots: Vec<Option<Arc<OwnedFd>>>,
    /// `FILE_INDEX_ALLOC` picks a free slot in this range.
    alloc: (u32, u32),
}

impl Op {
    /// Checks the kernel does when the request is issued, before it waits for
    /// readiness or touches user memory: the fd must be open in the right
    /// direction, and a buffer-select read needs a buffer in its group. Like
    /// the kernel, the buffer is only peeked here; it is picked again when the
    /// read actually runs.
    fn issue(&self, state: &State) -> Result<(), Errno> {
        let (fd, read) = match self {
            Self::Read { fd, .. } | Self::Readv { fd, .. } | Self::Recv { fd, .. } => (fd, true),
            Self::Write { fd, .. }
            | Self::Writev { fd, .. }
            | Self::SendZc { fd, .. }
            | Self::Send { fd, .. } => (fd, false),
            _ => return Ok(()),
        };

        let mode = fs::fcntl_getfl(fd.as_fd()?)? & OFlags::RWMODE;
        let denied = if read { OFlags::WRONLY } else { OFlags::RDONLY };
        if mode == denied {
            return Err(Errno::BADF);
        }

        // a multishot read can only wait on files that can be polled. Decided
        // by file type, since miri can't epoll regular files. Receives only
        // work on sockets (which miri can't `fstat`) anyway.
        if matches!(
            self,
            Self::Read {
                multishot: true,
                ..
            }
        ) {
            let file_type = fs::FileType::from_raw_mode(fs::fstat(fd.as_fd()?)?.st_mode);
            if matches!(
                file_type,
                fs::FileType::RegularFile | fs::FileType::Directory
            ) {
                return Err(Errno::BADFD);
            }
        }

        if let Self::Read {
            select: Some(bgid), ..
        }
        | Self::Recv {
            select: Some(bgid), ..
        } = *self
            && state.buf_rings.get(&bgid).and_then(BufRing::peek).is_none()
        {
            return Err(Errno::NOBUFS);
        }

        Ok(())
    }

    /// Whether the kernel can poll the file, which decides when a picked
    /// buffer is committed, like `io_file_can_poll`: a pollable read commits
    /// what it read once it completes (and puts the buffer back if it fails),
    /// any other one commits the whole picked buffer as it picks it. Decided by
    /// file type, like the multishot check; receives are on sockets anyway
    /// (which miri can't `fstat`).
    fn can_poll(&self) -> bool {
        let Self::Read { fd, .. } = self else {
            return true;
        };
        let stat = fd.as_fd().and_then(fs::fstat);
        !stat.is_ok_and(|stat| {
            matches!(
                fs::FileType::from_raw_mode(stat.st_mode),
                fs::FileType::RegularFile | fs::FileType::Directory
            )
        })
    }

    /// The length of the buffer a read picked.
    const fn picked_len(&self) -> u32 {
        match self {
            Self::Read { len, .. } | Self::Recv { len, .. } => *len,
            _ => 0,
        }
    }

    /// Stream I/O must wait for readiness instead of blocking the kernel
    /// thread.
    fn readiness(&self) -> Option<(&Resolved, epoll::EventFlags)> {
        match self {
            Self::Read { fd, off, .. } | Self::Readv { fd, off, .. } if *off == u64::MAX => {
                Some((fd, epoll::EventFlags::IN))
            }
            Self::Write { fd, off, .. } | Self::Writev { fd, off, .. } if *off == u64::MAX => {
                Some((fd, epoll::EventFlags::OUT))
            }
            Self::SendZc { fd, .. } | Self::Send { fd, .. } => Some((fd, epoll::EventFlags::OUT)),
            Self::Recv { fd, .. } | Self::Accept { fd, .. } => Some((fd, epoll::EventFlags::IN)),
            _ => None,
        }
    }

    /// For requests that create a file, where it goes: 0 for a regular fd,
    /// otherwise the direct descriptor slot plus one, or `FILE_INDEX_ALLOC`.
    const fn file_index(&self) -> Option<u32> {
        match *self {
            Self::Openat { file_index, .. }
            | Self::Socket { file_index, .. }
            | Self::Accept { file_index, .. } => Some(file_index),
            _ => None,
        }
    }

    /// How many of the picked buffers a result of `res` consumed: one, or
    /// for a bundle every buffer it filled, and none (or reported) when it
    /// received nothing, like the kernel.
    fn used_bufs(&self, selected: Option<(u16, u16)>, res: i32) -> (Option<(u16, u16)>, u16) {
        let Self::Recv {
            bundle: true,
            len,
            more,
            ..
        } = self
        else {
            return (selected, 1);
        };
        let Ok(mut left) = u32::try_from(res) else {
            return (None, 0);
        };
        let mut count = 0;
        for buf_len in std::iter::once(*len).chain(more.iter().map(|&(_, len)| len)) {
            if left == 0 {
                break;
            }
            left -= left.min(buf_len);
            count += 1;
        }
        (selected.filter(|_| count > 0), count)
    }

    const fn is_multishot(&self) -> bool {
        matches!(
            self,
            Self::Read {
                multishot: true,
                ..
            } | Self::Recv {
                multishot: true,
                ..
            } | Self::Accept {
                multishot: true,
                ..
            }
        )
    }
}

/// A provided buffer ring registered by the user. The user publishes buffers
/// by writing entries and then the tail (release); the head is the kernel's.
struct BufRing {
    base: UserPtr,
    mask: u16,
    head: u16,
    /// Registered with `IOU_PBUF_RING_INC`: a buffer is consumed a bit at a
    /// time, the rest staying at the head (its entry updated in place).
    incremental: bool,
}

struct PickedBuf {
    addr: UserPtr,
    len: u32,
    bid: u16,
}

impl BufRing {
    /// The entry `n` places after the head.
    const fn entry(&self, n: u16) -> *mut io_uring_buf {
        // SAFETY: masked, so within the registered ring
        unsafe {
            self.base
                .0
                .cast::<io_uring_buf>()
                .add((self.head.wrapping_add(n) & self.mask) as usize)
        }
    }

    /// Consumes `res` bytes of an incremental ring from the head, like the
    /// kernel's `io_kbuf_inc_commit`: the buffers they fill are done, and a
    /// partly filled one stays at the head, with its entry moved past the
    /// bytes. Returns whether one did (`IORING_CQE_F_BUF_MORE`), which a read
    /// of 0 bytes also leaves.
    fn commit_incremental(&mut self, mut res: u32) -> bool {
        loop {
            let entry = self.entry(0);
            // SAFETY: the user keeps the ring valid while it's registered, and
            // doesn't touch an entry until the kernel moved past it
            let used = unsafe {
                let len = (&raw const (*entry).len).read();
                let used = res.min(len);
                if used < len || used == 0 {
                    let addr = &raw mut (*entry).addr.ptr;
                    addr.write(addr.read().byte_add(used as usize));
                    (&raw mut (*entry).len).write(len - used);
                    return true;
                }
                (&raw mut (*entry).len).write(0);
                used
            };
            self.head = self.head.wrapping_add(1);
            res -= used;
            if res == 0 {
                return false;
            }
        }
    }

    /// The buffer at the head, without consuming it.
    fn peek(&self) -> Option<PickedBuf> {
        self.peek_nth(0)
    }

    /// The `n`th buffer from the head, without consuming it.
    fn peek_nth(&self, n: u16) -> Option<PickedBuf> {
        let base = self.base.0;
        // SAFETY: the user keeps the ring memory valid while it's registered.
        // The tail overlaps `resv` of the first entry and is only accessed
        // atomically; the entry fields are read individually so it's never
        // read non-atomically.
        unsafe {
            let tail_offset = mem::offset_of!(buf_ring_tail_struct, tail);
            let tail = AtomicU16::from_ptr(base.add(tail_offset).cast()).load(Ordering::Acquire);
            if tail.wrapping_sub(self.head) <= n {
                return None;
            }
            let entry = self.entry(n);
            Some(PickedBuf {
                addr: UserPtr((&raw const (*entry).addr.ptr).read().cast()),
                len: (&raw const (*entry).len).read(),
                bid: (&raw const (*entry).bid).read(),
            })
        }
    }
}

enum Status {
    /// In the ready queue, waiting to be executed.
    Queued,
    /// The kernel thread is executing it.
    Running,
    /// Waiting for its fd to become ready. Holds the dup registered in epoll.
    Parked(OwnedFd),
    /// Waiting for a deadline.
    Timer(Instant),
}

struct Request {
    user_data: u64,
    skip_success: bool,
    op: Op,
    status: Status,
    /// Readiness was signaled, the next execution should not block.
    ready: bool,
    /// Cancellation returned `-EALREADY`; the request completes normally if it
    /// can make progress, or with `-ECANCELED` if it would have to wait.
    cancel_requested: bool,
    /// A multishot request that already posted: like the kernel, it waits for
    /// readiness before checking for a buffer again.
    rearmed: bool,
}

struct State {
    next_id: u64,
    requests: BTreeMap<u64, Request>,
    ready: Vec<u64>,
    timers: BTreeSet<(Instant, u64)>,
    /// Completions waiting for the task to enter (IORING_SETUP_DEFER_TASKRUN).
    deferred: VecDeque<RawCqe>,
    /// Completions that didn't fit in the CQ (IORING_FEAT_NODROP).
    overflow: VecDeque<RawCqe>,
    /// Total CQEs posted, for timeouts with a completion count.
    posted: u64,
    /// Registered provided buffer rings, by group id.
    buf_rings: BTreeMap<u16, BufRing>,
    files: Option<FileTable>,
    /// The fixed buffer table, by slot, once registered.
    buffers: Option<Vec<Option<FixedBuffer>>>,
    rng: Rng,
    shutdown: bool,
}

impl State {
    /// Consumes the buffers a read of `res` picked from the head of group
    /// `bgid` (`selected` is `(bgid, bid)`, `bid` the first one): `count`
    /// whole buffers, or `res` bytes of an incremental ring. Returns the CQE
    /// flags that tell the user which one it was.
    fn consume_bufs(
        &mut self,
        selected: Option<(u16, u16)>,
        count: u16,
        res: i32,
    ) -> IoringCqeFlags {
        let Some((bgid, bid)) = selected else {
            return IoringCqeFlags::empty();
        };
        let mut flags = IoringCqeFlags::BUFFER
            | IoringCqeFlags::from_bits_retain(u32::from(bid) << IORING_CQE_BUFFER_SHIFT);
        let Some(ring) = self.buf_rings.get_mut(&bgid) else {
            return flags;
        };
        if !ring.incremental {
            ring.head = ring.head.wrapping_add(count);
            return flags;
        }
        // a failed read leaves the buffer where it is, and reports none
        let Ok(res) = u32::try_from(res) else {
            return IoringCqeFlags::empty();
        };
        if ring.commit_incremental(res) {
            flags |= IoringCqeFlags::from_bits_retain(IORING_CQE_F_BUF_MORE);
        }
        flags
    }

    /// The file an SQE names, either a regular fd or (`IOSQE_FIXED_FILE`) a
    /// direct descriptor slot.
    fn resolve(&self, sqe: &io_uring_sqe) -> Result<Resolved, Errno> {
        if !sqe.flags.contains(IoringSqeFlags::FIXED_FILE) {
            return Ok(Resolved::Fd(sqe.fd));
        }
        self.files
            .as_ref()
            .and_then(|table| table.slots.get(sqe.fd as u32 as usize)?.clone())
            .map(Resolved::Fixed)
            .ok_or(Errno::BADF)
    }

    /// The memory a `*_FIXED` op uses: `len` bytes at `addr`, which must lie
    /// inside the buffer registered in slot `index`. Like the kernel, it is
    /// reached through the registration (its pinned pages), not the SQE's
    /// address, so miri also checks the registered memory is still alive.
    fn fixed_buffer(&self, index: u16, addr: *mut u8, len: u32) -> Result<UserPtr, Errno> {
        let buf = self
            .buffers
            .as_ref()
            .and_then(|table| table.get(index as usize)?.as_ref())
            .ok_or(Errno::FAULT)?;
        let start = addr.addr().checked_sub(buf.base.0.addr());
        match start.and_then(|start| start.checked_add(len as usize)) {
            Some(end) if end <= buf.len => Ok(UserPtr(buf.base.0.with_addr(addr.addr()))),
            _ => Err(Errno::FAULT),
        }
    }

    /// Installs `file` as a direct descriptor, in slot `file_index - 1` or, for
    /// `FILE_INDEX_ALLOC`, in a random free slot of the alloc range, which is
    /// returned. Dropping `file` on failure closes it.
    fn install(&mut self, file: OwnedFd, file_index: u32) -> Result<i32, Errno> {
        let table = self.files.as_mut();
        if file_index == FILE_INDEX_ALLOC {
            let table = table.ok_or(Errno::NFILE)?;
            let (start, end) = table.alloc;
            let free = (start..end)
                .filter(|slot| table.slots[*slot as usize].is_none())
                .collect::<Vec<_>>();
            if free.is_empty() {
                return Err(Errno::NFILE);
            }
            let slot = free[self.rng.below(free.len())];
            table.slots[slot as usize] = Some(Arc::new(file));
            Ok(slot as i32)
        } else {
            // an occupied slot is replaced, closing its file
            let entry = table
                .and_then(|table| table.slots.get_mut(file_index as usize - 1))
                .ok_or(Errno::INVAL)?;
            *entry = Some(Arc::new(file));
            Ok(0)
        }
    }

    /// Runs a close request. Direct descriptors are only closed once no
    /// running request holds them anymore.
    fn close(&mut self, fd: RawFd, file_index: u32) -> Result<i32, Errno> {
        if file_index == 0 {
            borrow_fd(fd)?;
            // SAFETY: the user asked for it to be closed
            unsafe { io::close(fd) };
            return Ok(0);
        }

        let slot = self
            .files
            .as_mut()
            .and_then(|table| table.slots.get_mut(file_index as usize - 1))
            .ok_or(Errno::NXIO)?;
        slot.take().map(|_| 0).ok_or(Errno::BADF)
    }
}

struct Kernel {
    rings: Region,
    sqes: Region,

    sq_mask: u32,
    sq_entries: u32,
    cq_mask: u32,
    cq_entries: u32,

    setup: IoringSetupFlags,

    state: Mutex<State>,
    /// Signaled when CQEs are posted.
    completions: Condvar,

    /// Readiness of parked requests; the kernel thread waits on it.
    epoll: OwnedFd,
    /// Eventfd registered in `epoll`, used to wake the kernel thread.
    wake: OwnedFd,
}

impl Kernel {
    fn new(sq_entries: u32, cq_entries: u32, setup: IoringSetupFlags) -> Result<Self, Errno> {
        let sq_size = sq_entries as usize * mem::size_of::<u32>();
        let cq_size = CQ_CQES as usize + cq_entries as usize * mem::size_of::<io_uring_cqe>();
        let rings = Region::new(sq_size.max(cq_size), 0);
        let sqes = Region::new(sq_entries as usize * mem::size_of::<io_uring_sqe>(), POISON);

        // SAFETY: not shared yet
        unsafe {
            rings.at::<u32>(SQ_MASK).write(sq_entries - 1);
            rings.at::<u32>(SQ_ENTRIES).write(sq_entries);
            rings.at::<u32>(CQ_MASK).write(cq_entries - 1);
            rings.at::<u32>(CQ_ENTRIES).write(cq_entries);
        }

        let epoll = epoll::create(epoll::CreateFlags::CLOEXEC)?;
        let wake = event::eventfd(0, EventfdFlags::CLOEXEC | EventfdFlags::NONBLOCK)?;
        epoll::add(
            &epoll,
            &wake,
            epoll::EventData::new_u64(WAKE_TOKEN),
            epoll::EventFlags::IN,
        )?;

        Ok(Self {
            rings,
            sqes,
            sq_mask: sq_entries - 1,
            sq_entries,
            cq_mask: cq_entries - 1,
            cq_entries,
            setup,
            state: Mutex::new(State {
                next_id: 0,
                requests: BTreeMap::new(),
                ready: Vec::new(),
                timers: BTreeSet::new(),
                deferred: VecDeque::new(),
                overflow: VecDeque::new(),
                posted: 0,
                buf_rings: BTreeMap::new(),
                files: None,
                buffers: None,
                rng: Rng::new(seed()),
                shutdown: false,
            }),
            completions: Condvar::new(),
            epoll,
            wake,
        })
    }

    fn lock(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    const fn atomic(&self, offset: u32) -> &AtomicU32 {
        // SAFETY: the ring indices are only ever accessed atomically
        unsafe { AtomicU32::from_ptr(self.rings.at(offset)) }
    }

    fn cq_ready(&self) -> u32 {
        // the kernel is the only writer of the CQ tail
        let tail = self.atomic(CQ_TAIL).load(Ordering::Relaxed);
        let head = self.atomic(CQ_HEAD).load(Ordering::Acquire);
        tail.wrapping_sub(head)
    }

    fn kick(&self) {
        let _ = io::write(&self.wake, &1u64.to_ne_bytes());
    }

    fn shutdown(&self) {
        let mut state = self.lock();
        state.shutdown = true;
        for (_, req) in mem::take(&mut state.requests) {
            if let Status::Parked(dup) = req.status {
                let _ = epoll::delete(&self.epoll, &dup);
            }
        }
        state.ready.clear();
        state.timers.clear();
        drop(state);

        self.kick();
    }

    // ---- provided buffer rings ------------------------------------------

    fn register_buf_ring(&self, reg: &io_uring_buf_reg) -> Result<(), Errno> {
        // mmap'ed rings (IOU_PBUF_RING_MMAP) aren't supported yet
        if reg.flags & !IOU_PBUF_RING_INC != 0 || reg.resv != [0; 3] {
            return Err(Errno::INVAL);
        }
        if !reg.ring_entries.is_power_of_two() || reg.ring_entries > 1 << 15 {
            return Err(Errno::INVAL);
        }
        let base = reg.ring_addr.ptr.cast::<u8>();
        if base.is_null() {
            return Err(Errno::FAULT);
        }
        if base.addr() % rustix::param::page_size() != 0 {
            return Err(Errno::INVAL);
        }

        let mut state = self.lock();
        if state.buf_rings.contains_key(&reg.bgid) {
            return Err(Errno::EXIST);
        }
        state.buf_rings.insert(
            reg.bgid,
            BufRing {
                base: UserPtr(base),
                mask: (reg.ring_entries - 1) as u16,
                head: 0,
                incremental: reg.flags & IOU_PBUF_RING_INC != 0,
            },
        );
        Ok(())
    }

    fn unregister_buf_ring(&self, reg: &io_uring_buf_reg) -> Result<(), Errno> {
        let mut state = self.lock();
        state
            .buf_rings
            .remove(&reg.bgid)
            .map(drop)
            .ok_or(Errno::NOENT)
    }

    // ---- direct descriptors ----------------------------------------------

    fn register_files(&self, reg: &io_uring_rsrc_register) -> Result<(), Errno> {
        // only sparse tables are supported yet
        if reg.flags != IoringRsrcFlags::REGISTER_SPARSE
            || !reg.data.ptr.is_null()
            || !reg.tags.ptr.is_null()
            || reg.resv2 != 0
        {
            return Err(Errno::INVAL);
        }
        if reg.nr == 0 {
            return Err(Errno::INVAL);
        }
        if reg.nr > MAX_FIXED_FILES {
            return Err(Errno::MFILE);
        }

        let mut state = self.lock();
        if state.files.is_some() {
            return Err(Errno::BUSY);
        }
        state.files = Some(FileTable {
            slots: vec![None; reg.nr as usize],
            alloc: (0, reg.nr),
        });
        Ok(())
    }

    fn register_file_alloc_range(&self, off: u32, len: u32) -> Result<(), Errno> {
        let mut state = self.lock();
        let table = state.files.as_mut().ok_or(Errno::NXIO)?;
        match off.checked_add(len) {
            Some(end) if end as usize <= table.slots.len() => {
                table.alloc = (off, end);
                Ok(())
            }
            _ => Err(Errno::INVAL),
        }
    }

    fn unregister_files(&self) -> Result<(), Errno> {
        // running requests keep their files until they are done
        self.lock().files.take().map(drop).ok_or(Errno::NXIO)
    }

    // ---- fixed buffers ---------------------------------------------------

    fn register_buffers(&self, reg: &io_uring_rsrc_register) -> Result<(), Errno> {
        // only sparse tables are supported yet
        if reg.flags != IoringRsrcFlags::REGISTER_SPARSE
            || !reg.data.ptr.is_null()
            || !reg.tags.ptr.is_null()
            || reg.resv2 != 0
        {
            return Err(Errno::INVAL);
        }
        if reg.nr == 0 || reg.nr > MAX_FIXED_BUFFERS {
            return Err(Errno::INVAL);
        }

        let mut state = self.lock();
        if state.buffers.is_some() {
            return Err(Errno::BUSY);
        }
        state.buffers = Some((0..reg.nr).map(|_| None).collect());
        Ok(())
    }

    /// Replaces the slots starting at `up.offset` with `up.nr` iovecs, where
    /// an empty iovec (null base, 0 length) clears the slot. Returns how many
    /// slots were updated, or the error if the first one failed.
    ///
    /// # Safety
    /// `up.data` must point to `up.nr` iovecs.
    unsafe fn update_buffers(&self, up: &io_uring_rsrc_update2) -> Result<u32, Errno> {
        // tags aren't supported yet
        if up.resv != 0 || up.resv2 != 0 || !up.tags.ptr.is_null() {
            return Err(Errno::INVAL);
        }

        let mut state = self.lock();
        let table = state.buffers.as_mut().ok_or(Errno::NXIO)?;
        match up.offset.checked_add(up.nr) {
            Some(end) if end as usize <= table.len() => {}
            _ => return Err(Errno::INVAL),
        }

        let iovecs = up.data.ptr.cast::<iovec>();
        for i in 0..up.nr {
            // SAFETY: guaranteed by the caller
            let iov = unsafe { iovecs.add(i as usize).read() };
            let entry = if iov.iov_base.is_null() {
                if iov.iov_len != 0 {
                    return if i == 0 { Err(Errno::FAULT) } else { Ok(i) };
                }
                None
            } else {
                if iov.iov_len > MAX_FIXED_BUFFER_LEN {
                    return if i == 0 { Err(Errno::FAULT) } else { Ok(i) };
                }
                Some(FixedBuffer {
                    base: UserPtr(iov.iov_base.cast()),
                    len: iov.iov_len,
                })
            };
            table[(up.offset + i) as usize] = entry;
        }
        Ok(up.nr)
    }

    fn unregister_buffers(&self) -> Result<(), Errno> {
        self.lock().buffers.take().map(drop).ok_or(Errno::NXIO)
    }

    // ---- submission ------------------------------------------------------

    fn submit(&self, state: &mut State, to_submit: u32) -> u32 {
        // the kernel is the only writer of the SQ head
        let head = self.atomic(SQ_HEAD).load(Ordering::Relaxed);
        let tail = self.atomic(SQ_TAIL).load(Ordering::Acquire);
        let count = tail.wrapping_sub(head).min(to_submit).min(self.sq_entries);

        for i in 0..count {
            let index = (head.wrapping_add(i) & self.sq_mask) as usize;
            // SAFETY: the slot is between head and tail, so it was published
            // by the user side and won't be touched until the head moves
            unsafe {
                let slot = self.sqes.ptr.cast::<io_uring_sqe>().add(index).as_ptr();
                self.prep(state, slot);
                // the slot's contents are unspecified once consumed
                slot.cast::<u8>()
                    .write_bytes(POISON, mem::size_of::<io_uring_sqe>());
            }
        }

        self.atomic(SQ_HEAD)
            .store(head.wrapping_add(count), Ordering::Release);

        count
    }

    /// # Safety
    ///
    /// `slot` must point to a published SQE.
    unsafe fn prep(&self, state: &mut State, slot: *const io_uring_sqe) {
        // SAFETY: plain fields of a published SQE
        let (opcode, user_data) = unsafe {
            (
                slot.cast::<u8>().read(),
                ptr::addr_of!((*slot).user_data.u64_).read(),
            )
        };

        // `IoringOp` is an enum, so check the raw opcode before reading the
        // whole SQE
        let known = [
            IoringOp::Nop,
            IoringOp::Timeout,
            IoringOp::AsyncCancel,
            IoringOp::Openat,
            IoringOp::Close,
            IoringOp::Read,
            IoringOp::Write,
            IoringOp::ReadFixed,
            IoringOp::WriteFixed,
            IoringOp::ReadMultishot,
            IoringOp::Readv,
            IoringOp::Writev,
            IoringOp::SendZc,
            IoringOp::Socket,
            IoringOp::Bind,
            IoringOp::Listen,
            IoringOp::Connect,
            IoringOp::Accept,
            IoringOp::Send,
            IoringOp::Recv,
            IoringOp::Shutdown,
        ];
        if !known.iter().any(|op| *op as u8 == opcode) {
            return self.post(state, user_data, -Errno::INVAL.raw_os_error(), false);
        }

        // SAFETY: the opcode is valid, every other field is plain data
        let sqe = unsafe { slot.read() };
        let skip_success = sqe.flags.contains(IoringSqeFlags::CQE_SKIP_SUCCESS);

        match self.prep_op(state, &sqe) {
            Ok(Some(op)) => self.queue(state, user_data, skip_success, op),
            Ok(None) => {}
            Err(err) => self.post(state, user_data, -err.raw_os_error(), false),
        }
    }

    fn prep_op(&self, state: &mut State, sqe: &io_uring_sqe) -> Result<Option<Op>, Errno> {
        if !SUPPORTED_SQE_FLAGS.contains(sqe.flags) || sqe.personality != 0 {
            return Err(Errno::INVAL);
        }
        // like the kernel, before the op's own checks
        if sqe.flags.contains(IoringSqeFlags::BUFFER_SELECT)
            && !matches!(
                sqe.opcode,
                IoringOp::Read | IoringOp::ReadMultishot | IoringOp::Recv
            )
        {
            return Err(Errno::OPNOTSUPP);
        }

        // SAFETY: all union variants read below are plain integers or pointers
        unsafe {
            let addr = sqe.addr_or_splice_off_in.addr.ptr.cast::<u8>();
            let len = sqe.len.len;
            let off = sqe.off_or_addr2.off;
            let op_flags = sqe.op_flags.poll32_events;
            let buf_index = sqe.buf.buf_index;
            let buf_group = sqe.buf.buf_group;
            let file_index = sqe.splice_fd_in_or_file_index_or_addr_len.file_index;
            let fixed = sqe.flags.contains(IoringSqeFlags::FIXED_FILE);

            match sqe.opcode {
                // ops that take no file
                IoringOp::Nop | IoringOp::Timeout | IoringOp::AsyncCancel | IoringOp::Socket
                    if fixed =>
                {
                    Err(Errno::INVAL)
                }

                IoringOp::Nop => {
                    if op_flags & !NOP_INJECT_RESULT != 0 {
                        return Err(Errno::INVAL);
                    }
                    let res = if op_flags & NOP_INJECT_RESULT != 0 {
                        len as i32
                    } else {
                        0
                    };
                    Ok(Some(Op::Nop { res }))
                }

                IoringOp::Timeout => {
                    let flags = sqe.op_flags.timeout_flags;
                    if buf_index != 0 || len != 1 || file_index != 0 {
                        return Err(Errno::INVAL);
                    }
                    if !SUPPORTED_TIMEOUT.contains(flags) {
                        return Err(Errno::INVAL);
                    }
                    if addr.is_null() {
                        return Err(Errno::FAULT);
                    }

                    // the kernel copies the timespec during submission
                    let ts = addr.cast::<Timespec>().read_unaligned();
                    if ts.tv_sec < 0 || !(0..1_000_000_000).contains(&ts.tv_nsec) {
                        return Err(Errno::INVAL);
                    }
                    let interval = Duration::new(ts.tv_sec as u64, ts.tv_nsec as u32);

                    let multishot = flags.contains(TIMEOUT_MULTISHOT);
                    let target = (!multishot && off > 0).then(|| state.posted + off);
                    Ok(Some(Op::Timeout {
                        interval,
                        multishot,
                        shots_left: if multishot { off } else { 0 },
                        target,
                    }))
                }

                IoringOp::AsyncCancel => {
                    let flags = sqe.op_flags.cancel_flags;
                    if off != 0 || file_index != 0 {
                        return Err(Errno::INVAL);
                    }
                    let supported = IoringAsyncCancelFlags::ALL | IoringAsyncCancelFlags::ANY;
                    if !supported.contains(flags) {
                        return Err(Errno::INVAL);
                    }

                    // like the kernel, cancellation runs inline during submission
                    let target = sqe.addr_or_splice_off_in.splice_off_in;
                    let res = self.cancel(state, target, flags);
                    let skip = sqe.flags.contains(IoringSqeFlags::CQE_SKIP_SUCCESS);
                    self.post(state, sqe.user_data.u64_, res, skip);
                    Ok(None)
                }

                IoringOp::Openat => {
                    let flags = sqe.op_flags.open_flags;
                    if buf_index != 0 {
                        return Err(Errno::INVAL);
                    }
                    if fixed {
                        return Err(Errno::BADF);
                    }
                    // direct descriptors can't be inherited anyway
                    if file_index != 0 && flags.contains(OFlags::CLOEXEC) {
                        return Err(Errno::INVAL);
                    }
                    if addr.is_null() {
                        return Err(Errno::FAULT);
                    }
                    // the kernel copies the path during submission
                    let path = CStr::from_ptr(addr.cast()).to_owned();
                    Ok(Some(Op::Openat {
                        dfd: sqe.fd,
                        path,
                        flags,
                        mode: Mode::from_bits_retain(len),
                        file_index,
                    }))
                }

                IoringOp::Close => {
                    if off != 0 || !addr.is_null() || len != 0 || op_flags != 0 || buf_index != 0 {
                        return Err(Errno::INVAL);
                    }
                    if fixed {
                        return Err(Errno::BADF);
                    }
                    if file_index != 0 && sqe.fd != 0 {
                        return Err(Errno::INVAL);
                    }
                    Ok(Some(Op::Close {
                        fd: sqe.fd,
                        file_index,
                    }))
                }

                IoringOp::Read | IoringOp::Write | IoringOp::ReadFixed | IoringOp::WriteFixed => {
                    // no RWF_* flags, priorities or PI attributes supported yet
                    let attr_type_mask = sqe.addr3_or_cmd.addr3.__pad2[0];
                    if op_flags != 0 || sqe.ioprio.ioprio != 0 || attr_type_mask != 0 {
                        return Err(Errno::INVAL);
                    }
                    let fd = state.resolve(sqe)?;
                    let buf = match sqe.opcode {
                        IoringOp::ReadFixed | IoringOp::WriteFixed => {
                            state.fixed_buffer(buf_index, addr, len)?
                        }
                        _ => UserPtr(addr),
                    };
                    Ok(Some(match sqe.opcode {
                        IoringOp::Read => {
                            let select = sqe
                                .flags
                                .contains(IoringSqeFlags::BUFFER_SELECT)
                                .then_some(buf_group);
                            Op::Read {
                                fd,
                                buf,
                                len,
                                off,
                                select,
                                multishot: false,
                            }
                        }
                        IoringOp::ReadFixed => Op::Read {
                            fd,
                            buf,
                            len,
                            off,
                            select: None,
                            multishot: false,
                        },
                        _ => Op::Write { fd, buf, len, off },
                    }))
                }

                IoringOp::Readv | IoringOp::Writev => {
                    // no RWF_* flags, priorities or PI attributes supported yet
                    let attr_type_mask = sqe.addr3_or_cmd.addr3.__pad2[0];
                    if op_flags != 0 || sqe.ioprio.ioprio != 0 || attr_type_mask != 0 {
                        return Err(Errno::INVAL);
                    }
                    if len > UIO_MAXIOV {
                        return Err(Errno::INVAL);
                    }
                    if addr.is_null() && len != 0 {
                        return Err(Errno::FAULT);
                    }
                    let fd = state.resolve(sqe)?;
                    // the kernel copies the iovec array during submission
                    let iovecs = addr.cast::<iovec>();
                    let mut iovs = Vec::with_capacity(len as usize);
                    for i in 0..len as usize {
                        let iov = iovecs.add(i).read_unaligned();
                        let len = u32::try_from(iov.iov_len).map_err(|_| Errno::INVAL)?;
                        iovs.push((UserPtr(iov.iov_base.cast()), len));
                    }
                    Ok(Some(match sqe.opcode {
                        IoringOp::Readv => Op::Readv { fd, iovs, off },
                        _ => Op::Writev { fd, iovs, off },
                    }))
                }

                IoringOp::SendZc => {
                    // no destination address, usage reports or other flags
                    let addr3 = sqe.addr3_or_cmd.addr3;
                    let zc_flags = sqe.ioprio.ioprio;
                    if op_flags & !SUPPORTED_SEND_FLAGS != 0
                        || zc_flags & !IoringSendFlags::FIXED_BUF.bits() != 0
                        || off != 0
                        || file_index != 0
                        || addr3.addr3 != 0
                        || addr3.__pad2[0] != 0
                    {
                        return Err(Errno::INVAL);
                    }
                    // the result is never skipped, it tells whether to wait for the
                    // notification
                    if sqe.flags.contains(IoringSqeFlags::CQE_SKIP_SUCCESS) {
                        return Err(Errno::INVAL);
                    }
                    let fd = state.resolve(sqe)?;
                    let buf = if zc_flags & IoringSendFlags::FIXED_BUF.bits() != 0 {
                        state.fixed_buffer(buf_index, addr, len)?
                    } else {
                        UserPtr(addr)
                    };
                    Ok(Some(Op::SendZc { fd, buf, len }))
                }

                IoringOp::Socket => {
                    if !addr.is_null() || op_flags != 0 || buf_index != 0 {
                        return Err(Errno::INVAL);
                    }
                    let raw_ty = off as u32;
                    let flags = SocketFlags::from_bits_retain(raw_ty & !SOCK_TYPE_MASK);
                    if !SUPPORTED_SOCKET_FLAGS.contains(flags) {
                        return Err(Errno::INVAL);
                    }
                    // direct descriptors can't be inherited anyway
                    if file_index != 0 && flags.contains(SocketFlags::CLOEXEC) {
                        return Err(Errno::INVAL);
                    }
                    Ok(Some(Op::Socket {
                        domain: AddressFamily::from_raw(sqe.fd as u16),
                        ty: SocketType::from_raw(raw_ty & SOCK_TYPE_MASK),
                        flags,
                        protocol: core::num::NonZeroU32::new(len).map(Protocol::from_raw),
                        file_index,
                    }))
                }

                IoringOp::Bind | IoringOp::Connect => {
                    if len != 0 || buf_index != 0 || op_flags != 0 || file_index != 0 {
                        return Err(Errno::INVAL);
                    }
                    let fd = state.resolve(sqe)?;
                    // the kernel copies the address during submission
                    let addr = read_sockaddr(addr, off)?;
                    Ok(Some(match sqe.opcode {
                        IoringOp::Bind => Op::Bind { fd, addr },
                        _ => Op::Connect { fd, addr },
                    }))
                }

                IoringOp::Listen => {
                    if !addr.is_null() || off != 0 || buf_index != 0 || op_flags != 0 {
                        return Err(Errno::INVAL);
                    }
                    if file_index != 0 {
                        return Err(Errno::INVAL);
                    }
                    Ok(Some(Op::Listen {
                        fd: state.resolve(sqe)?,
                        backlog: len as i32,
                    }))
                }

                IoringOp::Accept => {
                    // no peer address or accept flags other than multishot
                    // supported yet
                    let multishot = IoringAcceptFlags::MULTISHOT.bits();
                    let ioprio = sqe.ioprio.ioprio;
                    if len != 0 || buf_index != 0 || ioprio & !multishot != 0 {
                        return Err(Errno::INVAL);
                    }
                    let multishot = ioprio & multishot != 0;
                    // each connection needs its own slot
                    if multishot && file_index != 0 && file_index != FILE_INDEX_ALLOC {
                        return Err(Errno::INVAL);
                    }
                    if !addr.is_null() || off != 0 {
                        return Err(Errno::INVAL);
                    }
                    let flags = sqe.op_flags.accept_flags;
                    if !SUPPORTED_SOCKET_FLAGS.contains(flags) {
                        return Err(Errno::INVAL);
                    }
                    if file_index != 0 && flags.contains(SocketFlags::CLOEXEC) {
                        return Err(Errno::INVAL);
                    }
                    Ok(Some(Op::Accept {
                        fd: state.resolve(sqe)?,
                        flags,
                        file_index,
                        multishot,
                    }))
                }

                IoringOp::Send => {
                    // no bundles or other flags
                    let addr_len = sqe.splice_fd_in_or_file_index_or_addr_len.addr_len;
                    if op_flags & !SUPPORTED_SEND_FLAGS != 0
                        || sqe.ioprio.ioprio != 0
                        || buf_index != 0
                        || addr_len.__pad3[0] != 0
                    {
                        return Err(Errno::INVAL);
                    }
                    // the kernel copies the destination during submission
                    let dest = sqe.off_or_addr2.addr2.ptr.cast::<u8>();
                    let dest = if dest.is_null() {
                        None
                    } else {
                        Some(read_sockaddr(dest, u64::from(addr_len.addr_len))?)
                    };
                    Ok(Some(Op::Send {
                        fd: state.resolve(sqe)?,
                        buf: UserPtr(addr),
                        len,
                        flags: op_flags,
                        addr: dest,
                    }))
                }

                IoringOp::Recv => {
                    // no flags but multishot and bundles
                    let multishot = IoringRecvFlags::MULTISHOT.bits();
                    let bundle = IoringRecvFlags::BUNDLE.bits();
                    let ioprio = sqe.ioprio.ioprio;
                    if op_flags != 0
                        || ioprio & !(multishot | bundle) != 0
                        || off != 0
                        || file_index != 0
                    {
                        return Err(Errno::INVAL);
                    }
                    let select = sqe.flags.contains(IoringSqeFlags::BUFFER_SELECT);
                    let multishot = ioprio & multishot != 0;
                    let bundle = ioprio & bundle != 0;
                    if bundle && !select {
                        return Err(Errno::INVAL);
                    }
                    // a multishot receive picks a buffer for each one, up to
                    // its whole size
                    if multishot && (!select || len != 0) {
                        return Err(Errno::INVAL);
                    }
                    if !select && buf_index != 0 {
                        return Err(Errno::INVAL);
                    }
                    Ok(Some(Op::Recv {
                        fd: state.resolve(sqe)?,
                        buf: UserPtr(if select { ptr::null_mut() } else { addr }),
                        len,
                        select: select.then_some(buf_group),
                        multishot,
                        bundle,
                        more: Vec::new(),
                    }))
                }

                IoringOp::Shutdown => {
                    if off != 0 || !addr.is_null() || op_flags != 0 || buf_index != 0 {
                        return Err(Errno::INVAL);
                    }
                    if file_index != 0 || sqe.addr3_or_cmd.addr3.addr3 != 0 {
                        return Err(Errno::INVAL);
                    }
                    let how = match len {
                        0 => net::Shutdown::Read,
                        1 => net::Shutdown::Write,
                        2 => net::Shutdown::Both,
                        _ => return Err(Errno::INVAL),
                    };
                    Ok(Some(Op::Shutdown {
                        fd: state.resolve(sqe)?,
                        how,
                    }))
                }

                IoringOp::ReadMultishot => {
                    if !sqe.flags.contains(IoringSqeFlags::BUFFER_SELECT) || !addr.is_null() {
                        return Err(Errno::INVAL);
                    }
                    let attr_type_mask = sqe.addr3_or_cmd.addr3.__pad2[0];
                    if op_flags != 0 || sqe.ioprio.ioprio != 0 || attr_type_mask != 0 {
                        return Err(Errno::INVAL);
                    }
                    // only pollable files, which have no position to read at
                    if off != 0 && off != u64::MAX {
                        return Err(Errno::INVAL);
                    }
                    Ok(Some(Op::Read {
                        fd: state.resolve(sqe)?,
                        buf: UserPtr(ptr::null_mut()),
                        len,
                        off: u64::MAX,
                        select: Some(buf_group),
                        multishot: true,
                    }))
                }

                _ => unreachable!(),
            }
        }
    }

    fn queue(&self, state: &mut State, user_data: u64, skip_success: bool, op: Op) {
        let id = state.next_id;
        state.next_id += 1;

        let status = if let Op::Timeout { interval, .. } = op {
            let deadline = Instant::now() + interval;
            state.timers.insert((deadline, id));
            self.kick();
            Status::Timer(deadline)
        } else {
            state.ready.push(id);
            self.kick();
            Status::Queued
        };

        state.requests.insert(
            id,
            Request {
                user_data,
                skip_success,
                op,
                status,
                ready: false,
                cancel_requested: false,
                rearmed: false,
            },
        );
    }

    // ---- cancellation ----------------------------------------------------

    fn cancel(&self, state: &mut State, target: u64, flags: IoringAsyncCancelFlags) -> i32 {
        let any = flags.contains(IoringAsyncCancelFlags::ANY);
        let all = any || flags.contains(IoringAsyncCancelFlags::ALL);

        let matches = state
            .requests
            .iter()
            .filter(|(_, req)| any || req.user_data == target)
            .filter(|(_, req)| !matches!(req.op, Op::Notif { .. }))
            .map(|(id, _)| *id)
            .take(if all { usize::MAX } else { 1 })
            .collect::<Vec<_>>();

        if matches.is_empty() {
            return -Errno::NOENT.raw_os_error();
        }

        let mut cancelled = 0;
        for id in matches {
            if self.try_cancel(state, id) {
                cancelled += 1;
            }
        }

        match (cancelled, all) {
            (0, _) => -Errno::ALREADY.raw_os_error(),
            (n, true) => n,
            (_, false) => 0,
        }
    }

    /// Returns false if the request may still complete normally (`-EALREADY`).
    fn try_cancel(&self, state: &mut State, id: u64) -> bool {
        let req = state.requests.get_mut(&id).unwrap();

        match req.status {
            Status::Running => {
                req.cancel_requested = true;
                return false;
            }
            Status::Queued => {
                if state.rng.coin() {
                    req.cancel_requested = true;
                    return false;
                }
                state.ready.retain(|other| *other != id);
            }
            Status::Parked(ref dup) => {
                let _ = epoll::delete(&self.epoll, dup);
            }
            Status::Timer(deadline) => {
                state.timers.remove(&(deadline, id));
            }
        }

        let req = state.requests.remove(&id).unwrap();
        self.finish(
            state,
            req,
            -Errno::CANCELED.raw_os_error(),
            IoringCqeFlags::empty(),
        );
        true
    }

    // ---- completion ------------------------------------------------------

    /// Posts the result of a finished request. Like the kernel, a zero-copy send
    /// that got past prep (even if it failed) posts it with `F_MORE`, and its
    /// notification once the buffer was read a last time.
    fn finish(&self, state: &mut State, req: Request, res: i32, flags: IoringCqeFlags) {
        match req.op {
            Op::SendZc { buf, len, .. } => {
                let flags = flags | IoringCqeFlags::MORE;
                self.post_flags(state, req.user_data, res, flags, false);
                self.queue(state, req.user_data, false, Op::Notif { buf, len });
            }
            Op::Notif { .. } => {
                self.post_flags(state, req.user_data, 0, IoringCqeFlags::NOTIF, false);
            }
            _ => self.post_flags(state, req.user_data, res, flags, req.skip_success),
        }
    }

    fn post(&self, state: &mut State, user_data: u64, res: i32, skip_success: bool) {
        self.post_flags(state, user_data, res, IoringCqeFlags::empty(), skip_success);
    }

    fn post_flags(
        &self,
        state: &mut State,
        user_data: u64,
        res: i32,
        flags: IoringCqeFlags,
        skip_success: bool,
    ) {
        if skip_success && res >= 0 {
            return;
        }

        let cqe = RawCqe {
            user_data,
            res,
            flags,
        };

        state.posted += 1;

        if self.setup.contains(IoringSetupFlags::DEFER_TASKRUN) {
            state.deferred.push_back(cqe);
            if self.setup.contains(IoringSetupFlags::TASKRUN_FLAG) {
                self.atomic(SQ_FLAGS)
                    .fetch_or(IoringSqFlags::TASKRUN.bits(), Ordering::Relaxed);
            }
        } else {
            state.overflow.push_back(cqe);
            self.flush_overflow(state);
        }

        self.completions.notify_all();
        self.complete_counted_timeouts(state);
    }

    /// Timeouts with a completion count complete once enough CQEs are posted.
    fn complete_counted_timeouts(&self, state: &mut State) {
        let posted = state.posted;
        let done = state.requests.iter().find_map(|(id, req)| match req.op {
            Op::Timeout {
                target: Some(target),
                ..
            } if posted >= target => Some(*id),
            _ => None,
        });

        if let Some(id) = done {
            let req = state.requests.remove(&id).unwrap();
            if let Status::Timer(deadline) = req.status {
                state.timers.remove(&(deadline, id));
            }
            // recurses through `post` until no counted timeout is left
            self.post(state, req.user_data, 0, req.skip_success);
        }
    }

    /// Moves completions into the CQ, as the task does when entering the ring.
    fn flush(&self, state: &mut State) {
        if !state.deferred.is_empty() {
            state.overflow.extend(state.deferred.drain(..));
            self.atomic(SQ_FLAGS)
                .fetch_and(!IoringSqFlags::TASKRUN.bits(), Ordering::Relaxed);
        }
        self.flush_overflow(state);
    }

    fn flush_overflow(&self, state: &mut State) {
        while let Some(cqe) = state.overflow.front() {
            if !self.try_fill(*cqe) {
                self.atomic(SQ_FLAGS)
                    .fetch_or(IoringSqFlags::CQ_OVERFLOW.bits(), Ordering::Relaxed);
                return;
            }
            state.overflow.pop_front();
        }
        self.atomic(SQ_FLAGS)
            .fetch_and(!IoringSqFlags::CQ_OVERFLOW.bits(), Ordering::Relaxed);
    }

    fn try_fill(&self, cqe: RawCqe) -> bool {
        // the kernel is the only writer of the CQ tail
        let tail = self.atomic(CQ_TAIL).load(Ordering::Relaxed);
        let head = self.atomic(CQ_HEAD).load(Ordering::Acquire);
        if tail.wrapping_sub(head) >= self.cq_entries {
            return false;
        }

        let index = (tail & self.cq_mask) as usize;
        // SAFETY: the slot was released by the user side when it advanced the head
        unsafe {
            let slot = self.rings.at::<io_uring_cqe>(CQ_CQES).add(index);
            ptr::addr_of_mut!((*slot).user_data).write(io_uring_user_data {
                u64_: cqe.user_data,
            });
            ptr::addr_of_mut!((*slot).res).write(cqe.res);
            ptr::addr_of_mut!((*slot).flags).write(cqe.flags);
        }

        self.atomic(CQ_TAIL)
            .store(tail.wrapping_add(1), Ordering::Release);

        true
    }

    // ---- execution -------------------------------------------------------

    /// The kernel thread: waits for readiness and timers, and executes ready
    /// requests one at a time, picked in random order.
    fn run(&self) {
        let mut events = Vec::with_capacity(32);
        let mut state = self.lock();
        loop {
            if state.shutdown {
                return;
            }

            // only block when there's nothing to execute, but always look for
            // readiness and timers, so they aren't starved by ready requests
            let timeout = if state.ready.is_empty() {
                state
                    .timers
                    .first()
                    .map(|(deadline, _)| deadline.saturating_duration_since(Instant::now()))
            } else {
                Some(Duration::ZERO)
            };
            drop(state);
            self.poll(&mut events, timeout);

            state = self.lock();
            if state.shutdown {
                return;
            }
            for event in &events {
                match event.data.u64() {
                    WAKE_TOKEN => {
                        let _ = io::read(&self.wake, &mut [0u8; 8]);
                    }
                    id => self.on_ready(&mut state, id),
                }
            }
            self.fire_timers(&mut state);

            if !state.ready.is_empty() {
                state = self.step(state);
            }
        }
    }

    fn poll(&self, events: &mut Vec<epoll::Event>, timeout: Option<Duration>) {
        let timeout = timeout.map(|wait| EventTimespec {
            tv_sec: wait.as_secs() as _,
            tv_nsec: wait.subsec_nanos() as _,
        });
        events.clear();
        match epoll::wait(&self.epoll, spare_capacity(events), timeout.as_ref()) {
            Ok(_) | Err(Errno::INTR) => {}
            Err(err) => panic!("fake io_uring: epoll_wait failed: {err}"),
        }
    }

    /// Executes (or parks) one random ready request. The lock is released
    /// while it runs, so the user side can race with it.
    fn step<'a>(&'a self, mut state: MutexGuard<'a, State>) -> MutexGuard<'a, State> {
        let len = state.ready.len();
        let pick = state.rng.below(len);
        let id = state.ready.swap_remove(pick);
        let req = &state.requests[&id];
        if !req.ready
            && !req.rearmed
            && let Err(err) = req.op.issue(&state)
        {
            let req = state.requests.remove(&id).unwrap();
            self.finish(
                &mut state,
                req,
                -err.raw_os_error(),
                IoringCqeFlags::empty(),
            );
            return state;
        }

        let req = &state.requests[&id];
        let armed = match req.op.readiness() {
            Some(_) if req.ready => Ok(None),
            Some(_) if req.cancel_requested => Err(Errno::CANCELED),
            Some((file, interest)) => self.arm(id, file, interest),
            None => Ok(None),
        };

        match armed {
            Ok(Some(dup)) => {
                state.requests.get_mut(&id).unwrap().status = Status::Parked(dup);
                return state;
            }
            // no need to wait, or not pollable (regular file), will not block
            Ok(None) => {}
            Err(err) => {
                let req = state.requests.remove(&id).unwrap();
                self.finish(
                    &mut state,
                    req,
                    -err.raw_os_error(),
                    IoringCqeFlags::empty(),
                );
                return state;
            }
        }

        let req = state.requests.get_mut(&id).unwrap();
        req.status = Status::Running;
        req.ready = false;
        let mut op = req.op.clone();

        // closing only touches the kernel's state, so it runs under the lock
        if let Op::Close { fd, file_index } = op {
            let res = state.close(fd, file_index);
            let req = state.requests.remove(&id).unwrap();
            let res = res.unwrap_or_else(|err| -err.raw_os_error());
            self.post(&mut state, req.user_data, res, req.skip_success);
            return state;
        }

        // pick the buffer only now, when the read can make progress. It is
        // only consumed if the read succeeds; this thread is the only one
        // picking buffers, so nothing else can take it in the meantime.
        let mut selected = None;
        if let Op::Read {
            select: Some(bgid),
            ref mut buf,
            ref mut len,
            ..
        }
        | Op::Recv {
            select: Some(bgid),
            ref mut buf,
            ref mut len,
            ..
        } = op
        {
            let Some(picked) = state.buf_rings.get(&bgid).and_then(BufRing::peek) else {
                let req = state.requests.remove(&id).unwrap();
                self.post(
                    &mut state,
                    req.user_data,
                    -Errno::NOBUFS.raw_os_error(),
                    false,
                );
                return state;
            };
            *buf = picked.addr;
            if *len == 0 || *len > picked.len {
                *len = picked.len;
            }
            selected = Some((bgid, picked.bid));
        }
        if let Op::Recv {
            select: Some(bgid),
            bundle: true,
            ref mut more,
            ..
        } = op
        {
            // a random number of the buffers after the first, to see bundles
            // of any size
            let available = {
                let ring = &state.buf_rings[&bgid];
                (1..).take_while(|&n| ring.peek_nth(n).is_some()).count()
            };
            let count = state.rng.below(available + 1);
            let ring = &state.buf_rings[&bgid];
            more.clear();
            more.extend((1..=count as u16).map(|n| {
                let picked = ring.peek_nth(n).unwrap();
                (picked.addr, picked.len)
            }));
        }
        drop(state);

        // SAFETY: the SQE contract guarantees user memory stays valid
        // until the completion is posted
        let res = unsafe { execute(&op) };

        let mut state = self.lock();
        if !state.requests.contains_key(&id) {
            // discarded by shutdown
            if let (Some(_), Ok(fd)) = (op.file_index(), res) {
                // SAFETY: just opened, and never handed out
                drop(unsafe { OwnedFd::from_raw_fd(fd) });
            }
            return state;
        }

        // a direct descriptor is installed first: if that fails, so does the
        // request (and a multishot one stops)
        let res = match (op.file_index(), res) {
            (Some(file_index), Ok(fd)) if file_index != 0 => {
                // SAFETY: just opened, and never handed out
                state.install(unsafe { OwnedFd::from_raw_fd(fd) }, file_index)
            }
            (_, res) => res,
        };

        let req = state.requests.get_mut(&id).unwrap();
        match res {
            Err(Errno::AGAIN) if op.readiness().is_some() => {
                req.status = Status::Queued;
                state.ready.push(id);
            }
            // more may follow: the request stays, waiting for data (or a
            // connection) again. Only a read's 0 is final (EOF).
            Ok(n) if op.is_multishot() && (n > 0 || op.file_index().is_some()) => {
                let user_data = req.user_data;
                req.status = Status::Queued;
                req.rearmed = true;
                state.ready.push(id);
                let (selected, count) = op.used_bufs(selected, n);
                let flags = state.consume_bufs(selected, count, n) | IoringCqeFlags::MORE;
                self.post_flags(&mut state, user_data, n, flags, false);
            }
            res => {
                let req = state.requests.remove(&id).unwrap();
                let res = res.unwrap_or_else(|err| -err.raw_os_error());
                // the final CQE of a multishot read (EOF or an error) leaves the
                // buffer. A single one that can't be polled committed all of it
                // when it picked it, even if it failed, while a pollable one
                // commits what it read, and puts it back if it failed.
                let selected = selected.filter(|_| !op.is_multishot());
                let commit = match selected {
                    Some(_) if !op.can_poll() => op.picked_len() as i32,
                    _ => res,
                };
                let selected = selected.filter(|_| commit >= 0);
                let (selected, count) = op.used_bufs(selected, commit);
                let flags = state.consume_bufs(selected, count, commit);
                self.finish(&mut state, req, res, flags);
            }
        }
        state
    }

    /// Registers a dup of `fd` in epoll, so the same fd can be watched by
    /// several requests. Returns `None` for fds that can't be polled.
    fn arm(
        &self,
        id: u64,
        file: &Resolved,
        interest: epoll::EventFlags,
    ) -> Result<Option<OwnedFd>, Errno> {
        let dup = io::dup(file.as_fd()?)?;
        match epoll::add(&self.epoll, &dup, epoll::EventData::new_u64(id), interest) {
            Ok(()) => Ok(Some(dup)),
            Err(Errno::PERM) => Ok(None),
            Err(err) => Err(err),
        }
    }

    fn on_ready(&self, state: &mut State, id: u64) {
        let Some(req) = state.requests.get_mut(&id) else {
            return;
        };

        if let Status::Parked(dup) = mem::replace(&mut req.status, Status::Queued) {
            let _ = epoll::delete(&self.epoll, &dup);
            req.ready = true;
            state.ready.push(id);
        } else {
            unreachable!("fake io_uring: readiness for a request that isn't parked");
        }
    }

    fn fire_timers(&self, state: &mut State) {
        let now = Instant::now();
        while let Some(&(deadline, id)) = state.timers.first()
            && deadline <= now
        {
            state.timers.pop_first();

            let req = state.requests.get_mut(&id).unwrap();
            let Op::Timeout {
                interval,
                multishot,
                ref mut shots_left,
                ..
            } = req.op
            else {
                unreachable!();
            };

            let etime = -Errno::TIME.raw_os_error();
            if multishot && *shots_left != 1 {
                *shots_left = shots_left.saturating_sub(1);
                let deadline = now + interval;
                req.status = Status::Timer(deadline);
                let user_data = req.user_data;
                state.timers.insert((deadline, id));
                self.post_flags(state, user_data, etime, IoringCqeFlags::MORE, false);
            } else {
                let req = state.requests.remove(&id).unwrap();
                self.post(state, req.user_data, etime, false);
            }
        }
    }
}

const fn borrow_fd<'a>(fd: RawFd) -> Result<BorrowedFd<'a>, Errno> {
    if fd < 0 {
        return Err(Errno::BADF);
    }
    // SAFETY: the SQE contract requires the fd to stay open until completion
    Ok(unsafe { BorrowedFd::borrow_raw(fd) })
}

/// # Safety
///
/// Buffers referenced by `op` must be valid for the access.
unsafe fn execute(op: &Op) -> Result<i32, Errno> {
    let res = match *op {
        Op::Nop { res } => return Ok(res),
        Op::Timeout { .. } => unreachable!("timeouts are fired by the kernel thread"),
        Op::Close { .. } => unreachable!("closes run under the lock"),

        Op::Openat {
            dfd,
            ref path,
            flags,
            mode,
            ..
        } => {
            let dir = if dfd == fs::CWD.as_raw_fd() {
                fs::CWD
            } else {
                borrow_fd(dfd)?
            };
            return fs::openat(dir, path.as_c_str(), flags, mode).map(|fd| fd.into_raw_fd());
        }

        Op::Read {
            ref fd,
            buf,
            len,
            off,
            ..
        } => {
            let fd = fd.as_fd()?;
            let buf = unsafe { user_slice_mut::<MaybeUninit<u8>>(buf, len) }?;
            if off == u64::MAX {
                io::read(fd, buf)?.0.len()
            } else {
                // like the kernel, which miri can't ask
                if fs::FileType::from_raw_mode(fs::fstat(fd)?.st_mode) == fs::FileType::Directory {
                    return Err(Errno::ISDIR);
                }
                io::pread(fd, buf, off)?.0.len()
            }
        }

        Op::Write {
            ref fd,
            buf,
            len,
            off,
        } => {
            let fd = fd.as_fd()?;
            let buf = unsafe { user_slice(buf, len) }?;
            if off == u64::MAX {
                io::write(fd, buf)?
            } else {
                io::pwrite(fd, buf, off)?
            }
        }

        // miri has no readv/writev, so these go through a bounce buffer, still
        // with a single syscall to keep the atomicity of the real ones
        Op::Readv {
            ref fd,
            ref iovs,
            off,
        } => {
            let fd = fd.as_fd()?;
            let total = iovs.iter().map(|&(_, len)| len as usize).sum();
            let mut bounce = vec![0; total];
            let n = if off == u64::MAX {
                io::read(fd, &mut bounce)?
            } else {
                io::pread(fd, &mut bounce, off)?
            };
            let mut rest = &bounce[..n];
            for &(buf, len) in iovs {
                let take = rest.len().min(len as usize);
                let dst = unsafe { user_slice_mut::<u8>(buf, take as u32) }?;
                dst.copy_from_slice(&rest[..take]);
                rest = &rest[take..];
            }
            n
        }

        Op::Writev {
            ref fd,
            ref iovs,
            off,
        } => {
            let fd = fd.as_fd()?;
            let mut bounce = Vec::new();
            for &(buf, len) in iovs {
                bounce.extend_from_slice(unsafe { user_slice(buf, len) }?);
            }
            if off == u64::MAX {
                io::write(fd, &bounce)?
            } else {
                io::pwrite(fd, &bounce, off)?
            }
        }

        // miri has no send, and the flags make no difference to a write: SIGPIPE
        // is ignored by the Rust runtime
        Op::SendZc { ref fd, buf, len } => {
            let fd = fd.as_fd()?;
            io::write(fd, unsafe { user_slice(buf, len) }?)?
        }

        Op::Notif { buf, len } => {
            let buf = unsafe { user_slice(buf, len) }?;
            let _ = core::hint::black_box(buf.iter().fold(0u8, |acc, b| acc ^ b));
            0
        }

        Op::Socket {
            domain,
            ty,
            flags,
            protocol,
            ..
        } => {
            return net::socket_with(domain, ty, flags, protocol).map(IntoRawFd::into_raw_fd);
        }

        Op::Bind { ref fd, ref addr } => {
            net::bind(fd.as_fd()?, addr)?;
            0
        }

        Op::Listen { ref fd, backlog } => {
            net::listen(fd.as_fd()?, backlog)?;
            0
        }

        Op::Connect { ref fd, ref addr } => {
            net::connect(fd.as_fd()?, addr)?;
            0
        }

        Op::Accept { ref fd, flags, .. } => {
            return accept_nonblocking(fd.as_fd()?, flags).map(IntoRawFd::into_raw_fd);
        }

        // `MSG_WAITALL` only makes io_uring retry short sends, which the
        // socket's send ignores
        Op::Send {
            ref fd,
            buf,
            len,
            flags,
            ref addr,
        } => {
            let flags = SendFlags::from_bits_retain(flags) & SendFlags::NOSIGNAL;
            let flags = flags | SendFlags::DONTWAIT;
            let (fd, buf) = (fd.as_fd()?, unsafe { user_slice(buf, len) }?);
            match addr {
                Some(addr) => net::sendto(fd, buf, flags, addr)?,
                None => net::send(fd, buf, flags)?,
            }
        }

        Op::Recv {
            ref fd,
            buf,
            len,
            ref more,
            ..
        } => {
            let fd = fd.as_fd()?;
            let mut total = 0;
            // a bundle goes on to the next buffer while the data fills them
            for (buf, len) in std::iter::once((buf, len)).chain(more.iter().copied()) {
                let buf = unsafe { user_slice_mut::<MaybeUninit<u8>>(buf, len) }?;
                let got = match net::recv(fd, buf, RecvFlags::DONTWAIT) {
                    Ok(((got, _), _)) => got.len(),
                    Err(Errno::AGAIN) if total > 0 => break,
                    Err(err) => return Err(err),
                };
                total += got;
                if got < len as usize {
                    break;
                }
            }
            total
        }

        Op::Shutdown { ref fd, how } => {
            net::shutdown(fd.as_fd()?, how)?;
            0
        }
    };

    Ok(res as i32)
}

/// Copies the socket address of `len` bytes at `addr`, like the kernel's
/// `move_addr_to_kernel`.
///
/// # Safety
///
/// `addr` must be valid for reads of `len` bytes.
unsafe fn read_sockaddr(addr: *const u8, len: u64) -> Result<SocketAddrAny, Errno> {
    if addr.is_null() {
        return Err(Errno::FAULT);
    }
    // shorter than the family isn't any address
    let len = usize::try_from(len).map_err(|_| Errno::INVAL)?;
    if !(size_of::<u16>()..=size_of::<SocketAddrStorage>()).contains(&len) {
        return Err(Errno::INVAL);
    }
    Ok(unsafe { SocketAddrAny::read(addr.cast(), len as SocketAddrLen) })
}

/// `accept4` that fails with `EAGAIN` instead of blocking. It has no per-call
/// flag for that, so the listener is made non-blocking for the call, which the
/// user could observe.
fn accept_nonblocking(fd: BorrowedFd<'_>, flags: SocketFlags) -> Result<OwnedFd, Errno> {
    let old = fs::fcntl_getfl(fd)?;
    if old.contains(OFlags::NONBLOCK) {
        return net::accept_with(fd, flags);
    }
    fs::fcntl_setfl(fd, old | OFlags::NONBLOCK)?;
    let res = net::accept_with(fd, flags);
    fs::fcntl_setfl(fd, old)?;
    res
}

/// # Safety
///
/// `buf` must be valid for reads of `len` bytes.
const unsafe fn user_slice<'a>(buf: UserPtr, len: u32) -> Result<&'a [u8], Errno> {
    if len == 0 {
        return Ok(&[]);
    }
    if buf.0.is_null() {
        return Err(Errno::FAULT);
    }
    Ok(unsafe { slice::from_raw_parts(buf.0, len as usize) })
}

/// # Safety
///
/// `buf` must be valid for writes of `len` bytes.
const unsafe fn user_slice_mut<'a, T>(buf: UserPtr, len: u32) -> Result<&'a mut [T], Errno> {
    if len == 0 {
        return Ok(&mut []);
    }
    if buf.0.is_null() {
        return Err(Errno::FAULT);
    }
    Ok(unsafe { slice::from_raw_parts_mut(buf.0.cast(), len as usize) })
}

/// xorshift64*
struct Rng(u64);

impl Rng {
    const fn new(seed: u64) -> Self {
        Self(if seed == 0 { 1 } else { seed })
    }

    const fn next(&mut self) -> u64 {
        self.0 ^= self.0 >> 12;
        self.0 ^= self.0 << 25;
        self.0 ^= self.0 >> 27;
        self.0.wrapping_mul(0x2545_F491_4F6C_DD1D)
    }

    const fn below(&mut self, n: usize) -> usize {
        (self.next() % n as u64) as usize
    }

    const fn coin(&mut self) -> bool {
        self.next() & 1 == 1
    }
}
