use std::cell::Cell;

const BITS: usize = u64::BITS as usize;

pub struct BitSet {
    slots: Box<[Cell<u64>]>,
}

const fn mask(bit: u16) -> u64 {
    1 << (bit as usize % BITS)
}

impl BitSet {
    pub fn new(len: u16) -> Self {
        Self {
            slots: (0..len.div_ceil(BITS as u16))
                .map(|_| Cell::new(0))
                .collect(),
        }
    }

    const fn slot(&self, bit: u16) -> &Cell<u64> {
        &self.slots[(bit as usize).div_euclid(BITS)]
    }

    pub const fn check(&self, bit: u16) -> bool {
        self.slot(bit).get() & mask(bit) != 0
    }

    pub fn set(&self, bit: u16) {
        self.slot(bit).update(|slot| slot | mask(bit));
    }

    pub fn unset(&self, bit: u16) {
        self.slot(bit).update(|slot| slot & !mask(bit));
    }

    pub fn take(&self, bit: u16) -> bool {
        let set = self.check(bit);
        self.unset(bit);
        set
    }
}
