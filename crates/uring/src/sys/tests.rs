//! Raw ring tests. These run against the real kernel and against the fake
//! (under miri), which also checks that the fake behaves like the kernel.

use std::{ptr, thread, time::Duration};

use rustix::{
    event::PollFlags,
    fd::{AsRawFd, OwnedFd},
    io::{self, Errno},
    io_uring::*,
    net::{AddressFamily, SocketType},
    pipe,
};

use super::{FILE_INDEX_ALLOC, IoUring, Sqe, TIMEOUT_MULTISHOT};

struct Completion {
    user_data: u64,
    res: i32,
    flags: IoringCqeFlags,
}

impl Completion {
    const fn more(&self) -> bool {
        self.flags.contains(IoringCqeFlags::MORE)
    }
}

fn ring() -> IoUring {
    IoUring::options()
        .with_sq_entries(8)
        .with_cq_entries(16)
        .build()
        .unwrap()
}

fn push(ring: &mut IoUring, build: impl FnOnce(&mut Sqe)) {
    unsafe { ring.push_sqe(build) }.unwrap();
}

/// Submits pending SQEs and waits until exactly `count` completions are reaped.
fn reap(ring: &mut IoUring, count: usize) -> Vec<Completion> {
    let out = reap_at_least(ring, count);
    assert_eq!(out.len(), count, "more completions than expected");
    out
}

fn reap_at_least(ring: &mut IoUring, count: usize) -> Vec<Completion> {
    let mut out = Vec::new();
    while out.len() < count {
        ring.submit_and_wait(1).unwrap();
        ring.for_each_cqe(|cqe| {
            out.push(Completion {
                user_data: cqe.user_data(),
                res: cqe.result(),
                flags: cqe.flags(),
            });
        });
    }
    out
}

fn find(cqes: &[Completion], user_data: u64) -> &Completion {
    cqes.iter()
        .find(|cqe| cqe.user_data == user_data)
        .unwrap_or_else(|| panic!("no completion for {user_data}"))
}

const fn err(errno: Errno) -> i32 {
    -errno.raw_os_error()
}

const fn ts(ms: u64) -> Timespec {
    Timespec {
        tv_sec: (ms / 1000) as _,
        tv_nsec: ((ms % 1000) * 1_000_000) as _,
    }
}

fn pipe() -> (OwnedFd, OwnedFd) {
    pipe::pipe().unwrap()
}

#[test]
fn setup_rounds_entries() {
    let ring = IoUring::options()
        .with_sq_entries(5)
        .with_cq_entries(9)
        .build()
        .unwrap();
    assert_eq!(ring.sq_size(), 8);
    assert_eq!(ring.cq_size(), 16);
}

#[test]
fn nops_complete_with_user_data() {
    let mut ring = ring();
    for i in 1..=4 {
        push(&mut ring, |sqe| {
            sqe.prep_nop();
            sqe.user_data(i);
        });
    }

    let cqes = reap(&mut ring, 4);
    let mut seen = cqes.iter().map(|cqe| cqe.user_data).collect::<Vec<_>>();
    seen.sort_unstable();
    assert_eq!(seen, [1, 2, 3, 4]);
    assert!(cqes.iter().all(|cqe| cqe.res == 0 && !cqe.more()));
}

#[test]
fn sq_full() {
    let mut ring = ring();
    for _ in 0..8 {
        push(&mut ring, Sqe::prep_nop);
    }
    assert_eq!(
        unsafe { ring.push_sqe(Sqe::prep_nop) }.unwrap_err(),
        Errno::NOBUFS
    );

    reap(&mut ring, 8);
    push(&mut ring, Sqe::prep_nop);
    reap(&mut ring, 1);
}

