//! The V8 slot tables of one thread's coroutines, cut from chunks of their own. A stack that is
//! kept for reuse keeps its table, and a table allocated on its own would pin a page of the heap
//! that a burst of coroutines filled.

use std::cell::{Cell, RefCell};
use std::rc::Rc;

use crate::ffi;

/// Tables in one chunk.
const TABLES: usize = 512;

type Chunk = Rc<[Cell<usize>]>;

thread_local! {
    /// The tables no stack holds, as their chunk and their first slot in it.
    static FREE: RefCell<Vec<(Chunk, usize)>> = const { RefCell::new(Vec::new()) };
}

/// A coroutine's V8 slot table. `Cell` because V8 writes it through a raw pointer.
pub(crate) struct Slots {
    chunk: Chunk,
    start: usize,
    /// Whether dropping it frees the table; false for [`Slots::share`]'s copy.
    owned: bool,
}

impl Slots {
    /// A zeroed table.
    pub(crate) fn take() -> Self {
        let (chunk, start) = FREE.with_borrow_mut(|free| {
            free.pop().unwrap_or_else(|| {
                let len = count();
                let chunk: Chunk = (0..len * TABLES).map(|_| Cell::new(0)).collect();
                free.extend((1..TABLES).rev().map(|i| (chunk.clone(), i * len)));
                (chunk, 0)
            })
        });
        let slots = Slots { chunk, start, owned: true };
        slots.iter().for_each(|slot| slot.set(0));
        slots
    }

    /// The same table again, for the negative control of the tests.
    pub(crate) fn share(&self) -> Self {
        Slots { chunk: self.chunk.clone(), start: self.start, owned: false }
    }

    pub(crate) fn as_ptr(&self) -> *mut usize {
        (**self).as_ptr() as *mut usize
    }
}

impl std::ops::Deref for Slots {
    type Target = [Cell<usize>];

    fn deref(&self) -> &[Cell<usize>] {
        &self.chunk[self.start..self.start + count()]
    }
}

impl Drop for Slots {
    fn drop(&mut self) {
        if self.owned {
            // A thread that is exiting frees its chunks instead.
            let _ = FREE.try_with(|free| free.borrow_mut().push((self.chunk.clone(), self.start)));
        }
    }
}

fn count() -> usize {
    // SAFETY: returns a constant.
    unsafe { ffi::v8_coroutine_slot_count() }
}
