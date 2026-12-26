use core::{
    mem::ManuallyDrop,
    ops::{Bound, Deref, DerefMut, RangeBounds},
    ptr::{self, NonNull},
};

use rustix::io_uring::iovec;

use crate::managed::{
    cancellation::Cancellation,
    group::{Fix, Fixed, GroupBuf, SelectBuf},
    id::UringId,
};

/// A buffer that can be converted to/from a raw form.
///
/// Because of the nature of io_uring, futures cannot safely borrow buffers,
/// since dropping the future cannot synchronously cancel the associated op
/// (at least not in an efficient manner), which can lead to a situation where
/// the future is canceled, the buffer is dropped, but the kernel still has
/// a pending op with a pointer into that buffer.
///
/// This means the only way to make a safe API is to take buffers by ownership
/// and ensure they are not dropped until the op is completed - this is
/// handled by the [`Cancellation`] returned by [`RawBuf::raw_cancel`].
///
/// Another soundness problem is pointer aliasing. While an op is in flight,
/// the buffer targeted by it can be accessed by the kernel, which breaks
/// Rust's aliasing rules. To avoid this problem, we store these buffers in
/// raw form, by converting them when the op is created, then restoring the
/// original type once the op is done, or transforming into a [`Cancellation`]
/// when the op is cancelled.
///
/// # Safety
/// - `from_raw(into_raw(buf))` must give back `buf`.
/// - `Raw` must not contain a pointer with strict aliasing rules, like
///   `Box<T>` or `&mut T`.
/// - `raw_cancel` must not access the buffer's memory. The returned
///   [`Cancellation`] must release the buffer exactly once when it is run, and
///   must not read its contents.
pub unsafe trait RawBuf: Sized {
    /// The raw type that the buffer will have while the op is in flight.
    type Raw;

    /// Transform `self` into its [`Self::Raw`] form.
    fn into_raw(self) -> Self::Raw;

    /// Transform `raw` back into its `Self` form.
    ///
    /// # Safety
    /// `raw` must come from [`RawBuf::into_raw`], and the kernel must be done
    /// with the buffer.
    unsafe fn from_raw(raw: Self::Raw) -> Self;

    /// Turn `raw` into a [`Cancellation`] which releases the buffer once the
    /// kernel is done with it. This must not access the buffer itself.
    fn raw_cancel(raw: Self::Raw) -> Cancellation;
}

/// [`Box`] has strict ownership of it's allocation, so we need to convert it
/// to a [`NonNull`] before we can run any ops with it.
unsafe impl<T> RawBuf for Box<[T]> {
    type Raw = NonNull<[T]>;

    fn into_raw(self) -> Self::Raw {
        Self::into_non_null(self)
    }

    unsafe fn from_raw(raw: Self::Raw) -> Self {
        // SAFETY: `raw` comes from a valid `Box<[T]>`.
        unsafe { Self::from_raw(raw.as_ptr()) }
    }

    fn raw_cancel(raw: Self::Raw) -> Cancellation {
        // SAFETY: `raw` comes from a valid `Box<[T]>`.
        unsafe { Cancellation::from_assume_boxed_slice(raw.as_ptr()) }
    }
}

/// A buffer with a self raw form.
///
/// It's just meant as a simpler way to get a `RawBuf` impl, for buffers which don't
/// have strict aliasing rules. The automatically generated `RawBuf` impl will have
/// `Raw = ManuallyDrop<Self>` which guards aginst double dropping.
///
/// Seems like this approach is sufficient for all buffer types but [`Box`].
trait RawBufSelf: Sized {
    fn cancel(self) -> Cancellation;
}

unsafe impl<T: RawBufSelf> RawBuf for T {
    type Raw = ManuallyDrop<T>;

    fn into_raw(self) -> Self::Raw {
        ManuallyDrop::new(self)
    }

    unsafe fn from_raw(mut raw: Self::Raw) -> Self {
        unsafe { ManuallyDrop::take(&mut raw) }
    }

    fn raw_cancel(mut raw: Self::Raw) -> Cancellation {
        unsafe { ManuallyDrop::take(&mut raw).cancel() }
    }
}

impl RawBufSelf for &'static [u8] {
    fn cancel(self) -> Cancellation {
        Cancellation::empty()
    }
}

impl RawBufSelf for &'static str {
    fn cancel(self) -> Cancellation {
        Cancellation::empty()
    }
}

