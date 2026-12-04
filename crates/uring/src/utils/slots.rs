#[derive(Clone, Debug)]
pub struct Slots {
    free: Vec<u16>,
    next: u16,
    max: u16,
}

impl Slots {
    pub const fn new() -> Self {
        Self::with_max(u16::MAX)
    }

    pub const fn with_max(max: u16) -> Self {
        Self {
            free: Vec::new(),
            next: 0,
            max,
        }
    }

    pub fn get(&mut self) -> Option<u16> {
        if let Some(free) = self.free.pop() {
            return Some(free);
        }

        if self.next >= self.max {
            return None;
        }
        
        let next = self.next;
        self.next += 1;
        Some(next)
    }

    pub fn release(&mut self, slot: u16) {
        self.free.push(slot);
    }
}
