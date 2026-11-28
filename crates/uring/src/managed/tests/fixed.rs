use std::{pin::pin, ptr::NonNull};

use rustix::io::Errno;

use crate::managed::{
    Op, Uring, UringProxyExt,
    group::FixedSlot,
    tests::{Nop, TestRing, block_on},
};

fn register(ring: &TestRing, buf: &mut [u8]) -> Result<FixedSlot, Errno> {
    // SAFETY: every test drops its slots (or the ring) before the buffer
    let len = buf.len();
    unsafe { ring.register_fixed(NonNull::from(buf).cast(), len) }
}

#[test]
fn no_table_by_default() {
    let ring = TestRing::new();
    let mut buf = [0u8; 64];
    assert_eq!(register(&ring, &mut buf).err(), Some(Errno::NXIO));
}

#[test]
fn table_too_large() {
    assert_eq!(
        Uring::options()
            .with_fixed_buffers((1 << 14) + 1)
            .build()
            .err(),
        Some(Errno::INVAL)
    );
}

#[test]
fn fills_every_slot() {
    let ring = TestRing::with_fixed_buffers(2);
    let (mut a, mut b, mut c) = ([0u8; 64], [0u8; 64], [0u8; 64]);

    let a = register(&ring, &mut a).unwrap();
    let b = register(&ring, &mut b).unwrap();
    assert_ne!(a.index(), b.index());
    assert!(a.index() < 2 && b.index() < 2);

    assert_eq!(register(&ring, &mut c).err(), Some(Errno::NOBUFS));
}

#[test]
fn dropped_slot_is_reused() {
    let ring = TestRing::with_fixed_buffers(1);
    let (mut a, mut b) = ([0u8; 64], [0u8; 64]);

    let slot = register(&ring, &mut a).unwrap();
    assert_eq!(slot.index(), 0);
    drop(slot);

    let slot = register(&ring, &mut b).unwrap();
    assert_eq!(slot.index(), 0);
    drop(slot);

    // and through `wait` too
    block_on(&ring, pin!(Nop.run_on(ring.clone())));
    assert_eq!(register(&ring, &mut a).unwrap().index(), 0);
}

#[test]
fn rejects_oversized_buffer() {
    let ring = TestRing::with_fixed_buffers(1);
    let mut buf = [0u8; 64];
    // SAFETY: the kernel rejects it before touching the memory
    let res = unsafe { ring.register_fixed(NonNull::from(&mut buf).cast(), (1 << 30) + 1) };
    assert_eq!(res.err(), Some(Errno::FAULT));

    // the slot is still free
    assert_eq!(register(&ring, &mut buf).unwrap().index(), 0);
}

#[test]
fn ring_drop_with_live_slots() {
    let mut buf = [0u8; 64];
    let ring = TestRing::with_fixed_buffers(1);
    let slot = register(&ring, &mut buf).unwrap();
    drop(ring);
    drop(slot);
}
