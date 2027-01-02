//! Like `claim_during_unwind`, but the destructor verifies a converged cycle. That succeeds, yet the
//! thread that waits for the verification is told that it panicked.
#![cfg(not(feature = "shuttle"))]
use crate::{Knobs, KnobsDatabase};
use salsa::Setter;

#[salsa::input]
struct Input {
    #[returns(copy)]
    value: u32,
}

#[salsa::tracked(returns(copy), cycle_initial = |_, _, _, _| 0)]
fn head(db: &dyn KnobsDatabase, input: Input) -> u32 {
    head(db, input).max(dependency(db, input))
}

#[salsa::tracked(returns(copy))]
fn dependency(db: &dyn KnobsDatabase, input: Input) -> u32 {
    if input.value(db) == 1 {
        db.signal(1);
        db.wait_for(2);
    }
    42
}

#[test]
fn successful_verification_wakes_readers_normally() {
    struct ReadOnDrop(Knobs, Input);

    impl Drop for ReadOnDrop {
        fn drop(&mut self) {
            assert_eq!(head(&self.0, self.1), 42);
        }
    }

    let mut db = Knobs::default();
    let input = Input::new(&db, 0);
    assert_eq!(head(&db, input), 42);
    input.set_value(&mut db).to(1);
    let other = db.clone();
    db.signal_on_will_block(2);
    let owner = std::thread::spawn(move || {
        let _read = ReadOnDrop(other, input);
        std::panic::resume_unwind(Box::new("unrelated panic"));
    });

    db.wait_for(1);
    let result = salsa::Cancelled::catch(std::panic::AssertUnwindSafe(|| head(&db, input)));
    assert_eq!(result.unwrap(), 42);
    assert!(owner.join().is_err());
}
