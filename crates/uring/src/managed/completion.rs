use core::task::Waker;

use rustix::io_uring::*;

use crate::{
    managed::{cancellation::Cancellation, key::Key},
    sys::{Cqe, IORING_CQE_F_BUF_MORE},
    utils::{Deque, UnsafeSlab},
};

/// Decodes a CQE.
///
/// Returns `None` if the source SQE was marked as detached, otherwise returns a pair
/// of [`Key`], which can be used to identify the SQE, and [`CompletionResult`] which
/// contains the actual result and flags from `cqe`.
pub const fn parse_cqe(cqe: &Cqe) -> Option<(Key, CompResult)> {
    let key = Key::from_raw(cqe.user_data());
    if key.should_ignore() {
        return None;
    }

    let result = CompResult {
        res: cqe.result(),
        flags: cqe.flags(),
        offset: 0,
    };

    Some((key, result))
}

/// The results of a CQE.
///
/// It contains the return value and flags of a CQE, with some helpers for reading them.
#[derive(Clone, Copy)]
pub struct CompResult {
    res: i32,
    flags: IoringCqeFlags,
    offset: u32,
}

impl CompResult {
    /// The raw i32 result of the CQE.
    pub const fn result(&self) -> i32 {
        self.res
    }

    /// Returns true if the CQE is not the last one.
    pub const fn has_more(&self) -> bool {
        self.flags.contains(IoringCqeFlags::MORE)
    }

    /// Returns true if the CQE is a notification.
    pub const fn is_notif(&self) -> bool {
        self.flags.contains(IoringCqeFlags::NOTIF)
    }

    /// Returns true if the CQE contains an incremental select buffer completion,
    /// and the contained buffer id will be reused by the next completion.
    pub const fn has_buf_more(&self) -> bool {
        self.flags.bits() & IORING_CQE_F_BUF_MORE != 0
    }

    /// Returns the buffer id associated with this completion.
    pub fn buffer_id(&self) -> Option<u16> {
        self.flags
            .contains(IoringCqeFlags::BUFFER)
            .then_some((self.flags.bits() >> IORING_CQE_BUFFER_SHIFT) as u16)
    }

    /// The offset of the data in the buffer, for incremental buffer groups.
    pub const fn offset(&self) -> u32 {
        self.offset
    }

    pub const fn set_offset(&mut self, off: u32) {
        self.offset = off;
    }

    #[cfg(test)]
    pub const fn raw(res: i32, flags: IoringCqeFlags) -> Self {
        Self {
            res,
            flags,
            offset: 0,
        }
    }
}

#[derive(Clone, Copy)]
pub struct CompExtra {}

impl CompExtra {
    pub const fn empty() -> Self {
        Self {}
    }
}

/// The slab keeping the completion states.
///
/// Contains the state machine for each SQE which is currently active in the kernel.
/// When creating a new entry, the user must know if that SQE will post exactly one or
/// multiple CQEs, and call the corresponding method, [`Self::insert_single`] or
/// [`Self::insert_multi`] respectively.
///
/// Uses an [`UnsafeSlab`] because it does not add any tracking state to the entries,
/// meaning we can keep them at 32 bytes size.
pub struct Completions {
    slab: UnsafeSlab<CompletionHandler>,
}

impl Completions {
    /// Create a new completions slab with initial `capacity`.
    pub fn with_capacity(capacity: u32) -> Self {
        Self {
            slab: UnsafeSlab::with_capacity(capacity),
        }
    }

    /// Returns true if there are no active entries in the slab.
    pub const fn is_empty(&self) -> bool {
        self.slab.len() == 0
    }

    /// Registers the single-shot op prepared in `sqe` and sets its `user_data`.
    /// Must be called after prep, so the key records the buffer group the SQE selects from.
    ///
    /// It's for a single result, or a result followed by a notification, but it's safe
    /// with any number of CQEs: a second result before the first is taken is handled
    /// like a lost result.
    pub fn insert_single(&mut self, waker: Waker) -> Key {
        self.insert(CompletionHandler::new_single(waker))
    }

    /// Registers the multi-shot op prepared in `sqe` and sets its `user_data`.
    /// Must be called after prep, so the key records the buffer group the SQE selects from.
    ///
    /// Unlike [`Self::insert_single`], it keeps every result.
    pub fn insert_multi(&mut self, waker: Waker) -> Key {
        self.insert(CompletionHandler::new_multi(waker))
    }

    fn insert(&mut self, handler: CompletionHandler) -> Key {
        Key::from_slot(self.slab.insert(handler))
    }

    fn with_completion<T, F>(&mut self, key: &Key, fun: F) -> T
    where
        F: FnOnce(&mut CompletionHandler) -> T,
    {
        // TODO: this is not technically safe, since it relies on the fact that key
        // is not used after the completion handler has been removed, which is not
        // guaranteed today by the unsafe boundaries. We would have to either add
        // the explitic contract somwhere or move to a safer design where keys are
        // passed by value.
        let completion = unsafe { self.slab.get_mut(key.as_slot()) };
        let value = fun(completion);
        if completion.is_finished() {
            unsafe { self.slab.remove(key.as_slot()) };
        }
        value
    }

    /// Push a new `result` to the entry identified by `key`.
    /// Returns whether the result was stored for the op.
    pub fn notify(&mut self, key: &Key, result: CompResult, extra: CompExtra) -> bool {
        self.with_completion(key, move |comp| comp.try_notify(result, extra))
    }

