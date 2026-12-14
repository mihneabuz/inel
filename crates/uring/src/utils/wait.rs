use core::{
    cell::{Cell, RefCell},
    task::{Context, Poll, Waker},
};

use crate::utils::Slab;

const NONE: u32 = u32::MAX;

enum State<T> {
    Waiting(Waker),
    Ready(T),
}

struct Waiter<T> {
    state: State<T>,
    prev: u32,
    next: u32,
}

/// A FIFO of tasks waiting for a `T`, which is handed to the oldest one
/// directly rather than raced for, so a woken task can't miss it.
///
/// Waiters are a doubly linked list threaded through a slab, so one can leave
/// the middle of the queue (its future was dropped) in O(1). Nothing is
/// allocated until the first task waits.
pub struct WaitQueue<T> {
    waiters: Slab<Waiter<T>>,
    head: u32,
    tail: u32,
}

impl<T> WaitQueue<T> {
    pub const fn new() -> Self {
        Self {
            waiters: Slab::new(),
            head: NONE,
            tail: NONE,
        }
    }

    #[cfg(test)]
    const fn is_empty(&self) -> bool {
        self.head == NONE
    }

    /// Queues a task at the back, returning its key.
    pub fn register(&mut self, waker: Waker) -> u32 {
        let key = self.waiters.insert(Waiter {
            state: State::Waiting(waker),
            prev: self.tail,
            next: NONE,
        });

        match self.link(self.tail) {
            Some(tail) => tail.next = key,
            None => self.head = key,
        }

        self.tail = key;
        key
    }

    /// Takes the value handed to waiter `key`, which then stops existing, or
    /// stores `waker` to be woken with if it is still waiting.
    pub fn poll(&mut self, key: u32, waker: &Waker) -> Option<T> {
        let waiter = self.waiters.get_mut(key).expect("unknown waiter");
        match &mut waiter.state {
            State::Waiting(old) => {
                old.clone_from(waker);
                None
            }
            State::Ready(_) => match self.waiters.remove(key).state {
                State::Ready(value) => Some(value),
                State::Waiting(_) => unreachable!(),
            },
        }
    }

    /// Removes waiter `key`, returning the value it was handed but didn't
    /// collect, which the caller must pass on (e.g. to [`Self::notify`]).
    pub fn cancel(&mut self, key: u32) -> Option<T> {
        match self.waiters.remove(key) {
            Waiter {
                state: State::Waiting(_),
                prev,
                next,
            } => {
                self.unlink(prev, next);
                None
            }
            Waiter {
                state: State::Ready(value),
                ..
            } => Some(value),
        }
    }

    /// Hands `value` to the oldest waiter and returns its waker, for the caller
    /// to wake once it no longer borrows the queue. Gives `value` back if no
    /// task is waiting.
    pub fn notify(&mut self, value: T) -> Result<Waker, T> {
        let Some(waiter) = self.link(self.head) else {
            return Err(value);
        };

        let State::Waiting(waker) = core::mem::replace(&mut waiter.state, State::Ready(value))
        else {
            unreachable!("ready waiters are out of the queue");
        };
        let next = waiter.next;
        self.unlink(NONE, next);
        Ok(waker)
    }

    fn link(&mut self, key: u32) -> Option<&mut Waiter<T>> {
        if key == NONE {
            None
        } else {
            self.waiters.get_mut(key)
        }
    }

    /// Joins the neighbours of a waiter that left the queue.
    fn unlink(&mut self, prev: u32, next: u32) {
        match self.link(prev) {
            Some(prev) => prev.next = next,
            None => self.head = next,
        }
        match self.link(next) {
            Some(next) => next.prev = prev,
            None => self.tail = prev,
        }
    }
}

/// A count of events that tasks can wait on to move past a value they saw earlier.
///
/// Waiting from a snapshot rather than for "the next event" avoids the lost
/// wakeup when the event happens between the task deciding to wait (e.g. on a
/// failed attempt) and registering. Each event wakes one waiter, in order, and
/// a waiter dropped after being woken passes the wakeup on.
pub struct EpochSignal {
    epoch: Cell<u32>,
    waiters: RefCell<WaitQueue<()>>,
}

impl EpochSignal {
    pub const fn new() -> Self {
        Self {
            epoch: Cell::new(0),
            waiters: RefCell::new(WaitQueue::new()),
        }
    }

    fn wake_one(&self) {
        if let Ok(waker) = self.waiters.borrow_mut().notify(()) {
            waker.wake();
        }
    }

