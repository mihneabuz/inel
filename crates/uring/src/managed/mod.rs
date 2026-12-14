mod buffer;
mod cancellation;
mod completion;
mod fd;
mod group;
mod key;
mod ops;
mod proxy;
mod submission;

mod uring;

pub use buffer::{Accumulating, IoBuf, IoBufExt, IoBufFixed, IoBufMut, View};
pub use cancellation::Cancellation;
pub use completion::CompletionResult;
pub use fd::{DirectFd, IoSrc, RawSrc, UringFd};
pub use group::{
    FixedBuf, FixedPool, RecycleEpoch, RecycledSince, SelectBuf, SelectPool, TakeFixedBuf,
};
pub use key::Hints;
pub use ops::{
    At, Current, Offset, Open, OpenDirect, Read, ReadFixed, ReadSelect, ReadSelectMulti, Write,
    WriteFixed,
};
pub use proxy::UringProxy;
pub(crate) use proxy::UringProxyExt;
pub use submission::{AnyRing, MultiOp, Op, SingleOp, Submission};
pub use uring::{Uring, UringId, UringOptions};

#[cfg(test)]
mod tests;
