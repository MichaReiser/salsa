//! T2 verifies the converged cycle of `x` and `root`, which re-executes the ordinary query `d`
//! without `x` being claimed or running. `d` now calls `z`, which T1 runs. T1 continues with `x` and
//! finds `d` claimed by a thread that waits for it. `d` can't recover from a cycle, so T1 panics.
//! No cycle ends at `d` in any single-threaded order: only `x` calls it.
#![cfg(not(feature = "shuttle"))]
use crate::sync::thread;
use crate::{Knobs, KnobsDatabase};
use salsa::Setter;

#[salsa::input]
struct Input {
    #[returns(copy)]
    calls_z: bool,
}

fn initial(_: &dyn KnobsDatabase, _: salsa::Id, last: Option<&u32>, _: Input) -> u32 {
    last.copied().unwrap_or(0)
}

#[salsa::tracked(returns(copy), cycle_initial = initial)]
fn root(db: &dyn KnobsDatabase, input: Input) -> u32 {
    x(db, input)
}

#[salsa::tracked(returns(copy), cycle_initial = initial)]
fn x(db: &dyn KnobsDatabase, input: Input) -> u32 {
    root(db, input).max(d(db, input))
}

#[salsa::tracked(returns(copy))]
fn d(db: &dyn KnobsDatabase, input: Input) -> u32 {
    if input.calls_z(db) { z(db, input) } else { 1 }
}

#[salsa::tracked(returns(copy), cycle_initial = initial)]
fn z(db: &dyn KnobsDatabase, input: Input) -> u32 {
    db.signal(1);
    // T2 is waiting for this query.
    db.wait_for(2);
    x(db, input).max(2)
}

type Query = fn(&dyn KnobsDatabase, Input) -> u32;

fn check(first: Query, verifier: Query) {
    let mut db = Knobs::default();
    let input = Input::new(&db, false);
    assert_eq!(first(&db, input), 1);
    input.set_calls_z(&mut db).to(true);

    let db1 = db.clone();
    let db2 = db.clone();
    db2.signal_on_will_block(2);
    let t1 = thread::spawn(move || z(&db1, input));
    let t2 = thread::spawn(move || {
        db2.wait_for(1);
        verifier(&db2, input)
    });
    let (t1, t2) = (t1.join(), t2.join());
    if let Err(payload) = t1 {
        std::panic::resume_unwind(payload);
    }
    assert_eq!((t1.unwrap(), t2.unwrap()), (2, 2));
}

#[test]
fn head_first_then_head() {
    check(root, root);
}

#[test]
fn head_first_then_member() {
    check(root, x);
}

#[test]
fn member_first_then_head() {
    check(x, root);
}

#[test]
fn member_first_then_member() {
    check(x, x);
}

#[test]
fn single_threaded() {
    for first in [root, x] {
        for second in [root, x, z] {
            let mut db = Knobs::default();
            db.signal(2);
            let input = Input::new(&db, false);
            assert_eq!(first(&db, input), 1);
            input.set_calls_z(&mut db).to(true);
            assert_eq!(second(&db, input), 2);
        }
    }
}
