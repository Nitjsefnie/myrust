// Copyright (c) 2026, the myrust authors.

//! A way out of a computation that lasts: its long loops ask whether it is still wanted, and end early if not.

use std::cell::{Cell, RefCell};

thread_local! {
    static IS_UNWANTED: RefCell<Option<Box<dyn Fn() -> bool>>> = const { RefCell::new(None) };
    static IS_STOPPED: Cell<bool> = const { Cell::new(false) };
}

/// Ends the asking, even where `work` panics.
struct Asking;

impl Drop for Asking {
    fn drop(&mut self) {
        IS_UNWANTED.set(None);
        IS_STOPPED.set(false);
    }
}

/// What `work` gives, or `None` if `is_unwanted` said so meanwhile: then it is not whole.
pub fn interruptible<T>(is_unwanted: impl Fn() -> bool + 'static, work: impl FnOnce() -> T) -> Option<T> {
    let _asking = Asking;
    IS_UNWANTED.set(Some(Box::new(is_unwanted)));
    let found = work();
    (!IS_STOPPED.get()).then_some(found)
}

/// Whether the loop that asks should end. Once it is so, it stays so.
pub(crate) fn is_stopped() -> bool {
    let is_unwanted = || IS_UNWANTED.with_borrow(|ask| ask.as_ref().is_some_and(|ask| ask()));
    IS_STOPPED.get() || is_unwanted() && !IS_STOPPED.replace(true)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::buffer::{PointShape, Strategies, buffer};
    use crate::{Geometry, Point};

    #[test]
    fn a_buffer_ends_early_wherever_it_is_asked() {
        let points = (0..60)
            .map(|i| Point::new(f64::from(i % 8), f64::from(i / 8)))
            .collect();
        let geometry = Geometry::Multipoint(points);
        let strategies = Strategies {
            distance: 1.5,
            point: Some(PointShape::Circle(12)),
            ..Strategies::default()
        };
        let run = |most: usize| {
            let asked = Cell::new(0);
            let is_unwanted = move || asked.replace(asked.get() + 1) >= most;
            interruptible(is_unwanted, || buffer(&geometry, None, &strategies).is_ok())
        };
        let mut most = 0;
        while run(most).is_none() {
            most = most * 5 / 4 + 1;
        }
        assert!(most > 1000, "asked only {most} times");
        assert_eq!(run(usize::MAX), Some(true));
        assert!(!is_stopped());
    }
}