#[test]
fn cq_overflow_is_not_dropped() {
    let mut ring = ring();

    // 24 completions for a CQ of 16, nothing reaped in between
    for batch in 0..3 {
        for i in 0..8 {
            push(&mut ring, |sqe| {
                sqe.prep_nop();
                sqe.user_data(batch * 8 + i);
            });
        }
        ring.submit().unwrap();
    }

    let cqes = reap(&mut ring, 24);
    let mut seen = cqes.iter().map(|cqe| cqe.user_data).collect::<Vec<_>>();
    seen.sort_unstable();
    assert_eq!(seen, (0..24).collect::<Vec<_>>());
}

#[test]
fn skip_success() {
    let mut ring = ring();
    push(&mut ring, |sqe| {
        sqe.prep_nop();
        sqe.skip_success_cqe();
        sqe.user_data(1);
    });
    push(&mut ring, |sqe| {
        sqe.prep_nop();
        sqe.user_data(2);
    });
    let timeout = ts(5);
    push(&mut ring, |sqe| {
        sqe.prep_timeout(&timeout, 0, IoringTimeoutFlags::empty());
        sqe.user_data(3);
    });

    let cqes = reap(&mut ring, 2);
    assert!(cqes.iter().all(|cqe| cqe.user_data != 1));
}

#[test]
fn timeout_expires() {
    let mut ring = ring();
    let timeout = ts(1);
    push(&mut ring, |sqe| {
        sqe.prep_timeout(&timeout, 0, IoringTimeoutFlags::empty());
        sqe.user_data(7);
    });

    let cqes = reap(&mut ring, 1);
    assert_eq!(cqes[0].user_data, 7);
    assert_eq!(cqes[0].res, err(Errno::TIME));
}

#[test]
fn timeout_completion_count() {
    let mut ring = ring();
    let timeout = ts(60_000);
    push(&mut ring, |sqe| {
        sqe.prep_timeout(&timeout, 2, IoringTimeoutFlags::empty());
        sqe.user_data(1);
    });
    for i in 2..=3 {
        push(&mut ring, |sqe| {
            sqe.prep_nop();
            sqe.user_data(i);
        });
    }

    let cqes = reap(&mut ring, 3);
    assert_eq!(find(&cqes, 1).res, 0);
}

#[test]
fn timeout_multishot() {
    let mut ring = ring();
    let timeout = ts(1);
    push(&mut ring, |sqe| {
        sqe.prep_timeout(&timeout, 3, TIMEOUT_MULTISHOT);
        sqe.user_data(1);
    });

    let cqes = reap(&mut ring, 3);
    assert!(cqes.iter().all(|cqe| cqe.res == err(Errno::TIME)));
    let more = cqes.iter().map(Completion::more).collect::<Vec<_>>();
    assert_eq!(more, [true, true, false]);
}

#[test]
fn cancel_timeout() {
    let mut ring = ring();
    let timeout = ts(60_000);
    push(&mut ring, |sqe| {
        sqe.prep_timeout(&timeout, 0, IoringTimeoutFlags::empty());
        sqe.user_data(1);
    });
    push(&mut ring, |sqe| {
        sqe.prep_cancel(1, IoringAsyncCancelFlags::empty());
        sqe.user_data(2);
    });

    let cqes = reap(&mut ring, 2);
    assert_eq!(find(&cqes, 1).res, err(Errno::CANCELED));
    assert_eq!(find(&cqes, 2).res, 0);
}

#[test]
fn cancel_multishot_timeout() {
    let mut ring = ring();
    let timeout = ts(1);
    push(&mut ring, |sqe| {
        sqe.prep_timeout(&timeout, 0, TIMEOUT_MULTISHOT);
        sqe.user_data(1);
    });

    let cqes = reap_at_least(&mut ring, 2);
    assert!(cqes.iter().all(Completion::more));

    push(&mut ring, |sqe| {
        sqe.prep_cancel(1, IoringAsyncCancelFlags::empty());
        sqe.user_data(2);
    });

    // more shots may have fired before the cancel
    let mut done = false;
    let mut cancel = None;
    while !done || cancel.is_none() {
        for cqe in reap_at_least(&mut ring, 1) {
            match cqe.user_data {
                1 if cqe.more() => assert!(!done),
                1 => {
                    assert_eq!(cqe.res, err(Errno::CANCELED));
                    done = true;
                }
                _ => cancel = Some(cqe.res),
            }
        }
    }
    assert_eq!(cancel, Some(0));
}

