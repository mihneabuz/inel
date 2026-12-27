use core::{
    mem::MaybeUninit,
    pin::Pin,
    ptr, slice,
    task::{Context, Poll},
};
use std::{
    cell::Cell,
    marker::PhantomData,
    mem::ManuallyDrop,
    num::NonZeroU16,
    ops::{Deref, DerefMut},
    ptr::NonNull,
    rc::Rc,
};

use allocator_api2::alloc::{Allocator, Global};
use rustix::{io::Errno, io_uring::iovec};

use crate::{
    managed::{
        Uring, UringProxy,
        cancellation::{Cancellation, RawCancel},
        completion::CompResult,
        id::UringId,
        key::Hints,
        uring::DeadList,
    },
    sys::{IOU_PBUF_RING_INC, IoBufRing, IoUring},
    utils::{BitSet, BufBlock, EpochSignal, FreeListBlock, Handle, HandleDrop, Owner, Slab, Slots},
};