impl RawBufSelf for Vec<u8> {
    fn cancel(self) -> Cancellation {
        self.into()
    }
}

impl RawBufSelf for String {
    fn cancel(self) -> Cancellation {
        self.into()
    }
}

/// A buffer that can be used for write ops, where the kernel reads from it.
///
/// This trait provides read access to the initialized bytes of the buffer. Only
/// types which implement [`IoBuf`] can be used for ops which read from their
/// bytes, see [`RawBuf`] for more details.
///
/// # Safety
/// For as long as a `Self::Raw` exists, `raw_buf` must return the same pointer,
/// even if the `Raw` itself is moved. The `len` bytes starting at it must be
/// initialized and valid for reads.
pub unsafe trait IoBuf: RawBuf {
    /// The pointer and size of the raw form.
    fn raw_buf(raw: &Self::Raw) -> (*const u8, usize);
}

/// A buffer that can be used for read ops, where the kernel writes into it.
///
/// This trait provides write access to a region of the buffer, which does not
/// have to be initialized. Only types which implement [`IoBufMut`] can be used
/// for ops which write into their bytes, see [`RawBuf`] for more details.
///
/// For buffers which track how much of the region is initialized, override
/// [`IoBufMut::set_init`] to let the op report how many bytes it wrote.
///
/// # Safety
/// For as long as a `Self::Raw` exists, `raw_buf_mut` must return the same
/// pointer, even if the `Raw` itself is moved. The `len` bytes starting at it
/// must be valid for writes, but may be uninitialized.
///
/// Any bytes written to that region, followed by `set_init`, must leave a
/// valid `Self` after `from_raw`.
pub unsafe trait IoBufMut: RawBuf {
    /// The mutable pointer and size of the raw form.
    fn raw_buf_mut(raw: &mut Self::Raw) -> (*mut u8, usize);

    /// The op initialized `n` bytes starting at `raw_buf_mut`.
    ///
    /// # Safety
    /// `n` must not exceed the length returned by `raw_buf_mut`, and those
    /// bytes must have been written.
    #[allow(unused_variables)]
    unsafe fn set_init(raw: &mut Self::Raw, n: usize) {}
}

/// A buffer in the ring's fixed buffer table, for fixed ops.
///
/// The kernel maps registered memory once, instead of for every op, so these
/// ops skip pinning and unpinning the buffer's pages.
///
/// # Safety
/// For as long as a `Self::Raw` exists, the regions returned by
/// [`IoBuf::raw_buf`] and [`IoBufMut::raw_buf_mut`] must lie inside the memory
/// registered in slot `raw_fixed_slot` of the ring the op runs on, and that
/// memory must stay registered there.
pub unsafe trait IoBufFixed: RawBuf {
    /// The fixed buffer table slot the buffer lives in.
    fn raw_fixed_slot(raw: &Self::Raw) -> u16;

    /// Whether the buffer is registered in the ring with `uid`, for the debug
    /// check of [`Op::matches`](crate::managed::Op::matches). Not needed for
    /// safety: on another ring the kernel fails the op with `EFAULT`.
    fn raw_matches(raw: &Self::Raw, uid: UringId) -> bool;
}

pub trait IoBufExt: RawBuf {
    /// Restricts the buffer to `range` of its initialized bytes.
    fn view<R: RangeBounds<usize>>(self, range: R) -> View<Self, R> {
        View::new(self, range)
    }
}

impl<T: RawBuf> IoBufExt for T {}

unsafe impl IoBuf for &'static [u8] {
    fn raw_buf(raw: &Self::Raw) -> (*const u8, usize) {
        (raw.as_ptr(), raw.len())
    }
}

unsafe impl IoBuf for &'static str {
    fn raw_buf(raw: &Self::Raw) -> (*const u8, usize) {
        (raw.as_ptr(), raw.len())
    }
}

unsafe impl IoBuf for Box<[u8]> {
    fn raw_buf(raw: &Self::Raw) -> (*const u8, usize) {
        (raw.cast().as_ptr(), raw.len())
    }
}

unsafe impl IoBufMut for Box<[u8]> {
    fn raw_buf_mut(raw: &mut Self::Raw) -> (*mut u8, usize) {
        (raw.cast().as_ptr(), raw.len())
    }
}

/// Writes send `[0..len)`.
unsafe impl IoBuf for Vec<u8> {
    fn raw_buf(raw: &Self::Raw) -> (*const u8, usize) {
        (raw.as_ptr(), raw.len())
    }
}