#[test]
fn cancel_missing() {
    let mut ring = ring();
    push(&mut ring, |sqe| {
        sqe.prep_cancel(42, IoringAsyncCancelFlags::empty());
        sqe.user_data(1);
    });

    let cqes = reap(&mut ring, 1);
    assert_eq!(cqes[0].res, err(Errno::NOENT));
}

#[test]
fn read_pipe() {
    let mut ring = ring();
    let (rx, tx) = pipe();
    io::write(&tx, b"hello").unwrap();

    let mut buf = [0u8; 16];
    push(&mut ring, |sqe| {
        sqe.prep_read(rx.as_raw_fd(), buf.as_mut_ptr(), buf.len() as u32, u64::MAX);
    });

    let cqes = reap(&mut ring, 1);
    assert_eq!(cqes[0].res, 5);
    assert_eq!(&buf[..5], b"hello");
}

#[test]
fn read_pipe_waits_for_data() {
    let mut ring = ring();
    let (rx, tx) = pipe();

    let mut buf = [0u8; 16];
    push(&mut ring, |sqe| {
        sqe.prep_read(rx.as_raw_fd(), buf.as_mut_ptr(), buf.len() as u32, u64::MAX);
    });
    ring.submit().unwrap();

    let writer = thread::spawn(move || {
        thread::sleep(Duration::from_millis(5));
        io::write(&tx, b"abc").unwrap();
    });

    let cqes = reap(&mut ring, 1);
    writer.join().unwrap();
    assert_eq!(cqes[0].res, 3);
    assert_eq!(&buf[..3], b"abc");
}

#[test]
fn write_pipe() {
    let mut ring = ring();
    let (rx, tx) = pipe();

    let data = *b"world";
    push(&mut ring, |sqe| {
        sqe.prep_write(tx.as_raw_fd(), data.as_ptr(), data.len() as u32, u64::MAX);
    });

    let cqes = reap(&mut ring, 1);
    assert_eq!(cqes[0].res, 5);

    let mut buf = [0u8; 5];
    io::read(&rx, &mut buf).unwrap();
    assert_eq!(&buf, b"world");
}

#[test]
fn read_bad_fd() {
    let mut ring = ring();
    let mut buf = [0u8; 4];
    push(&mut ring, |sqe| {
        sqe.prep_read(-1, buf.as_mut_ptr(), buf.len() as u32, u64::MAX);
    });

    let cqes = reap(&mut ring, 1);
    assert_eq!(cqes[0].res, err(Errno::BADF));
}

#[test]
fn cancel_blocked_read() {
    let mut ring = ring();
    let (rx, _tx) = pipe();

    let mut buf = [0u8; 4];
    push(&mut ring, |sqe| {
        sqe.prep_read(rx.as_raw_fd(), buf.as_mut_ptr(), buf.len() as u32, u64::MAX);
        sqe.user_data(1);
    });
    ring.submit().unwrap();

    push(&mut ring, |sqe| {
        sqe.prep_cancel(1, IoringAsyncCancelFlags::empty());
        sqe.user_data(2);
    });

    let cqes = reap(&mut ring, 2);
    assert_eq!(find(&cqes, 1).res, err(Errno::CANCELED));
    // the read may have been picked up already, it still gets cancelled
    // because it can't make progress
    assert!([0, err(Errno::ALREADY)].contains(&find(&cqes, 2).res));
}

