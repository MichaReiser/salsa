//! T2 iterates over `outer` and reads the initial value of `waiting`, which T1 executes:
//!
//! ```text
//! outer -> middle -> head <-> participant -> outer
//! middle -> waiting -> participant
//! ```
//!
//! `participant` only reads `outer` in the first iteration. In the second iteration of `outer`, `head`
//! converges without it, which also finalizes `participant` and wakes T1. `outer` must not converge
//! with the initial value of `waiting`, even though T1 then replaces it with a final result.

use crate::sync::thread;
use crate::{Knobs, KnobsDatabase};

fn last(_: &dyn KnobsDatabase, _: salsa::Id, last: Option<&u32>) -> u32 {
    last.copied().unwrap_or(0)
}

#[salsa::tracked(returns(copy), cycle_initial = last)]
fn outer(db: &dyn KnobsDatabase) -> u32 {
    middle(db)
}

#[salsa::tracked(returns(copy), cycle_initial = last)]
fn middle(db: &dyn KnobsDatabase) -> u32 {
    if outer(db) == 0 {
        let value = head(db);
        db.signal(1);
        db.wait_for(2);
        value
    } else {
        let waiting = waiting(db);
        let head = head(db);
        db.wait_for(3);
        waiting.max(head)
    }
}

#[salsa::tracked(returns(copy), cycle_initial = last)]
fn head(db: &dyn KnobsDatabase) -> u32 {
    participant(db)
}

#[salsa::tracked(returns(copy), cycle_initial = last)]
fn participant(db: &dyn KnobsDatabase) -> u32 {
    if head(db) == 0 { outer(db).max(1) } else { 3 }
}

#[salsa::tracked(returns(copy), cycle_initial = last)]
fn waiting(db: &dyn KnobsDatabase) -> u32 {
    participant(db) + 10
}

#[test]
fn outer_reads_the_final_value() {
    crate::sync::check(|| {
        let db_t1 = Knobs::default();
        let db_t2 = db_t1.clone();

        db_t1.signal_on_will_block(2);
        let t1 = thread::spawn(move || {
            db_t1.wait_for(1);
            let value = waiting(&db_t1);
            db_t1.signal(3);
            value
        });
        let t2 = thread::spawn(move || outer(&db_t2));

        assert_eq!(t1.join().unwrap(), 13);
        assert_eq!(t2.join().unwrap(), 13);
    });
}