/// Reads fill the whole capacity from the start and set `len` to the number of
/// bytes read, so the `Vec` holds exactly what was read (previous contents are
/// discarded). To append instead, use [`Accumulating`].
unsafe impl IoBufMut for Vec<u8> {
    fn raw_buf_mut(raw: &mut Self::Raw) -> (*mut u8, usize) {
        (raw.as_mut_ptr() as *mut _, raw.capacity())
    }

    unsafe fn set_init(raw: &mut Self::Raw, n: usize) {
        unsafe { raw.set_len(n) };
    }
}

/// Only for writes, reads could produce invalid UTF-8.
unsafe impl IoBuf for String {
    fn raw_buf(raw: &Self::Raw) -> (*const u8, usize) {
        (raw.as_ptr(), raw.len())
    }
}

/// A view into a range of a buffer.
///
/// This is the equivalent of a slice which also takes ownership of its backing
/// buffer. This is useful for running an op on a specific range of a buffer,
/// instead of the whole thing.
///
/// The range is applied to the region the op uses, and a range that goes past
/// the end of that region is clamped to it:
/// - writes send the range of the initialized bytes (`raw_buf`).
/// - reads fill the range of the writable region (`raw_buf_mut`).
#[derive(Debug, Clone)]
pub struct View<B, R> {
    buf: B,
    range: R,
}

impl<B, R> View<B, R> {
    pub const fn new(buf: B, range: R) -> Self {
        Self { buf, range }
    }
}

/// # Safety
/// `ptr` must be valid for `len` bytes.
unsafe fn window<R: RangeBounds<usize>>(range: &R, ptr: *mut u8, len: usize) -> (*mut u8, usize) {
    let begin = match range.start_bound() {
        Bound::Included(&x) => x,
        Bound::Excluded(&x) => x.saturating_add(1),
        Bound::Unbounded => 0,
    }
    .min(len);

    let end = match range.end_bound() {
        Bound::Included(&x) => x.saturating_add(1),
        Bound::Excluded(&x) => x,
        Bound::Unbounded => len,
    }
    .clamp(begin, len);

    // SAFETY: `begin <= len`, so the pointer stays in (or one past) the region.
    (unsafe { ptr.add(begin) }, end - begin)
}

impl<B, R: RangeBounds<usize>> View<B, R> {
    /// The start of the range, before clamping to the buffer.
    pub fn start(&self) -> usize {
        match self.range.start_bound() {
            Bound::Included(&x) => x,
            Bound::Excluded(&x) => x.saturating_add(1),
            Bound::Unbounded => 0,
        }
    }

    /// The end of the range, before clamping to the buffer (`None` if unbounded).
    pub fn end(&self) -> Option<usize> {
        match self.range.end_bound() {
            Bound::Included(&x) => Some(x.saturating_add(1)),
            Bound::Excluded(&x) => Some(x),
            Bound::Unbounded => None,
        }
    }

    pub const fn inner(&self) -> &B {
        &self.buf
    }

    /// Unwrap the view to get back the inner buffer.
    pub fn into_inner(self) -> B {
        self.buf
    }
}

pub struct RawView<B, R> {
    raw: B,
    range: R,
}

unsafe impl<B: RawBuf, R> RawBuf for View<B, R> {
    type Raw = RawView<B::Raw, R>;

    fn into_raw(self) -> Self::Raw {
        RawView {
            raw: self.buf.into_raw(),
            range: self.range,
        }
    }

    unsafe fn from_raw(raw: Self::Raw) -> Self {
        Self {
            buf: unsafe { B::from_raw(raw.raw) },
            range: raw.range,
        }
    }

    fn raw_cancel(raw: Self::Raw) -> Cancellation {
        B::raw_cancel(raw.raw)
    }
}

unsafe impl<B: IoBuf, R: RangeBounds<usize>> IoBuf for View<B, R> {
    fn raw_buf(raw: &Self::Raw) -> (*const u8, usize) {
        let (ptr, len) = B::raw_buf(&raw.raw);
        // SAFETY: `(ptr, len)` is a valid region of the buffer.
        let (ptr, len) = unsafe { window(&raw.range, ptr.cast_mut(), len) };
        (ptr.cast_const(), len)
    }
}

