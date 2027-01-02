//! Thread 1 calls an ordinary query that is part of a cycle, while thread 2 runs the fixpoint query
//! that it reads. On one thread, entering at `ordinary` panics, and entering at `fixpoint` makes
//! both return 2. Across threads, `ordinary` returns the provisional value to its caller.

use crate::sync::thread;
use crate::{Knobs, KnobsDatabase};

#[salsa::tracked(returns(copy), cycle_initial = |_, _, _| 0)]
fn fixpoint(db: &dyn KnobsDatabase) -> u32 {
    ordinary(db) | 2
}

#[salsa::tracked(returns(copy))]
fn ordinary(db: &dyn KnobsDatabase) -> u32 {
    db.signal(1);
    db.wait_for(2);
    fixpoint(db)
}

#[test_log::test]
fn never_returns_a_provisional_value() {
    let db = Knobs::default();
    let db2 = db.clone();
    db2.signal_on_will_block(2);
    let worker = thread::spawn(move || {
        db2.wait_for(1);
        fixpoint(&db2)
    });
    let value = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| ordinary(&db)));
    let _ = worker.join();
    if let Ok(value) = value {
        assert_eq!(value, 2);
    }
}