#[test]
fn openat_and_pread() {
    let mut ring = ring();
    let path = c"Cargo.toml";
    push(&mut ring, |sqe| {
        sqe.prep_openat(
            rustix::fs::CWD.as_raw_fd(),
            path.as_ptr(),
            OFlags::RDONLY,
            0,
        );
    });

    let cqes = reap(&mut ring, 1);
    let fd = cqes[0].res;
    assert!(fd >= 0, "openat failed: {fd}");

    let mut buf = [0u8; 9];
    push(&mut ring, |sqe| {
        sqe.prep_read(fd, buf.as_mut_ptr(), buf.len() as u32, 0);
    });
    // reads may be short (miri does it on purpose)
    let n = reap(&mut ring, 1)[0].res;
    assert!(n > 0, "read failed: {n}");
    assert_eq!(&buf[..n as usize], &b"[package]"[..n as usize]);

    drop(unsafe { <OwnedFd as rustix::fd::FromRawFd>::from_raw_fd(fd) });
}

fn iov(buf: &mut [u8]) -> iovec {
    iovec {
        iov_base: buf.as_mut_ptr().cast(),
        iov_len: buf.len(),
    }
}

const EMPTY_IOV: iovec = iovec {
    iov_base: core::ptr::null_mut(),
    iov_len: 0,
};

#[test]
fn fixed_buffer_table() {
    let ring = ring();
    let mut a = vec![0u8; 64];
    let mut b = vec![0u8; 64];

    // nothing to update or unregister without a table
    assert_eq!(
        unsafe { ring.register_buffers_update(0, &[iov(&mut a)]) },
        Err(Errno::NXIO)
    );
    assert_eq!(ring.unregister_buffers(), Err(Errno::NXIO));

    ring.register_buffers_sparse(4).unwrap();
    assert_eq!(ring.register_buffers_sparse(4), Err(Errno::BUSY));

    assert_eq!(
        unsafe { ring.register_buffers_update(1, &[iov(&mut a), iov(&mut b)]) },
        Ok(2)
    );
    // clearing and replacing slots
    assert_eq!(
        unsafe { ring.register_buffers_update(1, &[EMPTY_IOV]) },
        Ok(1)
    );
    assert_eq!(
        unsafe { ring.register_buffers_update(2, &[iov(&mut a)]) },
        Ok(1)
    );

    // past the end of the table
    assert_eq!(
        unsafe { ring.register_buffers_update(3, &[iov(&mut a), iov(&mut b)]) },
        Err(Errno::INVAL)
    );

    ring.unregister_buffers().unwrap();
    assert_eq!(ring.unregister_buffers(), Err(Errno::NXIO));
}

#[test]
fn fixed_read_write() {
    let mut ring = ring();
    let (rx, tx) = pipe();
    ring.register_buffers_sparse(2).unwrap();

    // one raw pointer for both the registration and the ops
    let mut buf = vec![0u8; 64];
    let base = buf.as_mut_ptr();
    let iov = iovec {
        iov_base: base.cast(),
        iov_len: buf.len(),
    };
    assert_eq!(unsafe { ring.register_buffers_update(1, &[iov]) }, Ok(1));

    unsafe { base.add(8).copy_from(b"hello".as_ptr(), 5) };
    push(&mut ring, |sqe| {
        sqe.prep_write_fixed(tx.as_raw_fd(), unsafe { base.add(8) }, 5, u64::MAX, 1);
    });
    assert_eq!(reap(&mut ring, 1)[0].res, 5);

    // the last bytes of the buffer
    push(&mut ring, |sqe| {
        sqe.prep_read_fixed(rx.as_raw_fd(), unsafe { base.add(59) }, 5, u64::MAX, 1);
    });
    assert_eq!(reap(&mut ring, 1)[0].res, 5);
    assert_eq!(&buf[59..], b"hello");
}