unsafe impl<B: IoBufMut, R: RangeBounds<usize>> IoBufMut for View<B, R> {
    fn raw_buf_mut(raw: &mut Self::Raw) -> (*mut u8, usize) {
        let (ptr, len) = B::raw_buf_mut(&mut raw.raw);
        // SAFETY: `(ptr, len)` is a valid region of the buffer.
        unsafe { window(&raw.range, ptr, len) }
    }
}

/// The window is always inside the inner buffer's region.
unsafe impl<B: IoBufFixed, R> IoBufFixed for View<B, R> {
    fn raw_fixed_slot(raw: &Self::Raw) -> u16 {
        B::raw_fixed_slot(&raw.raw)
    }

    fn raw_matches(raw: &Self::Raw, uid: UringId) -> bool {
        B::raw_matches(&raw.raw, uid)
    }
}

/// A buffer which accumulates reads.
///
/// This is a wrapper over a `Vec<u8>` which slightly changes the behavior with
/// regards to read ops - they fill the spare capacity `[len..cap)`.
///
/// Writes still send the same `[0..len)`, like a regular `Vec<u8>`.
///
/// Always reserve capacity before reading, a full `Vec<u8>` has no spare
/// capacity and reads 0 bytes, which looks like EOF.
#[repr(transparent)]
#[derive(Debug, Clone, Default, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct Accumulating(Vec<u8>);

impl Accumulating {
    pub const fn new(vec: Vec<u8>) -> Self {
        Self(vec)
    }

    pub fn with_capacity(capacity: usize) -> Self {
        Self(Vec::with_capacity(capacity))
    }

    /// Returns true if the `inner.len() == inner.capacity()` which means there
    /// is no spare capacity left to read into.
    pub fn is_full(&self) -> bool {
        self.len() == self.capacity()
    }

    /// Unwrap the inner `Vec`.
    pub fn into_inner(self) -> Vec<u8> {
        self.0
    }
}

impl From<Vec<u8>> for Accumulating {
    fn from(vec: Vec<u8>) -> Self {
        Self(vec)
    }
}

impl Deref for Accumulating {
    type Target = Vec<u8>;

    fn deref(&self) -> &Vec<u8> {
        &self.0
    }
}

impl DerefMut for Accumulating {
    fn deref_mut(&mut self) -> &mut Vec<u8> {
        &mut self.0
    }
}

impl<F: Fix> RawBufSelf for GroupBuf<F> {
    fn cancel(self) -> Cancellation {
        self.into_cancel()
    }
}

/// Both regions are inside the buffer, which is part of its pool's block, and
/// the whole block is registered in the slot until the pool's group drops,
/// which the buffer keeps alive.
unsafe impl IoBufFixed for GroupBuf<Fixed> {
    fn raw_fixed_slot(raw: &Self::Raw) -> u16 {
        raw.fixed_slot()
    }

    fn raw_matches(raw: &Self::Raw, uid: UringId) -> bool {
        raw.matches(uid)
    }
}

/// Writes send `[0..len)`.
unsafe impl<F: Fix> IoBuf for GroupBuf<F> {
    fn raw_buf(raw: &Self::Raw) -> (*const u8, usize) {
        (raw.as_ptr(), raw.len())
    }
}

/// Reads fill the whole buffer and set `len` to the number of bytes read, like
/// a `Vec<u8>` that never grows.
unsafe impl<F: Fix> IoBufMut for GroupBuf<F> {
    fn raw_buf_mut(raw: &mut Self::Raw) -> (*mut u8, usize) {
        (raw.as_ptr_mut(), raw.capacity())
    }

    unsafe fn set_init(raw: &mut Self::Raw, n: usize) {
        unsafe { raw.set_len(n) };
    }
}

/// Holding the buffer keeps it out of the ring, so the kernel can't pick it
/// for another read while a write still sends it.
impl<F: Fix> RawBufSelf for SelectBuf<F> {
    fn cancel(self) -> Cancellation {
        self.into_cancel()
    }
}

/// Writes send what the read put in it. Reads aren't supported, the kernel
/// picks select buffers itself.
unsafe impl<F: Fix> IoBuf for SelectBuf<F> {
    fn raw_buf(raw: &Self::Raw) -> (*const u8, usize) {
        (raw.as_ptr(), raw.len())
    }
}

