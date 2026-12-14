#[cfg(debug_assertions)]
use std::{
    num::NonZeroU32,
    sync::atomic::{AtomicU32, Ordering},
};

use crate::managed::UringProxy;

#[cfg(debug_assertions)]
static URING_ID_COUNTER: AtomicU32 = AtomicU32::new(1);

/// Identifies a [`Uring`], to check in debug builds that ops only use resources (like
/// direct descriptors) of the ring they run on.
///
/// Zero sized in release builds, where all ids compare equal and getting one is free.
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub struct UringId {
    #[cfg(debug_assertions)]
    id: NonZeroU32,
}

impl UringId {
    #[cfg_attr(
        not(debug_assertions),
        allow(clippy::missing_const_for_fn, reason = "only const in release")
    )]
    pub fn new() -> Self {
        Self {
            #[cfg(debug_assertions)]
            id: NonZeroU32::new(URING_ID_COUNTER.fetch_add(1, Ordering::Relaxed)).unwrap(),
        }
    }

    /// The id of the ring behind `uring`. Doesn't touch the ring in release builds.
    #[cfg_attr(
        not(debug_assertions),
        allow(clippy::missing_const_for_fn, reason = "only const in release")
    )]
    pub fn of<U: UringProxy>(uring: &U) -> Self {
        #[cfg(debug_assertions)]
        return uring.with(|uring| uring.uid());
        #[cfg(not(debug_assertions))]
        {
            let _ = uring;
            Self {}
        }
    }
}