#[test]
fn fixed_read_outside_buffer() {
    let mut ring = ring();
    let (rx, tx) = pipe();
    io::write(&tx, b"hello").unwrap();

    let mut buf = vec![0u8; 64];
    let base = buf.as_mut_ptr();
    let read = |ring: &mut IoUring, addr: *mut u8, len: u32, index: u16| {
        push(ring, |sqe| {
            sqe.prep_read_fixed(rx.as_raw_fd(), addr, len, u64::MAX, index);
        });
        reap(ring, 1)[0].res
    };

    // no table
    assert_eq!(read(&mut ring, base, 4, 0), err(Errno::FAULT));

    ring.register_buffers_sparse(2).unwrap();
    let iov = iovec {
        iov_base: unsafe { base.add(16) }.cast(),
        iov_len: 32,
    };
    assert_eq!(unsafe { ring.register_buffers_update(0, &[iov]) }, Ok(1));

    // empty slot, and past the end of the table
    assert_eq!(
        read(&mut ring, unsafe { base.add(16) }, 4, 1),
        err(Errno::FAULT)
    );
    assert_eq!(
        read(&mut ring, unsafe { base.add(16) }, 4, 2),
        err(Errno::FAULT)
    );
    // starts before, or ends after the registered range
    assert_eq!(
        read(&mut ring, unsafe { base.add(12) }, 8, 0),
        err(Errno::FAULT)
    );
    assert_eq!(
        read(&mut ring, unsafe { base.add(44) }, 8, 0),
        err(Errno::FAULT)
    );

    // nothing was read so far
    assert_eq!(read(&mut ring, unsafe { base.add(16) }, 32, 0), 5);
    assert_eq!(&buf[16..21], b"hello");
}

#[test]
fn fixed_buffer_table_limits() {
    let ring = ring();
    assert_eq!(ring.register_buffers_sparse(0), Err(Errno::INVAL));
    assert_eq!(
        ring.register_buffers_sparse((1 << 14) + 1),
        Err(Errno::INVAL)
    );
}

// Encodings of preps the fake doesn't run yet, checked field by field
// against liburing.

fn prepped(build: impl FnOnce(&mut Sqe)) -> io_uring_sqe {
    let mut sqe = Sqe(unsafe { std::mem::zeroed() });
    sqe.init();
    build(&mut sqe);
    sqe.0
}

#[test]
fn direct_preps_offset_the_slot() {
    let sqe = prepped(|sqe| {
        sqe.prep_accept_direct(3, ptr::null_mut(), ptr::null_mut(), SocketFlags::empty(), 4);
    });
    assert_eq!(
        unsafe { sqe.splice_fd_in_or_file_index_or_addr_len.file_index },
        5
    );

    // the alloc sentinel is passed through as is
    let sqe = prepped(|sqe| {
        sqe.prep_openat_direct(3, c"x".as_ptr(), OFlags::empty(), 0, FILE_INDEX_ALLOC);
    });
    assert_eq!(
        unsafe { sqe.splice_fd_in_or_file_index_or_addr_len.file_index },
        FILE_INDEX_ALLOC
    );
}

#[test]
fn multishot_accept_direct_sets_ioprio_and_alloc() {
    let sqe = prepped(|sqe| {
        sqe.prep_multishot_accept_direct(3, ptr::null_mut(), ptr::null_mut(), SocketFlags::CLOEXEC);
    });
    assert_eq!(sqe.opcode, IoringOp::Accept);
    assert_eq!(
        unsafe { sqe.ioprio.accept_flags },
        IoringAcceptFlags::MULTISHOT
    );
    assert_eq!(unsafe { sqe.op_flags.accept_flags }, SocketFlags::CLOEXEC);
    assert_eq!(
        unsafe { sqe.splice_fd_in_or_file_index_or_addr_len.file_index },
        FILE_INDEX_ALLOC
    );
}

#[test]
fn sendto_sets_the_destination() {
    let dest = SocketAddrStorage::zeroed();
    let dest = ptr::from_ref(&dest).cast::<SocketAddrOpaque>();
    let sqe = prepped(|sqe| sqe.prep_sendto(3, ptr::null(), 8, SendFlags::empty(), dest, 16));
    assert_eq!(sqe.opcode, IoringOp::Send);
    assert_eq!(
        unsafe { sqe.off_or_addr2.addr2 }.ptr,
        dest.cast_mut().cast()
    );
    assert_eq!(
        unsafe { sqe.splice_fd_in_or_file_index_or_addr_len.addr_len.addr_len },
        16
    );
}