/// The region is inside the buffer, which is part of its group's block, and
/// the whole block is registered in the slot until the group is freed, which
/// the buffer's handle prevents.
unsafe impl IoBufFixed for SelectBuf<Fixed> {
    fn raw_fixed_slot(raw: &Self::Raw) -> u16 {
        raw.fixed_slot()
    }

    fn raw_matches(raw: &Self::Raw, uid: UringId) -> bool {
        raw.matches(uid)
    }
}

impl RawBufSelf for Accumulating {
    fn cancel(self) -> Cancellation {
        self.0.into()
    }
}

unsafe impl IoBuf for Accumulating {
    fn raw_buf(raw: &Self::Raw) -> (*const u8, usize) {
        (raw.0.as_ptr(), raw.0.len())
    }
}

unsafe impl IoBufMut for Accumulating {
    fn raw_buf_mut(raw: &mut Self::Raw) -> (*mut u8, usize) {
        // SAFETY: `len <= cap`, so the pointer stays in (or one past) the buffer
        (
            unsafe { raw.0.as_ptr().add(raw.len()) as *mut _ },
            raw.capacity() - raw.len(),
        )
    }

    unsafe fn set_init(raw: &mut Self::Raw, n: usize) {
        let new_len = raw.0.len() + n;
        unsafe { raw.0.set_len(new_len) };
    }
}

/// Owns a buffer that may be shared with the kernel, in its raw form.
///
/// This is a helper type for handling the conversion between the normal
/// and raw form for [IoBuf] and [IoBufMut] buffers. Any ops which pass
/// buffers into the kernel should use this type to ensure safety.
#[repr(transparent)]
#[derive(Debug)]
pub struct InFlight<B: RawBuf> {
    raw: B::Raw,
}

impl<B: RawBuf> InFlight<B> {
    pub fn new(buf: B) -> Self {
        Self {
            raw: buf.into_raw(),
        }
    }

    fn into_raw(self) -> B::Raw {
        let this = ManuallyDrop::new(self);
        unsafe { ptr::read(&this.raw) }
    }

    /// Get back the real buffer from the inner raw buffer.
    ///
    /// # Safety
    /// The kernel must be done with the buffer.
    pub unsafe fn into_inner(self) -> B {
        unsafe { B::from_raw(self.into_raw()) }
    }

    /// Convert the inner raw buffer into a `Cancellation`.
    pub fn into_cancel(self) -> Cancellation {
        B::raw_cancel(self.into_raw())
    }
}

impl<B: IoBuf> InFlight<B> {
    pub fn raw_buf(&self) -> (*const u8, usize) {
        B::raw_buf(&self.raw)
    }
}

impl<B: IoBufFixed> InFlight<B> {
    pub fn raw_fixed_slot(&self) -> u16 {
        B::raw_fixed_slot(&self.raw)
    }

    pub fn raw_matches(&self, uid: UringId) -> bool {
        B::raw_matches(&self.raw, uid)
    }
}

impl<B: IoBufMut> InFlight<B> {
    pub fn raw_buf_mut(&mut self) -> (*mut u8, usize) {
        B::raw_buf_mut(&mut self.raw)
    }

    /// Rebuilds the buffer after the op wrote `n` bytes into it.
    ///
    /// # Safety
    /// The kernel must be done with the buffer, and must have written `n` bytes
    /// starting at `raw_buf_mut`.
    pub unsafe fn into_inner_init(self, n: usize) -> B {
        unsafe {
            let mut raw = self.into_raw();
            B::set_init(&mut raw, n);
            B::from_raw(raw)
        }
    }
}

impl<B: RawBuf> Drop for InFlight<B> {
    fn drop(&mut self) {
        // SAFETY: self has ownership of the buffer and was just dropped.
        drop(unsafe { B::from_raw(ptr::read(&self.raw)) });
    }
}

mod sealed {
    pub trait Sealed {}
}

/// Several buffers that a vectored write sends one after the other.
///
/// Implemented for tuples of 2 to 6 [`IoBuf`]s.
///
/// # Safety
/// The iovecs returned by `iovecs` must describe initialized memory valid for
/// reads, which stays valid for as long as the `InFlight` exists, even if it is
/// moved.
pub unsafe trait IoBufBundle: sealed::Sealed + Sized {
    /// The buffers while the op is in flight. Dropping it releases them, so
    /// it must only be dropped once the kernel is done with them.
    type Bundle;
    /// The iovecs of the buffers.
    type Iovecs: AsRef<[iovec]>;

