use core::{
    alloc::Layout,
    ffi::{CStr, c_char},
    mem::{self, ManuallyDrop},
    pin::Pin,
    ptr,
    task::{Context, Poll, Waker},
};

use futures::{Stream, future::FusedFuture};

use bumpalo::Bump;
use rustix::net::addr::{SocketAddrArg, SocketAddrLen, SocketAddrOpaque, SocketAddrStorage};

use crate::{
    managed::{
        UringProxy,
        cancellation::Cancellation,
        completion::{CompExtra, CompResult},
        id::UringId,
        key::{Hints, Key},
    },
    sys::Sqe,
};

/// Bump allocator for [`Op::prep`], reset after every submit.
///
/// For memory that the kernel only reads while during `io_uring_enter`, and copies, like
/// the the path of an open, the address of a connect. It must not be used for anything
/// the kernel reads after submit (such as buffers), since it is reused by the next ops.
/// Values allocated here are never dropped.
#[derive(Debug, Default)]
pub struct Scratch {
    bump: Bump,
}

impl Scratch {
    /// Copy `s` (with its nul terminator) into scratch, for e.g. a path.
    pub fn alloc_cstr(&self, s: &CStr) -> *const c_char {
        self.bump
            .alloc_slice_copy(s.to_bytes_with_nul())
            .as_ptr()
            .cast()
    }

    /// Copy `s` into scratch, for e.g. an iovec array.
    pub fn alloc_slice_copy<T: Copy>(&self, s: &[T]) -> *const [T] {
        self.bump.alloc_slice_copy(s)
    }

    /// Copy the encoded socket address into scratch, for e.g. a connect.
    pub fn alloc_sockaddr<A>(&self, addr: &A) -> (*const SocketAddrOpaque, SocketAddrLen)
    where
        A: SocketAddrArg,
    {
        // SAFETY: the closure only reads the `len` bytes behind `ptr`, during the call
        unsafe {
            addr.with_sockaddr(|ptr, len| {
                let layout = Layout::from_size_align(len as usize, align_of::<SocketAddrStorage>())
                    .expect("socket address too large");
                let dst = self.bump.alloc_layout(layout).as_ptr();
                ptr::copy_nonoverlapping(ptr.cast::<u8>(), dst, len as usize);
                (dst.cast_const().cast(), len)
            })
        }
    }

    pub(crate) fn reset(&mut self) {
        self.bump.reset();
    }
}

/// An op that can be submitted to the ring.
///
/// This trait describes how to submit and cancel an op in the ring, but taking out the
/// result requires also implementing either [`SingleOp`] or [`MultiOp`].
///
/// These should not be run manually, but instead wrapped in a [`Submission`] and driven
/// through the [`Future`] or [`Stream`] traits.
///
/// # Safety
///
/// Memory referenced by pointers written into the SQE by [`Self::prep`] must not be stored
/// inline in the op: the op may be moved after `prep`, even before the SQE is submitted. It
/// must also stay valid for as long as the kernel may access it, which is one of two cases:
///
/// - Memory the kernel accesses while the op runs (usually buffers) must be owned by the op
///   and stay valid until its final CQE is posted. If the op is cancelled, [`Self::cancel`]
///   must move it into the returned [`Cancellation`], which is kept until that CQE arrives.
///   The same handle keeps it after a result with more to come (see [`SingleOp`]).
///   This includes the buffer group an op selects from: it must hold a [`SelectPool`]
///   handle for it and move that into the [`Cancellation`].
///
/// - Memory the kernel only reads while preparing the request in `io_uring_enter`, and
///   copies (e.g. the path of an open, the address of a connect), only has to stay valid
///   until the next submit. It can be allocated from `scratch`, which lives exactly that
///   long, and [`Self::cancel`] doesn't need to keep it.
///
/// The [`Hints`] set in [`Self::prep`] must describe the SQE: an op selecting a buffer
/// must set the group it selects from (the ring recycles the buffers of results nobody
/// reads into it), and an op whose result is a new fd must say so, and which kind (the
/// ring may close fds of results nobody reads).
///
/// Implementations of Op must also be careful of aliasing rules, as it is not safe for
/// the kernel to touch memory that the op owns under strict aliasing. To avoid this
/// possibility, owned buffers can be wrapped in an [`InFlight`], which converts it into
/// a raw form, which is safe to share with the kernel, then converts it back to the
/// original type.
///
/// [`InFlight`]: super::buffer::InFlight
/// [`SelectPool`]: super::SelectPool
pub unsafe trait Op {
    /// Prep the op into `sqe` and describe it in `hints`. `scratch` can be used to
    /// allocate temporary storage which lives until `sqe` is submitted to the kernel.
    fn prep(&mut self, sqe: &mut Sqe, hints: &mut Hints, scratch: &Scratch);

