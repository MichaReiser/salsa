//! Thread T1 calls `ordinary`, which can't recover from a cycle, while T2 calls `head`. If the cycle
//! ends at `head`, `ordinary` returns the same value as with a single thread. T1 must not get the
//! provisional value that `ordinary` computed from the initial value of `head`.

use std::panic::{AssertUnwindSafe, catch_unwind};

use crate::sync::thread;
use crate::{Knobs, KnobsDatabase};

#[salsa::tracked(returns(copy), cycle_initial = |_, _, _| 0)]
fn head(db: &dyn KnobsDatabase) -> u32 {
    ordinary(db) | 2
}

#[salsa::tracked(returns(copy))]
fn ordinary(db: &dyn KnobsDatabase) -> u32 {
    db.signal(1);
    db.wait_for(2);
    head(db)
}

#[test]
fn does_not_return_a_provisional_value() {
    crate::sync::check(|| {
        let db_t1 = Knobs::default();
        let db_t2 = db_t1.clone();

        db_t2.signal_on_will_block(2);
        let t2 = thread::spawn(move || {
            db_t2.wait_for(1);
            catch_unwind(AssertUnwindSafe(|| head(&db_t2)))
        });

        // Panics if the cycle ends at `ordinary`.
        if let Ok(value) = catch_unwind(AssertUnwindSafe(|| ordinary(&db_t1))) {
            assert_eq!(value, 2);
        }
        if let Ok(value) = t2.join().unwrap() {
            assert_eq!(value, 2);
        }
    });
}
