use core::ptr::NonNull;
use std::alloc::{Layout, handle_alloc_error};

use allocator_api2::alloc::{Allocator, Global};
use rustix::io::Errno;

/// `count` buffers of `size` bytes each, in one allocation.
///
/// Buffer `idx` starts `idx * size` bytes into the block, and every buffer is
/// aligned to `align` (not just the first), since `size` is a multiple of it.
/// The memory is never initialized, and only handed out as raw pointers.
pub struct BufBlock<A: Allocator = Global> {
    mem: NonNull<u8>,
    count: u16,
    size: u32,
    align: u8,
    alloc: A,
}

impl BufBlock {
    pub fn new(count: u16, size: u32, align: usize) -> Result<Self, Errno> {
        Self::new_in(count, size, align, Global)
    }
}

impl<A: Allocator> BufBlock<A> {
    /// Fails with `EINVAL` if `count` or `size` is 0, `align` is not a power
    /// of two or `size` is not a multiple of it, and with `ENOMEM` if the
    /// total size overflows.
    pub fn new_in(count: u16, size: u32, align: usize, alloc: A) -> Result<Self, Errno> {
        if count == 0
            || size == 0
            || !align.is_power_of_two()
            || !(size as usize).is_multiple_of(align)
        {
            return Err(Errno::INVAL);
        }

        let bytes = (count as usize)
            .checked_mul(size as usize)
            .ok_or(Errno::NOMEM)?;
        let layout = Layout::from_size_align(bytes, align).map_err(|_| Errno::NOMEM)?;

        let mem = alloc
            .allocate(layout)
            .unwrap_or_else(|_| handle_alloc_error(layout))
            .cast::<u8>();

        Ok(Self {
            mem,
            count,
            size,
            align: align.trailing_zeros() as u8,
            alloc,
        })
    }

    pub const fn count(&self) -> u16 {
        self.count
    }

    pub const fn size(&self) -> u32 {
        self.size
    }

    pub const fn align(&self) -> usize {
        1 << self.align
    }

    /// The start of the block, which is also the start of buffer 0.
    pub const fn as_ptr(&self) -> NonNull<u8> {
        self.mem
    }

    /// The size of the whole block, e.g. to register it as one buffer.
    pub const fn len(&self) -> usize {
        self.count as usize * self.size as usize
    }

    /// The start of buffer `idx`, or `None` if it is out of bounds.
    pub const fn get(&self, idx: u16) -> Option<NonNull<u8>> {
        if idx < self.count {
            // SAFETY: just checked
            Some(unsafe { self.get_unchecked(idx) })
        } else {
            None
        }
    }

    /// The start of buffer `idx`.
    ///
    /// # Safety
    /// `idx` must be below [`Self::count`].
    pub const unsafe fn get_unchecked(&self, idx: u16) -> NonNull<u8> {
        debug_assert!(idx < self.count);
        // SAFETY: `idx < count`, so within the allocation
        unsafe { self.mem.add(idx as usize * self.size as usize) }
    }

    const fn layout(&self) -> Layout {
        // SAFETY: checked in `new_in`
        unsafe { Layout::from_size_align_unchecked(self.len(), self.align()) }
    }
}

impl<A: Allocator> Drop for BufBlock<A> {
    fn drop(&mut self) {
        // SAFETY: allocated in `new_in` with this layout
        unsafe { self.alloc.deallocate(self.mem, self.layout()) };
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn buffers_are_aligned_and_disjoint() {
        let block = BufBlock::new(4, 4096, 4096).unwrap();
        for idx in 0..4 {
            let buf = block.get(idx).unwrap();
            assert_eq!(buf.addr().get() % 4096, 0);
            assert_eq!(
                buf.addr().get() - block.as_ptr().addr().get(),
                idx as usize * 4096
            );
        }
        assert_eq!(block.get(4), None);
        assert_eq!(block.len(), 4 * 4096);
    }

    #[test]
    fn rejects_bad_layouts() {
        assert_eq!(BufBlock::new(0, 64, 64).err(), Some(Errno::INVAL));
        assert_eq!(BufBlock::new(4, 0, 64).err(), Some(Errno::INVAL));
        assert_eq!(BufBlock::new(4, 64, 48).err(), Some(Errno::INVAL));
        assert_eq!(BufBlock::new(4, 100, 64).err(), Some(Errno::INVAL));
    }
}