    /// Turn the op into a [`Cancellation`] that keeps alive everything the kernel may
    /// still access, and return whether the ring should also submit an `AsyncCancel` for
    /// it (usually not worth it for ops that complete quickly).
    ///
    /// The default returns an empty [`Cancellation`] and `true`, which is only correct
    /// for ops that reference no owned memory after submit (see the trait's `# Safety`).
    fn cancel(self) -> (Cancellation, bool)
    where
        Self: Sized,
    {
        (Cancellation::empty(), true)
    }

    /// Whether the ring-bound resources of the op (direct descriptors, buffer groups)
    /// all belong to the ring with `id`. Only checked in debug builds, when the op is
    /// submitted.
    ///
    /// The default returns `true`, which is only correct for ops that hold no such
    /// resources.
    fn matches(&self, _uid: UringId) -> bool {
        true
    }

    /// Wrap the op in a [`Submission`] that runs it on `uring`.
    fn run_on<U: UringProxy>(self, uring: U) -> Submission<Self, U>
    where
        Self: Sized + AnyRing,
    {
        // SAFETY: the op is memory safe to run on any ring
        unsafe { self.run_on_unchecked(uring) }
    }

    /// Like [`Self::run_on`], for ops that hold resources of a specific ring.
    ///
    /// # Safety
    /// [`Self::matches`] must hold for `uring`, unless the op implements [`AnyRing`].
    unsafe fn run_on_unchecked<U: UringProxy>(self, uring: U) -> Submission<Self, U>
    where
        Self: Sized,
    {
        Submission::new(self, uring)
    }
}

/// An op that is memory safe to run on any ring, so it can use [`Op::run_on`].
///
/// Running it on a ring its resources don't belong to may still fail, or do something
/// unexpected (a direct descriptor names whatever is in that slot of the other ring),
/// but doesn't break memory safety. Ops for which it would, like those selecting a
/// buffer from a group (the buffer id would be looked up in the wrong group's memory),
/// must not implement it, and need [`Op::run_on_unchecked`].
///
/// # Safety
/// Running the op on a ring for which [`Op::matches`] doesn't hold must be memory safe.
pub unsafe trait AnyRing: Op {}

/// An op that completes with a single result.
///
/// This trait only describes how an op handles its CQE results. The submission and
/// cancellation logic lives in the [`Op`] implementation.
///
/// [`Self::result`] gets the completion result and the ring the op ran on, so outputs
/// can be tied to their respective rings - which is useful for things like descriptors.
///
/// These should not be run manually, but instead wrapped in a [`Submission`] and driven
/// through the [`Future`] trait.
///
/// Some ops (zero-copy sends) post their result first, with `F_MORE`, and later a
/// notification once the kernel is done with their memory. Such a result goes to
/// [`Self::result_more`] instead, and the op is then turned into its [`Cancellation`]
/// (see [`Op::cancel`]), which the ring keeps until the notification arrives.
///
/// This trait is safe, since a CQE without `F_MORE` is always the last one, and the op
/// memory is otherwise kept by [`Op::cancel`]'s handle. It should still only be
/// implemented for ops that post a single result, or overriding [`Self::result_more`],
/// a result followed by a single notification. Others may leak resources or panic.
pub trait SingleOp<U: UringProxy>: Op {
    type Output;
    fn result(self, cqe: CompResult, ring: &U) -> Self::Output;

    /// Handle a result with `F_MORE`, after which the op is kept as its [`Cancellation`]
    /// until the notification.
    ///
    /// The default panics, for ops that never post `F_MORE`.
    fn result_more(&mut self, _cqe: CompResult) -> Self::Output {
        unreachable!("Single-shot op posted a result with more to come")
    }
}

