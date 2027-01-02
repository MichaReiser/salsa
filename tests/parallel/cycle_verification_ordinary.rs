//! T2 verifies the cycle of `head` and `participant`, which executes `ordinary`. `ordinary` now calls
//! `caller`, which T1 executes. T1 then continues with `participant`, and finds that `ordinary` waits
//! for T1. This isn't a cycle at `ordinary`, which couldn't recover from it, because only `participant`
//! calls it. T2 has to stop verifying instead.

use salsa::Setter;

use crate::sync::thread;
use crate::{Knobs, KnobsDatabase};

#[salsa::input]
struct Input {
    #[returns(copy)]
    linked: bool,
}

fn last(_: &dyn KnobsDatabase, _: salsa::Id, last: Option<&u32>, _: Input) -> u32 {
    last.copied().unwrap_or(0)
}

#[salsa::tracked(returns(copy), cycle_initial = last)]
fn head(db: &dyn KnobsDatabase, input: Input) -> u32 {
    participant(db, input)
}

#[salsa::tracked(returns(copy), cycle_initial = last)]
fn participant(db: &dyn KnobsDatabase, input: Input) -> u32 {
    head(db, input).max(ordinary(db, input))
}

#[salsa::tracked(returns(copy))]
fn ordinary(db: &dyn KnobsDatabase, input: Input) -> u32 {
    if input.linked(db) {
        caller(db, input)
    } else {
        1
    }
}

#[salsa::tracked(returns(copy), cycle_initial = last)]
fn caller(db: &dyn KnobsDatabase, input: Input) -> u32 {
    db.signal(1);
    db.wait_for(2);
    participant(db, input).max(2)
}

#[test]
fn no_cycle_at_ordinary_query() {
    crate::sync::check(|| {
        let mut db_t1 = Knobs::default();
        let input = Input::new(&db_t1, false);
        assert_eq!(head(&db_t1, input), 1);

        input.set_linked(&mut db_t1).to(true);
        let db_t2 = db_t1.clone();
        db_t2.signal_on_will_block(2);
        let t1 = thread::spawn(move || caller(&db_t1, input));
        let t2 = thread::spawn(move || {
            db_t2.wait_for(1);
            head(&db_t2, input)
        });
        assert_eq!(t1.join().unwrap(), 2);
        assert_eq!(t2.join().unwrap(), 2);
    });
}
