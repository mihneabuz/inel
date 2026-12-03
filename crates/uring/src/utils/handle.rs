use std::{mem::ManuallyDrop, ops::Deref, rc::Rc};

pub trait HandleDrop {
    fn handle_drop(&self);
}

#[derive(Debug)]
pub struct Owner<T>(ManuallyDrop<Rc<T>>);

impl<T> Owner<T> {
    pub fn new(value: T) -> Self {
        Self(ManuallyDrop::new(Rc::new(value)))
    }

    pub fn handles_count(&self) -> usize {
        Rc::strong_count(&self.0) - 1
    }

    pub fn has_handles(&self) -> bool {
        self.handles_count() > 0
    }

    pub fn into_inner(self) -> Option<T> {
        if self.has_handles() {
            return None;
        }

        let mut this = ManuallyDrop::new(self);
        unsafe { Rc::into_inner(ManuallyDrop::take(&mut this.0)) }
    }
}

impl<T: HandleDrop> Owner<T> {
    pub fn new_handle(&self) -> Handle<T> {
        Handle(ManuallyDrop::new(Rc::clone(&self.0)))
    }
}

impl<T: HandleDrop> Deref for Owner<T> {
    type Target = T;

    fn deref(&self) -> &Self::Target {
        &self.0
    }
}

impl<T> Drop for Owner<T> {
    fn drop(&mut self) {
        if !self.has_handles() {
            unsafe { ManuallyDrop::drop(&mut self.0) };
        }
    }
}

#[derive(Debug)]
pub struct Handle<T: HandleDrop>(ManuallyDrop<Rc<T>>);

impl<T: HandleDrop> Handle<T> {
    pub fn into_raw(self) -> *const T {
        let mut this = ManuallyDrop::new(self);
        unsafe { Rc::into_raw(ManuallyDrop::take(&mut this.0)) }
    }

    pub unsafe fn from_raw(raw: *const T) -> Self {
        unsafe { Self(ManuallyDrop::new(Rc::from_raw(raw))) }
    }
}

impl<T: HandleDrop> Deref for Handle<T> {
    type Target = T;

    fn deref(&self) -> &Self::Target {
        &self.0
    }
}

impl<T: HandleDrop> Clone for Handle<T> {
    fn clone(&self) -> Self {
        Self(ManuallyDrop::new(Rc::clone(&self.0)))
    }
}

impl<T: HandleDrop> Drop for Handle<T> {
    fn drop(&mut self) {
        if Rc::strong_count(&self.0) == 2 {
            self.0.handle_drop();
        }
        unsafe { ManuallyDrop::drop(&mut self.0) };
    }
}