    /// The number of events so far, wrapping.
    pub const fn epoch(&self) -> u32 {
        self.epoch.get()
    }

    /// Counts an event, and wakes the oldest waiter.
    pub fn notify(&self) {
        self.epoch.update(|epoch| epoch.wrapping_add(1));
        self.wake_one();
    }

    /// Polls for an event after `epoch` on behalf of a future, which keeps
    /// `key` (initially `None`) as its place in the queue between polls.
    ///
    /// The first poll is ready if the epoch already moved, and queues the task
    /// otherwise. Once queued, it is ready when an event wakes it.
    pub fn poll_since(&self, epoch: u32, key: &mut Option<u32>, cx: &Context<'_>) -> Poll<()> {
        let Some(waiter) = *key else {
            if self.epoch() != epoch {
                return Poll::Ready(());
            }
            *key = Some(self.waiters.borrow_mut().register(cx.waker().clone()));
            return Poll::Pending;
        };

        let Some(()) = self.waiters.borrow_mut().poll(waiter, cx.waker()) else {
            return Poll::Pending;
        };
        *key = None;
        Poll::Ready(())
    }

    /// Gives up the place `key` from [`Self::poll_since`], e.g. when its future
    /// is dropped, and passes on a wakeup it got but didn't act on.
    pub fn cancel(&self, key: &mut Option<u32>) {
        let Some(waiter) = key.take() else {
            return;
        };

        let woken = self.waiters.borrow_mut().cancel(waiter);
        if woken.is_some() {
            self.wake_one();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    use std::{
        sync::{
            Arc,
            atomic::{AtomicUsize, Ordering},
        },
        task::Wake,
    };

    /// Counts its wakes.
    #[derive(Default)]
    struct Counter(AtomicUsize);

    impl Wake for Counter {
        fn wake(self: Arc<Self>) {
            self.0.fetch_add(1, Ordering::Relaxed);
        }
    }

    impl Counter {
        fn wakes(&self) -> usize {
            self.0.load(Ordering::Relaxed)
        }
    }

    fn waker() -> (Arc<Counter>, Waker) {
        let counter = Arc::new(Counter::default());
        (counter.clone(), Waker::from(counter))
    }

    #[test]
    fn empty_gives_the_value_back() {
        let mut queue = WaitQueue::new();
        assert!(queue.is_empty());
        assert_eq!(queue.notify(7).err(), Some(7));
    }

    #[test]
    fn hands_out_in_fifo_order() {
        let mut queue = WaitQueue::new();
        let wakers: Vec<_> = (0..3).map(|_| waker()).collect();
        let keys: Vec<_> = wakers
            .iter()
            .map(|(_, w)| queue.register(w.clone()))
            .collect();

        for (value, (counter, waker)) in wakers.iter().enumerate() {
            queue.notify(value).unwrap().wake();
            assert_eq!(counter.wakes(), 1);
            assert_eq!(queue.poll(keys[value], waker), Some(value));
        }
        assert!(queue.is_empty());
        assert_eq!(queue.notify(9).err(), Some(9));
    }

    #[test]
    fn waiting_poll_updates_the_waker() {
        let mut queue = WaitQueue::new();
        let (first, first_waker) = waker();
        let (second, second_waker) = waker();
        let key = queue.register(first_waker);

        assert_eq!(queue.poll(key, &second_waker), None);
        queue.notify(1).unwrap().wake();
        assert_eq!((first.wakes(), second.wakes()), (0, 1));
        assert_eq!(queue.poll(key, &second_waker), Some(1));
    }

    #[test]
    fn cancel_from_the_middle() {
        let mut queue = WaitQueue::new();
        let (_, w) = waker();
        let a = queue.register(w.clone());
        let b = queue.register(w.clone());
        let c = queue.register(w.clone());

        assert_eq!(queue.cancel(b), None);
        queue.notify(1).unwrap();
        queue.notify(2).unwrap();
        assert!(queue.is_empty());
        assert_eq!(queue.poll(a, &w), Some(1));
        assert_eq!(queue.poll(c, &w), Some(2));
    }

    #[test]
    fn cancel_head_and_tail() {
        let mut queue = WaitQueue::new();
        let (_, w) = waker();
        let a = queue.register(w.clone());
        let b = queue.register(w.clone());
        let c = queue.register(w.clone());

        assert_eq!(queue.cancel(a), None);
        assert_eq!(queue.cancel(c), None);
        queue.notify(1).unwrap();
        assert!(queue.is_empty());
        assert_eq!(queue.poll(b, &w), Some(1));

        // the queue still links new waiters after emptying out
        let d = queue.register(w.clone());
        queue.notify(2).unwrap();
        assert_eq!(queue.poll(d, &w), Some(2));
    }

    #[test]
    fn cancel_after_notify_returns_the_value() {
        let mut queue = WaitQueue::new();
        let (_, w) = waker();
        let a = queue.register(w.clone());
        let b = queue.register(w.clone());

        queue.notify(1).unwrap();
        // `a` left with the value, which goes to `b`
        let value = queue.cancel(a).unwrap();
        queue.notify(value).unwrap();
        assert_eq!(queue.poll(b, &w), Some(1));
    }

    #[test]
    fn keys_are_reused() {
        let mut queue = WaitQueue::new();
        let (_, w) = waker();
        let a = queue.register(w.clone());
        queue.cancel(a);
        let b = queue.register(w.clone());
        assert_eq!(a, b);

        queue.notify(3).unwrap();
        assert_eq!(queue.poll(b, &w), Some(3));
    }

    fn poll_since(signal: &EpochSignal, epoch: u32, key: &mut Option<u32>, w: &Waker) -> Poll<()> {
        signal.poll_since(epoch, key, &Context::from_waker(w))
    }

    #[test]
    fn signal_ready_if_the_epoch_moved() {
        let signal = EpochSignal::new();
        let epoch = signal.epoch();
        signal.notify();
        assert_ne!(signal.epoch(), epoch);

        let (_, w) = waker();
        let mut key = None;
        assert_eq!(poll_since(&signal, epoch, &mut key, &w), Poll::Ready(()));
        assert_eq!(key, None);
    }

    #[test]
    fn signal_waits_for_the_next_event() {
        let signal = EpochSignal::new();
        let (counter, w) = waker();
        let mut key = None;

        let epoch = signal.epoch();
        assert_eq!(poll_since(&signal, epoch, &mut key, &w), Poll::Pending);
        assert_eq!(poll_since(&signal, epoch, &mut key, &w), Poll::Pending);
        assert_eq!(counter.wakes(), 0);

        signal.notify();
        assert_eq!(counter.wakes(), 1);
        assert_eq!(poll_since(&signal, epoch, &mut key, &w), Poll::Ready(()));
        assert_eq!(key, None);
    }

    #[test]
    fn signal_wakes_one_per_event_in_order() {
        let signal = EpochSignal::new();
        let epoch = signal.epoch();
        let ((ca, wa), (cb, wb)) = (waker(), waker());
        let (mut a, mut b) = (None, None);
        let _ = poll_since(&signal, epoch, &mut a, &wa);
        let _ = poll_since(&signal, epoch, &mut b, &wb);

        signal.notify();
        assert_eq!((ca.wakes(), cb.wakes()), (1, 0));
        // the epoch moved, but `b` already waits for its own event
        assert_eq!(poll_since(&signal, epoch, &mut b, &wb), Poll::Pending);
        assert_eq!(poll_since(&signal, epoch, &mut a, &wa), Poll::Ready(()));

        signal.notify();
        assert_eq!(cb.wakes(), 1);
        assert_eq!(poll_since(&signal, epoch, &mut b, &wb), Poll::Ready(()));
    }

    #[test]
    fn signal_cancel_passes_the_wakeup_on() {
        let signal = EpochSignal::new();
        let epoch = signal.epoch();
        let ((_, wa), (cb, wb)) = (waker(), waker());
        let (mut a, mut b) = (None, None);
        let _ = poll_since(&signal, epoch, &mut a, &wa);
        let _ = poll_since(&signal, epoch, &mut b, &wb);

        signal.notify();
        signal.cancel(&mut a);
        assert_eq!(a, None);
        assert_eq!(cb.wakes(), 1);
        assert_eq!(poll_since(&signal, epoch, &mut b, &wb), Poll::Ready(()));
    }

    #[test]
    fn signal_cancel_before_the_event_leaves_the_queue() {
        let signal = EpochSignal::new();
        let epoch = signal.epoch();
        let ((ca, wa), (cb, wb)) = (waker(), waker());
        let (mut a, mut b) = (None, None);
        let _ = poll_since(&signal, epoch, &mut a, &wa);
        let _ = poll_since(&signal, epoch, &mut b, &wb);

        signal.cancel(&mut a);
        signal.notify();
        assert_eq!((ca.wakes(), cb.wakes()), (0, 1));
        // cancelling again (or without a place) does nothing
        signal.cancel(&mut a);
    }
}
