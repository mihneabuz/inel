use std::rc::Rc;

use rustix::io::Errno;

use crate::{
    managed::{Uring, id::UringId, uring::DeadList},
    utils::BufBlock,
};

mod private {
    pub trait Sealed {}
}

/// Whether a pool's memory is also registered in the fixed buffer table, so its
/// buffers can be used by fixed ops: [`UnFixed`] or [`Fixed`].
///
/// Sealed, since fixed ops trust the slot a [`Fixed`] carries.
pub trait Fix: private::Sealed + Copy + Unpin {
    type Reg;

    fn from_reg(reg: &Self::Reg) -> Self;
    fn from_fixed_slot(slot: Option<u16>) -> Self;
    fn matches(reg: &Self::Reg, uid: UringId) -> bool;

    /// Registers `block` in a slot of the fixed buffer table, if the pool is
    /// [`Fixed`]. Returns `None` for an [`UnFixed`] pool.
    ///
    /// # Safety
    /// `block` must outlive the returned slot and every op using it, see
    /// [`Uring::register_fixed`].
    unsafe fn register(uring: &mut Uring, block: &BufBlock) -> Result<Option<FixedSlot>, Errno>;
}

/// The pool is not registered, its buffers only work with regular ops.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
pub struct UnFixed;

impl private::Sealed for UnFixed {}

impl Fix for UnFixed {
    type Reg = ();

    fn from_reg(_reg: &Self::Reg) -> Self {
        Self
    }

    fn from_fixed_slot(_slot: Option<u16>) -> Self {
        Self
    }

    fn matches(_reg: &(), _uid: UringId) -> bool {
        true
    }

    unsafe fn register(_: &mut Uring, _: &BufBlock) -> Result<Option<FixedSlot>, Errno> {
        Ok(None)
    }
}

/// The pool is registered in the fixed buffer table slot it holds, so its
/// buffers also work with fixed ops.
///
/// Only the crate creates these, so the slot is always the pool's.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Fixed(u16);

impl private::Sealed for Fixed {}

impl Fixed {
    pub(crate) const fn slot(self) -> u16 {
        self.0
    }
}

/// A taken slot of the fixed buffer table, queued on the dead list to be cleared
/// and freed when dropped.
#[derive(Debug)]
pub struct FixedSlot {
    slot: u16,
    uid: UringId,
    dead: Rc<DeadList>,
}

impl FixedSlot {
    pub(crate) const fn new(slot: u16, dead: Rc<DeadList>, uid: UringId) -> Self {
        Self { slot, uid, dead }
    }

    pub(crate) const fn slot(&self) -> u16 {
        self.slot
    }
}

impl Drop for FixedSlot {
    fn drop(&mut self) {
        self.dead.add_fixed_slot(self.slot);
    }
}

impl Fix for Fixed {
    type Reg = FixedSlot;

    fn from_reg(reg: &Self::Reg) -> Self {
        Self(reg.slot)
    }

    fn from_fixed_slot(slot: Option<u16>) -> Self {
        Self(slot.expect("fixed slot missing"))
    }

    fn matches(reg: &FixedSlot, uid: UringId) -> bool {
        reg.uid == uid
    }

    unsafe fn register(uring: &mut Uring, block: &BufBlock) -> Result<Option<FixedSlot>, Errno> {
        // SAFETY: the caller keeps `block` alive as long as the slot
        unsafe { uring.register_fixed(block) }.map(Some)
    }
}

/// Whether a select pool puts its buffers back in the ring in id order:
/// [`UnOrdered`] or [`Ordered`].
///
/// An ordered ring always holds consecutive ids, which bundle ops rely on to
/// know which buffers they got. The cost is that a buffer held for long holds
/// back every buffer returned after it, so the ring can run dry while most
/// buffers are free.
pub trait Order: private::Sealed + Copy + Unpin {
    const ORDERED: bool;
}

/// Buffers go back in the ring as soon as they are dropped.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
pub struct UnOrdered;

impl private::Sealed for UnOrdered {}

impl Order for UnOrdered {
    const ORDERED: bool = false;
}

/// Buffers go back in the ring in id order, so bundle ops can be used.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
pub struct Ordered;

impl private::Sealed for Ordered {}

impl Order for Ordered {
    const ORDERED: bool = true;
}
