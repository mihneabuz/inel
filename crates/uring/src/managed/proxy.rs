use std::{cell::RefCell, rc::Rc};

use crate::managed::Uring;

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

    /// Submits any pending ops and reaps completions.
    fn wait(&self) {
        self.with(|uring| uring.wait());
    }

    /// Attempts to cancel all in-flight ops and shut down the ring.
    fn shutdown(&self) {
        self.with(|uring| uring.shutdown());
    }

    /// Returns true if there are no more in-flight ops.
    fn is_done(&self) -> bool {
        self.with(|uring| uring.is_done())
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