    /// Attempt to cancel the entry identified by `key`.
    /// Results that were posted but never read are passed to `unread`.
    /// Returns whether the initial SQE is still active in the kernel.
    pub fn cancel<F>(&mut self, key: &Key, handle: Cancellation, unread: F) -> bool
    where
        F: FnMut(CompResult),
    {
        self.with_completion(key, move |comp| comp.try_cancel(handle, unread))
    }

    /// Update the `waker` of the entry identified by `key`.
    pub fn update(&mut self, key: &Key, waker: &Waker) {
        self.with_completion(key, move |comp| comp.update_waker(waker));
    }

    /// Pop the next result of the entry identified by `key`.
    pub fn result(&mut self, key: &Key) -> Option<(CompResult, CompExtra)> {
        self.with_completion(key, move |comp| comp.take_result())
    }
}

/// The state machine of an active SQE.
///
/// The initial state is different based on how the handler was created:
/// - [`Self::new_single`], single-shot -> [`Self::Single`]
/// - [`Self::new_multi`], multi-shot -> [`Self::Multi`]
///
/// The [`Self::Single`] uses a single [`Option`] to keep its result, while the
/// [`Self::Multi`] has a queue of results to maintain a fifo order.
///
/// A single-shot op may also post a notification after its result (zero-copy sends).
/// If the result wasn't taken yet, the notification is merged into it, so it reads as
/// final. Otherwise the result was taken with `F_MORE`, and the handler moves to
/// [`Self::Cancelled`] until the notification arrives.
///
/// `(Single | Multi)` -> `[Cancelled]` -> `Finished`
///
/// Once an entry reaches the [`Self::Finished`] state, it is cleaned up by the slab.
enum CompletionHandler {
    Single {
        waker: Waker,
        slot: Option<CompResult>,
    },
    Multi {
        waker: Waker,
        queue: Deque<(CompResult, CompExtra)>,
    },
    Cancelled {
        handle: Cancellation,
    },
    Finished,
}

impl CompletionHandler {
    /// Create a new handler for a single-shot op.
    const fn new_single(waker: Waker) -> Self {
        Self::Single { waker, slot: None }
    }

    /// Create a new handler for a multi-shot op.
    const fn new_multi(waker: Waker) -> Self {
        Self::Multi {
            waker,
            queue: Deque::new(),
        }
    }

    /// Push a new `result` to the handler.
    /// Returns whether the result was stored.
    fn try_notify(&mut self, result: CompResult, extra: CompExtra) -> bool {
        match self {
            Self::Single { waker, slot } => {
                if let Some(first) = slot {
                    if result.is_notif() {
                        first.flags = result.flags;
                        return true;
                    } else {
                        debug_assert!(false, "Single-shot op posted a second result");
                        return false;
                    }
                }

                waker.wake_by_ref();
                *slot = Some(result);
                true
            }
            Self::Multi { waker, queue } => {
                waker.wake_by_ref();
                queue.push((result, extra));
                true
            }
            Self::Cancelled { handle } => {
                // a multishot op can keep posting until its final CQE
                if !result.has_more() {
                    unsafe { handle.drop_by_ref() };
                    *self = Self::Finished;
                }
                false
            }
            _ => unreachable!("Cannot post result in this state"),
        }
    }

    /// Try to move a handler to the cancelled state.
    /// Returns false if the handler was already completed by having its final
    /// result, in which case it is also moved to the finished state.
    fn try_cancel<F>(&mut self, handle: Cancellation, mut unread: F) -> bool
    where
        F: FnMut(CompResult),
    {
        match self {
            Self::Single { slot, .. } => match slot.take() {
                Some(result) => {
                    unread(result);
                    if result.has_more() {
                        *self = Self::Cancelled { handle };
                    } else {
                        handle.drop_raw();
                        *self = Self::Finished;
                    }
                    false
                }
                None => {
                    *self = Self::Cancelled { handle };
                    true
                }
            },
            Self::Multi { queue, .. } => {
                let mut done = false;

                while let Some(result) = queue.pop() {
                    done |= !result.0.has_more();
                    unread(result.0);
                }

                if done {
                    handle.drop_raw();
                    *self = Self::Finished;
                    false
                } else {
                    *self = Self::Cancelled { handle };
                    true
                }
            }
            _ => unreachable!("Cannot cancel in this state"),
        }
    }

    /// Pop the next result from the handler.
    /// If it is the last one, also moves the handler to the finished state.
    fn take_result(&mut self) -> Option<(CompResult, CompExtra)> {
        let res = match self {
            Self::Single { slot, .. } => slot.take().map(|res| (res, CompExtra::empty())),
            Self::Multi { queue, .. } => queue.pop(),
            _ => unreachable!("Cannot get result from this state"),
        };

        if res.is_some_and(|res| !res.0.has_more()) {
            *self = Self::Finished;
        }

        res
    }

    /// Update the waker of an active handler.
    fn update_waker(&mut self, new_waker: &Waker) {
        match self {
            Self::Single { waker, .. } | Self::Multi { waker, .. } => {
                if !waker.will_wake(new_waker) {
                    *waker = new_waker.clone();
                }
            }
            _ => unreachable!("Cannot update waker in this state"),
        }
    }

    /// Returns whether the handler is in the finished state.
    const fn is_finished(&self) -> bool {
        matches!(self, Self::Finished)
    }
}
