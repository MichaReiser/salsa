//! Like `rv_head_finalized_while_used`, but `v` takes part in a cycle with `w` on T1, and its value
//! didn't change in the first round of that cycle. `r0` converges on T2 although it used the value of
//! that round, because the flag of `v`'s old memo says that `v` converged.
#![cfg(not(feature = "shuttle"))]
use crate::sync::thread;
use crate::{Knobs, KnobsDatabase};

fn initial(_: &dyn KnobsDatabase, _: salsa::Id, last: Option<&u32>) -> u32 {
    last.copied().unwrap_or(0)
}

#[salsa::tracked(returns(copy), cycle_initial = initial)]
fn r0(db: &dyn KnobsDatabase) -> u32 {
    g(db)
}

#[salsa::tracked(returns(copy), cycle_initial = initial)]
fn g(db: &dyn KnobsDatabase) -> u32 {
    if r0(db) == 0 {
        let value = h(db);
        db.signal(1);
        // `v` waits for `a`.
        db.wait_for(2);
        value.max(3)
    } else {
        let v = v(db);
        // `h` converges without `r0`, which releases `a`.
        v.max(h(db)).max(3)
    }
}

#[salsa::tracked(returns(copy), cycle_initial = initial)]
fn h(db: &dyn KnobsDatabase) -> u32 {
    a(db)
}

#[salsa::tracked(returns(copy), cycle_initial = initial)]
fn a(db: &dyn KnobsDatabase) -> u32 {
    if h(db) == 0 { r0(db).max(1) } else { 3 }
}

#[salsa::tracked(returns(copy), cycle_initial = initial)]
fn w(db: &dyn KnobsDatabase) -> u32 {
    v(db).max(1)
}

#[salsa::tracked(returns(copy), cycle_initial = initial)]
fn v(db: &dyn KnobsDatabase) -> u32 {
    let own = v(db);
    if w(db) == 0 {
        own
    } else {
        let value = own.max(a(db) + 10);
        db.signal(4);
        db.wait_for(3);
        value
    }
}

#[test]
fn converges_with_an_old_value_of_a_running_head() {
    let db = Knobs::default();
    let db1 = db.clone();
    let db2 = db.clone();
    db1.signal_on_will_block(2);
    let t1 = thread::spawn(move || {
        db1.wait_for(1);
        w(&db1)
    });
    let t2 = thread::spawn(move || {
        let value = r0(&db2);
        db2.signal(3);
        value
    });
    std::thread::sleep(std::time::Duration::from_millis(500));
    // Only relevant if T2 waits for `v`, which is fine.
    db.signal(3);
    let (t1, t2) = (t1.join().unwrap(), t2.join().unwrap());
    assert_eq!((t1, t2, v(&db), r0(&db)), (13, 13, 13, 13));
}

#[test]
fn fresh() {
    for first in [w, r0] {
        let db = Knobs::default();
        db.signal(9);
        first(&db);
        assert_eq!((w(&db), r0(&db)), (13, 13));
    }
}
