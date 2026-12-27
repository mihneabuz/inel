mod pool;
mod select;
mod variants;

pub use pool::{BufOptions, FixedBuf, GroupBuf, GroupPool, TakeGroupBuf};
pub use select::{RecycleEpoch, RecycledSince, SelectBuf, SelectBundle, SelectOptions, SelectPool};
pub use variants::{Fix, Fixed, Order, Ordered, UnFixed, UnOrdered};

pub(crate) use select::{BufRingConfig, BufRingGroup};
pub(crate) use variants::FixedSlot;

use std::{num::NonZeroU16, ptr, rc::Rc};

use rustix::{io::Errno, io_uring::iovec};

use crate::{
    managed::{completion::CompResult, id::UringId, key::Hints, uring::DeadList},
    sys::IoUring,
    utils::{BufBlock, Handle, Owner, Slab, Slots},
};

/// Registry of active buffer groups and fixed buffer slots.
///
/// Handles registering and unregistering these resources with the kernel
///
/// For buffer groups, the slab is keyed by the gid and contains the [`Owner`] handle,
/// while users will get a regular [`Handle`]. While any user handles are still alive,
/// trying to remove the buffer group from the manager will panic, and dropping the
/// manager will leak the groups.
///
/// For fixed slots, we only use a slot allocator to keep track of used ids.
pub(crate) struct BufManager {
    groups: Slab<Owner<BufRingGroup>>,
    fixed: Slots,
}

impl BufManager {
    /// `fixed_max` is the size of the fixed buffer table registered on the ring.
    pub const fn new(fixed_max: u32) -> Self {
        Self {
            groups: Slab::new(),
            fixed: Slots::with_max(fixed_max as u16),
        }
    }

    const fn slot_from_gid(gid: NonZeroU16) -> u32 {
        gid.get() as u32 - 1
    }

    fn gid_from_slot(slot: u32) -> Option<NonZeroU16> {
        u16::try_from(slot + 1).ok().and_then(NonZeroU16::new)
    }

    /// Takes a free slot of the fixed buffer table and registers `block` in it
    /// as one buffer. When the returned [`FixedSlot`] drops, the slot is pushed
    /// to the `dead` list, and can be cleared and freed with
    /// [`Self::unregister_fixed_slot`].
    ///
    /// Fails with `EINVAL` if `block` is above 1 GiB, `ENXIO` if there is no
    /// free slot, or with whatever the kernel returns when registering.
    ///
    /// # Safety
    /// `block` must outlive the returned slot and every op using it, e.g. by
    /// going in the same group, which frees the memory only after the slot and
    /// every buffer (and so every op using one) are gone.
    pub unsafe fn register_fixed(
        &mut self,
        block: &BufBlock,
        ring: &IoUring,
        dead: &Rc<DeadList>,
        uid: UringId,
    ) -> Result<FixedSlot, Errno> {
        // the kernel rejects larger buffers, with a misleading EFAULT
        if block.len() > 1 << 30 {
            return Err(Errno::INVAL);
        }

        let slot = self.fixed.get().ok_or(Errno::NXIO)?;

        // built first, so the slot is queued to be released if registering fails
        let reg = FixedSlot::new(slot, dead.clone(), uid);

        let iov = iovec {
            iov_base: block.as_ptr().as_ptr().cast(),
            iov_len: block.len(),
        };

        // SAFETY: the caller keeps the memory alive as long as the slot. The
        // slot is cleared once the `FixedSlot` drops, and until then nothing
        // else is registered in it.
        unsafe {
            let _ = ring.register_buffers_update(slot as u32, &[iov])?;
        }

        Ok(reg)
    }

    /// Clears fixed buffer `slot` and frees it for another pool.
    ///
    /// This should only be called after the slot is posted to the dead list which was
    /// passed in to [`Self::register_fixed`].
    pub fn unregister_fixed_slot(&mut self, slot: u16, ring: &IoUring) {
        const EMPTY: iovec = iovec {
            iov_base: ptr::null_mut(),
            iov_len: 0,
        };

        // SAFETY: an empty entry references no memory
        unsafe {
            let _ = ring.register_buffers_update(slot as u32, &[EMPTY]);
        }

        self.fixed.release(slot);
    }

    /// Creates a buffer ring over the buffers of `block` as a new group, and
    /// registers it in `ring`. When all user handles are dropped, the gid is
    /// pushed to the `dead` list, and the group can be unregistered and freed
    /// with [`Self::remove_select_pool`].
    ///
    /// `block` must have at most 32768 buffers, and `fixed` must have `block`
    /// registered in it.
    ///
    /// Fails with `ENXIO` if all 65535 gids are in use, or with whatever the
    /// kernel returns when registering.
    pub fn make_buf_ring(
        &mut self,
        block: BufBlock,
        fixed: Option<FixedSlot>,
        config: BufRingConfig,
        ring: &IoUring,
        dead: &Rc<DeadList>,
        uid: UringId,
    ) -> Result<Handle<BufRingGroup>, Errno> {
        if block.count() > 1 << 15 {
            return Err(Errno::INVAL);
        }

        let entry = self.groups.vacant_entry();

        let gid = Self::gid_from_slot(entry.key()).ok_or(Errno::NXIO)?;
        let group = BufRingGroup::new(uid, gid, block, dead, fixed, config);

        // SAFETY: the ring lives in the group, which stays registered until
        // `remove_select_pool` unregisters it, before freeing it
        unsafe {
            ring.register_buf_ring(group.ring(), gid.get(), config.flags())?;
        }

        Ok(entry.insert(Owner::new(group)).new_handle())
    }

    /// Attempts to remove and unregister the buffer group with `gid`.
    ///
    /// This should only be called after the `gid` is posted to the dead list which was
    /// passed in to [`Self::make_buf_ring`].
    ///
    /// Panics if the buffer groups still has user handles alive.
    pub fn remove_buf_ring(&mut self, gid: NonZeroU16, ring: &IoUring) {
        let group = self
            .groups
            .remove(Self::slot_from_gid(gid))
            .into_inner()
            .expect("removed buffer group with active handles");

        let _ = unsafe { ring.unregister_buf_ring(gid.get()) };

        drop(group);
    }

    pub fn hinted_group(&mut self, hints: &Hints) -> Option<&mut Owner<BufRingGroup>> {
        hints
            .used_group()
            .and_then(|gid| self.groups.get_mut(Self::slot_from_gid(gid)))
    }

    /// Keeps track of the current buffer for incremental select ops.
    /// Returns the start offset of the buffer for the current completion.
    pub fn handle_incremental(&mut self, hints: &Hints, res: &CompResult) -> Option<u32> {
        self.hinted_group(hints)
            .and_then(|group| group.handle_incremental(res))
    }

    /// Puts the buffers of a result nobody will read back in the ring: every
    /// buffer it spans, which is more than one only for a bundle.
    #[cold]
    pub fn handle_lost(&mut self, hints: &Hints, res: &CompResult) {
        if let Some(group) = self.hinted_group(hints) {
            group.handle_lost(res);
        }
    }
}