#[test]
fn send_zc_fixed_keeps_zc_flags() {
    let sqe = prepped(|sqe| {
        sqe.prep_send_zc_fixed(
            3,
            ptr::null(),
            8,
            SendFlags::empty(),
            IoringSendFlags::POLL_FIRST,
            2,
        );
    });
    assert_eq!(sqe.opcode, IoringOp::SendZc);
    assert_eq!(
        unsafe { sqe.ioprio.send_flags },
        IoringSendFlags::POLL_FIRST | IoringSendFlags::FIXED_BUF
    );
    assert_eq!(unsafe { sqe.buf.buf_index }, 2);
}

#[test]
#[allow(
    clippy::unnecessary_cast,
    reason = "the bits are i16 on rustix's libc backend"
)]
fn poll_update_encoding() {
    let sqe = prepped(|sqe| {
        sqe.prep_poll_update(1, 2, PollFlags::IN, IoringPollFlags::UPDATE_EVENTS);
    });
    assert_eq!(sqe.opcode, IoringOp::PollRemove);
    assert_eq!(unsafe { sqe.addr_or_splice_off_in.splice_off_in }, 1);
    assert_eq!(unsafe { sqe.off_or_addr2.off }, 2);
    assert_eq!(
        unsafe { sqe.len.poll_flags },
        IoringPollFlags::UPDATE_EVENTS
    );
    assert_eq!(
        unsafe { sqe.op_flags.poll32_events },
        PollFlags::IN.bits() as u16 as u32
    );
}

#[test]
fn timeout_update_adds_the_update_flag() {
    let ts = Timespec {
        tv_sec: 1,
        tv_nsec: 0,
    };
    let sqe = prepped(|sqe| sqe.prep_timeout_update(&ts, 7, IoringTimeoutFlags::ABS));
    assert_eq!(sqe.opcode, IoringOp::TimeoutRemove);
    assert_eq!(unsafe { sqe.addr_or_splice_off_in.splice_off_in }, 7);
    assert_eq!(
        unsafe { sqe.off_or_addr2.addr2 }.ptr,
        ptr::from_ref(&ts).cast_mut().cast()
    );
    assert_eq!(
        unsafe { sqe.op_flags.timeout_flags },
        IoringTimeoutFlags::ABS | IoringTimeoutFlags::UPDATE
    );
}

#[test]
fn msg_ring_fd_encoding() {
    let sqe = prepped(|sqe| sqe.prep_msg_ring_fd_alloc(5, 2, 9, IoringMsgringFlags::empty()));
    assert_eq!(sqe.opcode, IoringOp::MsgRing);
    assert_eq!(sqe.fd, 5);
    assert_eq!(
        unsafe { sqe.addr_or_splice_off_in.msgring_cmd },
        IoringMsgringCmds::SendFd
    );
    assert_eq!(unsafe { sqe.addr3_or_cmd.addr3.addr3 }, 2);
    assert_eq!(unsafe { sqe.off_or_addr2.off }, 9);
    assert_eq!(
        unsafe { sqe.splice_fd_in_or_file_index_or_addr_len.file_index },
        FILE_INDEX_ALLOC
    );
}

#[test]
fn socket_encoding() {
    let sqe = prepped(|sqe| {
        sqe.prep_socket_direct_alloc(AddressFamily::INET, SocketType::STREAM, None, 0);
    });
    assert_eq!(sqe.opcode, IoringOp::Socket);
    assert_eq!(sqe.fd, i32::from(AddressFamily::INET.as_raw()));
    assert_eq!(unsafe { sqe.len.len }, 0);
    assert_eq!(
        unsafe { sqe.off_or_addr2.off },
        u64::from(SocketType::STREAM.as_raw())
    );
    assert_eq!(
        unsafe { sqe.splice_fd_in_or_file_index_or_addr_len.file_index },
        FILE_INDEX_ALLOC
    );
}