    fn into_bundle(self) -> Self::Bundle;

    /// # Safety
    /// The kernel must be done with the buffers.
    unsafe fn from_bundle(bufs: Self::Bundle) -> Self;

    fn iovecs(bufs: &Self::Bundle) -> Self::Iovecs;
}

/// Several buffers that a vectored read fills one after the other.
///
/// Implemented for tuples of 2 to 6 [`IoBufMut`]s.
///
/// # Safety
/// The iovecs returned by `iovecs_mut` must describe memory valid for writes,
/// which stays valid for as long as the `InFlight` exists, even if it is moved.
pub unsafe trait IoBufBundleMut: sealed::Sealed + Sized {
    /// The buffers while the op is in flight. Dropping it releases them, so
    /// it must only be dropped once the kernel is done with them.
    type Bundle;
    /// The iovecs of the buffers.
    type Iovecs: AsRef<[iovec]>;

    fn into_bundle(self) -> Self::Bundle;

    /// # Safety
    /// The kernel must be done with the buffers.
    unsafe fn from_bundle(bufs: Self::Bundle) -> Self;

    /// Rebuilds the buffers after the op wrote `n` bytes into them, filling
    /// each one before moving on to the next.
    ///
    /// # Safety
    /// The kernel must be done with the buffers, and must have written `n`
    /// bytes to the regions described by `iovecs_mut`, in order.
    unsafe fn from_bundle_init(bufs: Self::Bundle, n: usize) -> Self;

    fn iovecs_mut(bufs: &mut Self::Bundle) -> Self::Iovecs;
}

macro_rules! impl_bundles {
    ($n:literal: $($B:ident . $i:tt),+) => {
        impl<$($B),+> sealed::Sealed for ($($B,)+) {}

        // SAFETY: each iovec is the region of an `InFlight`, see `IoBuf`
        unsafe impl<$($B: IoBuf),+> IoBufBundle for ($($B,)+) {
            type Bundle = ($(InFlight<$B>,)+);
            type Iovecs = [iovec; $n];

            fn into_bundle(self) -> Self::Bundle {
                ($(InFlight::new(self.$i),)+)
            }

            unsafe fn from_bundle(bufs: Self::Bundle) -> Self {
                // SAFETY: the caller guarantees the kernel is done with them
                unsafe { ($(bufs.$i.into_inner(),)+) }
            }

            fn iovecs(bufs: &Self::Bundle) -> Self::Iovecs {
                [$({
                    let (ptr, len) = bufs.$i.raw_buf();
                    iovec { iov_base: ptr.cast_mut().cast(), iov_len: len }
                }),+]
            }
        }

        // SAFETY: each iovec is the region of an `InFlight`, see `IoBufMut`
        unsafe impl<$($B: IoBufMut),+> IoBufBundleMut for ($($B,)+) {
            type Bundle = ($(InFlight<$B>,)+);
            type Iovecs = [iovec; $n];

            fn into_bundle(self) -> Self::Bundle {
                ($(InFlight::new(self.$i),)+)
            }

            unsafe fn from_bundle(bufs: Self::Bundle) -> Self {
                // SAFETY: the caller guarantees the kernel is done with them
                unsafe { ($(bufs.$i.into_inner(),)+) }
            }

            #[allow(unused_assignments, reason = "the last buffer leaves `rest` unused")]
            unsafe fn from_bundle_init(mut bufs: Self::Bundle, n: usize) -> Self {
                let mut rest = n;
                ($({
                    let (_, len) = bufs.$i.raw_buf_mut();
                    let written = rest.min(len);
                    rest -= written;
                    // SAFETY: the kernel filled the earlier buffers first, so
                    // it wrote the first `written` bytes of this one
                    unsafe { bufs.$i.into_inner_init(written) }
                },)+)
            }

            fn iovecs_mut(bufs: &mut Self::Bundle) -> Self::Iovecs {
                [$({
                    let (ptr, len) = bufs.$i.raw_buf_mut();
                    iovec { iov_base: ptr.cast(), iov_len: len }
                }),+]
            }
        }
    };
}

impl_bundles!(2: A.0, B.1);
impl_bundles!(3: A.0, B.1, C.2);
impl_bundles!(4: A.0, B.1, C.2, D.3);
impl_bundles!(5: A.0, B.1, C.2, D.3, E.4);
impl_bundles!(6: A.0, B.1, C.2, D.3, E.4, F.5);
