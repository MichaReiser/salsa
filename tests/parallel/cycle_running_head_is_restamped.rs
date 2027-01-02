//! Like `rv_head_finalized_while_used`, but T1 is still running `v` when `r0` iterates on T2. `r0`
//! takes `v` for a nested head and advances the stamp of `v`'s initial value from 0 to 2. `p` then
//! reads that value with the stamp that `v` itself gives to the result of its second round. In the
//! third round, `v` reuses `p`'s result of the first and "converges".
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
        db.wait_for(3);
        value
    } else {
        // In the second round, `v` is a cycle head. In the third, this waits for T1.
        let v = v(db);
        // `h` converges without `r0`, which releases `a`.
        v.max(h(db))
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
fn v(db: &dyn KnobsDatabase) -> u32 {
    let last = v(db);
    let a = a(db);
    // T2 waits for `v`.
    db.wait_for(4);
    if last == 3 {
        // The second round doesn't read `p`, so the third finds its result of the first.
        4
    } else {
        last.max(a).max(p(db) + 1).min(20)
    }
}

#[salsa::tracked(returns(copy), cycle_initial = initial)]
fn p(db: &dyn KnobsDatabase) -> u32 {
    v(db)
}

#[test]
fn running_head_converges_too_early() {
    let db = Knobs::default();
    let db1 = db.clone();
    let db2 = db.clone();
    db1.signal_on_will_block(2);
    let t1 = thread::spawn(move || {
        db1.wait_for(1);
        v(&db1)
    });
    let t2 = thread::spawn(move || r0(&db2));
    db.wait_for(2);
    // All handles share this setting.
    db.signal_on_will_block(4);
    db.signal(3);
    let (t1, t2) = (t1.join().unwrap(), t2.join().unwrap());
    assert_eq!((t1, t2), (20, 20));
}

#[test]
fn fresh() {
    for first in [v, r0] {
        let db = Knobs::default();
        db.signal(9);
        first(&db);
        assert_eq!((v(&db), r0(&db)), (20, 20));
    }
}