/// What a buffer-select read that fails after picking a buffer reports, and
/// whether the buffer was consumed: `(cqe flags, bid the next read picks)`.
/// Buffer 0 is unreadable memory, so the read fails with `EFAULT`.
#[cfg(not(any(miri, inel_fake)))]
fn fault_after_select(fd: &OwnedFd, offset: u64, flags: u16) -> (Completion, Completion) {
    use rustix::mm::{self, MapFlags, ProtFlags};

    use super::IoBufRing;

    let mut ring = ring();
    let bufs = IoBufRing::new(2);
    let mut good = [0u8; 64];
    // SAFETY: a fresh private mapping, unmapped below
    let bad =
        unsafe { mm::mmap_anonymous(ptr::null_mut(), 4096, ProtFlags::empty(), MapFlags::PRIVATE) }
            .unwrap();
    // SAFETY: the kernel only faults on `bad`, and `good` outlives the ring
    unsafe {
        bufs.add(0, bad.cast(), 64);
        bufs.add(1, good.as_mut_ptr(), 64);
        bufs.advance();
        ring.register_buf_ring(&bufs, 7, flags).unwrap();
    }

    let mut read = |user_data| {
        push(&mut ring, |sqe| {
            sqe.prep_read(fd.as_raw_fd(), ptr::null_mut(), 64, offset);
            sqe.buffer_select(7);
            sqe.user_data(user_data);
        });
        reap(&mut ring, 1).remove(0)
    };
    let failed = read(1);
    let next = read(2);
    // SAFETY: the ring is unregistered when dropped, nothing reads `bad` after
    unsafe {
        ring.unregister_buf_ring(7).unwrap();
        mm::munmap(bad, 4096).unwrap();
    }
    (failed, next)
}

/// A read that fails after picking a buffer only reports it when it consumed
/// it: a pollable fd puts the buffer back (it is picked again), while a regular
/// file commits the whole buffer when it picks it, so the failure carries the
/// bid (without `BUF_MORE`, even on an incremental ring) and the next read gets
/// the next buffer. Can't fault on the fake, so real kernel only.
#[test]
#[cfg(not(any(miri, inel_fake)))]
fn failed_select_read_reports_only_a_consumed_buffer() {
    use super::{IORING_CQE_F_BUF_MORE, IOU_PBUF_RING_INC};

    let bid = |cqe: &Completion| {
        cqe.flags
            .contains(IoringCqeFlags::BUFFER)
            .then_some((cqe.flags.bits() >> IORING_CQE_BUFFER_SHIFT) as u16)
    };
    let buf_more = |cqe: &Completion| cqe.flags.bits() & IORING_CQE_F_BUF_MORE != 0;

    let (rx, tx) = pipe();
    let file = rustix::fs::memfd_create("select", rustix::fs::MemfdFlags::empty()).unwrap();
    io::write(&file, &[1; 256]).unwrap();

    for flags in [0, IOU_PBUF_RING_INC] {
        io::write(&tx, &[1; 256]).unwrap();
        let (failed, next) = fault_after_select(&rx, u64::MAX, flags);
        assert_eq!(failed.res, err(Errno::FAULT));
        assert_eq!(bid(&failed), None);
        // buffer 0 is still at the head
        assert_eq!(next.res, err(Errno::FAULT));
        assert_eq!(bid(&next), None);

        let (failed, next) = fault_after_select(&file, 0, flags);
        assert_eq!(failed.res, err(Errno::FAULT));
        assert_eq!(bid(&failed), Some(0));
        assert!(!buf_more(&failed));
        // buffer 0 was consumed
        assert_eq!(next.res, 64);
        assert_eq!(bid(&next), Some(1));
    }
}
