//! Like `cycle_fallback_partial_publication`, but the head that hands its claim to thread 1 is a
//! fixpoint query, and the `cycle_result` query is only a participant.
//!
//! Every call is unconditional: head -> middle -> tail -> between -> middle, and middle -> head.
//! `between` is always in the cycle, so it must return its fallback.

use crate::sync::thread;
use crate::{Knobs, KnobsDatabase};

#[salsa::tracked(returns(copy), cycle_initial = |_, _, _| 0)]
fn head(db: &dyn KnobsDatabase) -> u32 {
    middle(db)
}

#[salsa::tracked(returns(copy), cycle_initial = |_, _, _| 0)]
fn middle(db: &dyn KnobsDatabase) -> u32 {
    db.signal(1);
    db.wait_for(2);
    tail(db);
    head(db);
    0
}

#[salsa::tracked(returns(copy), cycle_initial = |_, _, _| 0)]
fn tail(db: &dyn KnobsDatabase) -> u32 {
    between(db) / 10
}

#[salsa::tracked(returns(copy), cycle_result = |_, _| 1)]
fn between(db: &dyn KnobsDatabase) -> u32 {
    middle(db) + 20
}

#[test_log::test]
fn participant_keeps_its_fallback() {
    // One thread, whichever query is called first.
    for first in [head, middle, tail, between] {
        let db = Knobs::default();
        db.signal(2);
        first(&db);
        assert_eq!(
            (head(&db), middle(&db), tail(&db), between(&db)),
            (0, 0, 0, 1)
        );
    }

    crate::sync::check(|| {
        let db = Knobs::default();
        let db2 = db.clone();
        db.signal_on_will_block(2);
        let worker = thread::spawn(move || tail(&db2));
        db.wait_for(1);
        assert_eq!(head(&db), 0);
        let worker = worker.join().unwrap();
        assert_eq!((worker, between(&db), tail(&db)), (0, 1, 0));
    });
}
