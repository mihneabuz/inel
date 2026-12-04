use std::num::NonZeroU16;

/// The id of a buffer group, used in a select op SQE.
#[repr(transparent)]
#[derive(Copy, Clone, PartialEq, Eq, Debug)]
pub struct BufGroupId(NonZeroU16);

impl BufGroupId {
    /// The id the kernel uses, or `None` for 0, which means "no group".
    pub const fn from_raw(raw: u16) -> Option<Self> {
        match NonZeroU16::new(raw) {
            Some(raw) => Some(Self(raw)),
            None => None,
        }
    }

    /// The id as the kernel sees it, in SQEs and when registering the ring.
    pub const fn as_raw(self) -> u16 {
        self.0.get()
    }

    /// The id of the group stored in slab slot `slot`, which is `slot + 1`.
    /// `None` if that does not fit a `u16`.
    pub const fn from_slot(slot: u32) -> Option<Self> {
        if slot + 1 > u16::MAX as u32 {
            return None;
        }

        // SAFETY: slot + 1 is > 0 and in bounds
        Some(unsafe { Self(NonZeroU16::new_unchecked(slot as u16 + 1)) })
    }

    /// The slab slot the group is stored in. Inverse of [`Self::from_slot`].
    pub const fn as_slot(self) -> u32 {
        self.as_raw() as u32 - 1
    }
}

/// The id of a buffer within its group, as the kernel reports it in a CQE.
#[repr(transparent)]
#[derive(Copy, Clone, PartialEq, Eq, Debug)]
pub struct BufId(u16);

impl BufId {
    pub const fn from_raw(raw: u16) -> Self {
        Self(raw)
    }

    pub const fn as_raw(self) -> u16 {
        self.0
    }
}

/// The id of a fixed buffer, used in a fixed op SQE.
#[repr(transparent)]
#[derive(Copy, Clone, PartialEq, Eq, Debug)]
pub struct FixedBufId(u16);

impl FixedBufId {
    pub const fn from_raw(raw: u16) -> Self {
        Self(raw)
    }

    pub const fn as_raw(&self) -> u16 {
        self.0
    }
}