/// An op that may complete with multiple results.
///
/// This trait only describes how an op handles its CQE results. The submission and
/// cancellation logic lives in the [`Op`] implementation. This is the multishot
/// variant of [`SingleOp`].
///
/// [`Self::result`] gets the next completion result and the ring the op ran on, so
/// outputs can be tied to their respective rings - which is useful for things like
/// descriptors.
///
/// These should not be run manually, but instead wrapped in a [`Submission`] and driven
/// through the [`Stream`] trait. This trait is fully safe, as the [`Submission`] can
/// handle any number of completion results.
///
/// [`Self::result`] returns `None` for a CQE that yields no item, such as the final
/// CQE of a multishot read at EOF, which then just ends the stream.
pub trait MultiOp<U: UringProxy>: Op {
    type Output;
    fn result(&mut self, cqe: (CompResult, CompExtra), ring: &U) -> Option<Self::Output>;
}

fn submit_single<U: UringProxy, O: SingleOp<U>>(uring: &U, op: &mut O, waker: Waker) -> Key {
    uring.with(|uring| uring.submit(op, waker))
}

fn submit_multi<U: UringProxy, O: MultiOp<U>>(uring: &U, op: &mut O, waker: Waker) -> Key {
    uring.with(|uring| uring.submit_multi(op, waker))
}

fn cancel<U: UringProxy>(uring: &U, key: &Key, handle: Cancellation, entry: bool) {
    uring.with(|uring| uring.cancel(key, handle, entry))
}

fn linger<U: UringProxy>(uring: &U, key: &Key, handle: Cancellation) {
    cancel(uring, key, handle, false);
}

fn update<U: UringProxy>(uring: &U, key: &Key, waker: &Waker) {
    uring.with(|uring| uring.update(key, waker))
}

fn result<U: UringProxy>(uring: &U, key: &Key) -> Option<(CompResult, CompExtra)> {
    uring.with(|uring| uring.result(key))
}

fn result_only<U: UringProxy>(uring: &U, key: &Key) -> Option<CompResult> {
    result(uring, key).map(|(res, _)| res)
}

/// The state of an op.
///
/// `Initial` -> `Submitted` -> `Completed`
///
/// - `Initial` - the future has not been polled yet, so the entry is not yet registered
///   in the kernel.
/// - `Submitted` - the entry was registered in the kernel and we have a key which can be
///   used to identify it.
/// - `Completed` - the entry was completed, all results taken, and the future is done,
///   it should not be polled anymore.
#[derive(Debug)]
enum SubmissionState {
    Initial,
    Submitted(Key),
    Completed,
}

/// Future which drives an op when polled.
///
/// When driving an `O: SingleOp`, it implements [`Future`].
/// When driving an `O: MultiOp`, it implements [`Stream`].
///
/// It is created with [`Op::run_on`] (or [`Op::run_on_unchecked`]). Constructing it
/// does not submit the op to the ring - as with other futures, it must be polled before
/// it does any work.
///
/// Polling it drives the state machine, by submitting the op and checking for results
/// in the ring. Dropping it while it still has an entry submitted to the ring will
/// cancel it, by converting the op into a [Cancellation].
///
/// This is a fully safe interface, with the op implementation guaranteeing it.
#[derive(Debug)]
#[must_use = "futures do nothing unless you `.await` or poll them"]
pub struct Submission<O: Op, U: UringProxy> {
    op: ManuallyDrop<O>,
    state: SubmissionState,
    uring: U,
}

/// [`Op`] guarantees that data passed to the kernel by pointer is not stored inline
/// so this is safe for any `O`.
impl<O: Op, U: UringProxy> Unpin for Submission<O, U> {}

