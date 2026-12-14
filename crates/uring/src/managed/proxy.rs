use core::task::Waker;
use std::{cell::RefCell, rc::Rc};

use crate::managed::{
    Uring,
    cancellation::Cancellation,
    completion::CompletionResult,
    key::Key,
    submission::{MultiOp, SingleOp},
};

/// Provides access to a [`Uring`].
///
/// This trait makes it possible to define types which are generic over the way they
/// obtain access to a [`Uring`], allowing for it to be stored in a thread local or
/// an [`std::rc::Rc`], or just using it by reference.
///
/// # Safety
///
/// Every call to [`Self::with`], on this proxy or any of its clones, must pass `f`
/// the same [`Uring`].
pub unsafe trait UringProxy: Clone {
    /// Runs `f` on the proxied [`Uring`].
    fn with<F, T>(&self, f: F) -> T
    where
        F: FnOnce(&mut Uring) -> T;

    /// Returns true if there are no more in-flight ops.
    fn is_done(&self) -> bool {
        self.with(|uring| uring.is_done())
    }

    /// Submits any pending ops and reaps completions.
    fn wait(&self) {
        self.with(|uring| uring.wait());
    }

    /// Attempts to cancel all in-flight ops and shut down the ring.
    fn shutdown(&self) {
        self.with(|uring| uring.shutdown());
    }
}

// SAFETY: every clone shares the same `Uring` through the `Rc`
unsafe impl UringProxy for Rc<RefCell<Uring>> {
    fn with<F, T>(&self, f: F) -> T
    where
        F: FnOnce(&mut Uring) -> T,
    {
        f(&mut self.borrow_mut())
    }
}

/// Extension trait containing crate-private functions used by managed types.
pub trait UringProxyExt: UringProxy {
    /// Submits a single-shot `op`, returning a `Key` for the completion entry.
    fn submit<O: SingleOp<Self>>(&self, op: &mut O, waker: Waker) -> Key {
        self.with(|uring| uring.submit::<Self, _>(op, waker))
    }

    /// Submits a multi-shot `op`, returning a `Key` for the completion entry.
    fn submit_multi<O: MultiOp<Self>>(&self, op: &mut O, waker: Waker) -> Key {
        self.with(|uring| uring.submit_multi::<Self, _>(op, waker))
    }

    /// Cancels an `op` identified by `key`.
    fn cancel(&self, key: &Key, handle: Cancellation, entry: bool) {
        self.with(|uring| uring.cancel(key, handle, entry))
    }

    /// Updates the waker for an `op` identified by `key`.
    fn update(&self, key: &Key, waker: &Waker) {
        self.with(|uring| uring.update(key, waker))
    }

    /// Pops the next result identified by `key`.
    fn result(&self, key: &Key) -> Option<CompletionResult> {
        self.with(|uring| uring.result(key))
    }
}

impl<U: UringProxy> UringProxyExt for U {}
