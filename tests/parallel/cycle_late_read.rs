//! Three threads start at different queries of a cycle:
//!
//! ```text
//! head -> participant <-> nested -> head
//! ```
//!
//! `participant` only reads the initial value of `nested`, which reads `late` afterwards. It still
//! depends on `late`, because its result is only final if `nested` returns its initial value.

use salsa::Setter;

use crate::sync::thread;
use crate::{Knobs, KnobsDatabase};

#[salsa::input]
struct Input {
    #[returns(copy)]
    initial: bool,
    #[returns(copy)]
    late: bool,
}

#[salsa::tracked(returns(copy), cycle_initial = |db, _, _, input: Input| !input.initial(db))]
fn head(db: &dyn KnobsDatabase, input: Input) -> bool {
    participant(db, input);
    true
}

#[salsa::tracked(returns(copy), cycle_initial = |db, _, _, input: Input| input.initial(db))]
fn participant(db: &dyn KnobsDatabase, input: Input) -> bool {
    db.signal(1);
    db.wait_for(3);
    nested(db, input)
}

#[salsa::tracked(returns(copy), cycle_initial = |db, _, _, input: Input| input.initial(db))]
fn nested(db: &dyn KnobsDatabase, input: Input) -> bool {
    (participant(db, input) || head(db, input)) && input.late(db)
}

#[test]
fn participant_depends_on_late_read() {
    crate::sync::check(|| {
        let mut db = Knobs::default();
        let db_participant = db.clone();
        let db_nested = db.clone();
        let input = Input::new(&db, false, false);

        db.signal_on_will_block(2);
        let t1 = thread::spawn(move || participant(&db_participant, input));
        let t2 = thread::spawn(move || {
            db_nested.wait_for(1);
            nested(&db_nested, input)
        });
        db.wait_for(2);
        db.signal_on_will_block(3);
        assert!(head(&db, input));
        assert!(!t1.join().unwrap());
        assert!(!t2.join().unwrap());

        input.set_late(&mut db).to(true);
        assert!(participant(&db, input));
    });
}