/// Dropping a submission must cancel its inner `O`, but only in the `Submitted` state.
impl<O: Op, U: UringProxy> Drop for Submission<O, U> {
    fn drop(&mut self) {
        match mem::replace(&mut self.state, SubmissionState::Completed) {
            SubmissionState::Initial => {
                // SAFETY: the op was never submitted so there are no active references.
                unsafe { ManuallyDrop::drop(&mut self.op) };
            }
            SubmissionState::Submitted(key) => {
                // SAFETY: the op was submitted and there may be active references but
                // the Op implementation guarantees that they will be stored in the
                // Cancellation handle for deffered destruction
                let op = unsafe { self.take_op() };
                let (handle, entry) = op.cancel();
                cancel(&self.uring, &key, handle, entry);
            }
            SubmissionState::Completed => {
                // SAFETY: the op was already dropped
            }
        }
    }
}

impl<O: Op, U: UringProxy> Submission<O, U> {
    /// Wrap `op` and bind it to `uring`.
    pub(crate) const fn new(op: O, uring: U) -> Self {
        Self {
            op: ManuallyDrop::new(op),
            state: SubmissionState::Initial,
            uring,
        }
    }

    /// # Safety
    /// The op must not be used afterwards.
    unsafe fn take_op(&mut self) -> O {
        unsafe { ManuallyDrop::take(&mut self.op) }
    }

    /// # Safety
    /// The op must not be used afterwards.
    unsafe fn drop_op(&mut self) {
        unsafe { ManuallyDrop::drop(&mut self.op) }
    }

    /// # Panics
    /// When the `state` is not `Submitted`.
    fn take_key(&mut self) -> Key {
        let replaced = mem::replace(&mut self.state, SubmissionState::Completed);
        if let SubmissionState::Submitted(key) = replaced {
            return key;
        }
        unreachable!()
    }
}

/// For an `O: SingleOp` implement [`Future`] to drive it.
impl<O: SingleOp<U>, U: UringProxy> Future for Submission<O, U> {
    type Output = O::Output;

    fn poll(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
        let this = self.get_mut();

        match this.state {
            SubmissionState::Initial => {
                let key = submit_single(&this.uring, &mut *this.op, cx.waker().clone());
                this.state = SubmissionState::Submitted(key);
            }

            SubmissionState::Submitted(ref key) => {
                if let Some(result) = result_only(&this.uring, key) {
                    // before taking the op, so if it panics, dropping the submission
                    // cancels the op, which keeps what the kernel may still access
                    let more = result.has_more().then(|| this.op.result_more(result));
                    let key = this.take_key();

                    // SAFETY: the state is Completed. Either we got the final CQE, so the
                    // kernel is done with the op, or the op is turned into its cancellation,
                    // which keeps what the kernel may still access until the notification
                    let op = unsafe { this.take_op() };

                    let out = match more {
                        Some(out) => {
                            linger(&this.uring, &key, op.cancel().0);
                            out
                        }
                        None => op.result(result, &this.uring),
                    };

                    return Poll::Ready(out);
                }

                // the future may have moved to another task since the last poll
                update(&this.uring, key, cx.waker());
            }

            SubmissionState::Completed => panic!("Polled already completed submission"),
        };

        Poll::Pending
    }
}

impl<O: SingleOp<U>, U: UringProxy> FusedFuture for Submission<O, U> {
    fn is_terminated(&self) -> bool {
        matches!(self.state, SubmissionState::Completed)
    }
}

/// For an `O: MultiOp` implement [`Stream`] to drive it.
impl<O: MultiOp<U>, U: UringProxy> Stream for Submission<O, U> {
    type Item = O::Output;

    fn poll_next(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<Self::Item>> {
        let this = self.get_mut();

        match this.state {
            SubmissionState::Initial => {
                let key = submit_multi(&this.uring, &mut *this.op, cx.waker().clone());
                this.state = SubmissionState::Submitted(key);
                Poll::Pending
            }

            SubmissionState::Submitted(ref key) => {
                let Some(result) = result(&this.uring, key) else {
                    // the stream may have moved to another task since the last poll
                    update(&this.uring, key, cx.waker());
                    return Poll::Pending;
                };

                let has_more = result.0.has_more();
                let res = this.op.result(result, &this.uring);

                if !has_more {
                    this.state = SubmissionState::Completed;
                    // SAFETY: we got the last completion of the op so there are no
                    // more references to it in the kernel, and the state is Completed
                    unsafe { this.drop_op() };
                }

                Poll::Ready(res)
            }

            SubmissionState::Completed => Poll::Ready(None),
        }
    }
}
