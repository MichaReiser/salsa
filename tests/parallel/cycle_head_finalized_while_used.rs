//! T1 runs `v`, which waits for `a`. `a`'s lock belongs to `r0` on T2 because `a` read `r0` in the
//! first round. In the second round `a` only depends on `h`, and `h` completes on its own. That
//! releases `a` and wakes T1 although `g` on T2 already read `v`'s initial value.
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
        value
    } else {
        let v = v(db);
        // `h` converges without `r0`, which releases `a`.
        let h = h(db);
        db.wait_for(3);
        v.max(h)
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
    a(db) + 10
}

#[test]
fn head_completes_while_its_initial_value_is_used() {
    let db = Knobs::default();
    let db1 = db.clone();
    let db2 = db.clone();
    db1.signal_on_will_block(2);
    let t1 = thread::spawn(move || {
        db1.wait_for(1);
        let value = v(&db1);
        db1.signal(3);
        value
    });
    let t2 = thread::spawn(move || r0(&db2));
    let (t1, t2) = (t1.join(), t2.join());
    let show = |r: std::thread::Result<u32>| {
        r.map_err(|e| {
            e.downcast_ref::<String>().cloned().unwrap_or_else(|| {
                format!(
                    "{:?} {:?}",
                    e.downcast_ref::<&str>(),
                    e.downcast_ref::<salsa::Cancelled>()
                )
            })
        })
    };
    assert_eq!((show(t1), show(t2)), (Ok(13), Ok(13)));
    assert_eq!((v(&db), r0(&db)), (13, 13));
}

#[test]
fn fresh() {
    for first in [v, r0] {
        let db = Knobs::default();
        db.signal(9);
        first(&db);
        assert_eq!((v(&db), r0(&db)), (13, 13));
    }
}
