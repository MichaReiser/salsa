#![cfg(feature = "inventory")]

//! Calls the queries of a cycle again after one of them panicked, in the same revision.

use salsa::{Database, DatabaseImpl, Durability, Setter};
use std::panic::{AssertUnwindSafe, catch_unwind, panic_any};
use std::sync::atomic::{AtomicBool, Ordering::Relaxed};

/// Panics the first time a query calls this after [`catch_panic`].
fn panic_once(panics: &AtomicBool) {
    if panics.swap(false, Relaxed) {
        panic_any("expected");
    }
}

fn catch_panic<R>(panics: &AtomicBool, f: impl FnOnce() -> R) {
    panics.store(true, Relaxed);
    let payload = catch_unwind(AssertUnwindSafe(f)).err().unwrap();
    assert_eq!(payload.downcast_ref(), Some(&"expected"));
}

fn last(_: &dyn Database, _: salsa::Id, last: Option<&u32>) -> u32 {
    last.copied().unwrap_or(0)
}

mod nested_cycle {
    use super::*;

    static PANICS: AtomicBool = AtomicBool::new(false);

    #[salsa::tracked(returns(copy), cycle_initial = last)]
    fn outer(db: &dyn Database) -> u32 {
        middle(db);
        panic_once(&PANICS);
        0
    }

    #[salsa::tracked(returns(copy), cycle_initial = last)]
    fn middle(db: &dyn Database) -> u32 {
        inner(db);
        outer(db)
    }

    #[salsa::tracked(returns(copy), cycle_initial = last)]
    fn inner(db: &dyn Database) -> u32 {
        let value = participant(db);
        middle(db);
        value.max(1)
    }

    #[salsa::tracked(returns(copy), cycle_initial = last)]
    fn participant(db: &dyn Database) -> u32 {
        if inner(db) == 0 { 0 } else { 2 }
    }

    /// `inner` and `participant` only read the initial value of `middle`, which completed before
    /// `outer` panicked. The next call must not continue from their provisional results.
    #[test]
    fn provisional_results_are_not_continued() {
        let db = DatabaseImpl::new();
        catch_panic(&PANICS, || outer(&db));
        assert_eq!((middle(&db), inner(&db), participant(&db)), (0, 2, 2));
    }
}

mod tracked_struct {
    use super::*;

    static PANICS: AtomicBool = AtomicBool::new(false);

    #[salsa::input]
    struct Input {
        #[returns(copy)]
        linked: bool,
    }

    #[salsa::tracked]
    struct Item<'db> {
        #[tracked]
        #[returns(copy)]
        value: u32,
    }

    #[salsa::tracked(returns(copy), cycle_initial = |_, _, _, _| 0)]
    fn head(db: &dyn Database, input: Input) -> u32 {
        if participant(db, input) == 0 {
            creates_item(db, input);
        }
        1
    }

    #[salsa::tracked(returns(copy), cycle_initial = |_, _, _, _| 0)]
    fn participant(db: &dyn Database, input: Input) -> u32 {
        head(db, input);
        1
    }

    #[salsa::tracked(returns(copy))]
    fn creates_item(db: &dyn Database, input: Input) -> Item<'_> {
        let value = if input.linked(db) { head(db, input) } else { 7 };
        let item = Item::new(db, value);
        panic_once(&PANICS);
        item
    }

    /// The execution that panicked updated the field with a provisional value.
    #[test]
    fn field_is_updated_again() {
        let mut db = DatabaseImpl::new();
        let input = Input::new(&db, false);
        assert_eq!(creates_item(&db, input).value(&db), 7);

        input.set_linked(&mut db).to(true);
        catch_panic(&PANICS, || participant(&db, input));
        assert_eq!(head(&db, input), 1);
        assert_eq!(creates_item(&db, input).value(&db), 1);
    }
}

mod changed_at {
    use super::*;

    static PANICS: AtomicBool = AtomicBool::new(false);

    #[salsa::input]
    struct Input {
        #[returns(copy)]
        high: bool,
        #[returns(copy)]
        low: bool,
    }

    #[salsa::tracked(returns(copy), cycle_initial = |_, _, _, _| false)]
    fn a(db: &dyn Database, input: Input) -> bool {
        let value = b(db, input);
        panic_once(&PANICS);
        value || input.high(db)
    }

    #[salsa::tracked(returns(copy), cycle_initial = |_, _, _, _| false)]
    fn b(db: &dyn Database, input: Input) -> bool {
        a(db, input) || input.low(db)
    }

    #[salsa::tracked(returns(copy))]
    fn caller(db: &dyn Database, input: Input) -> bool {
        b(db, input)
    }

    /// The initial values that are left after the panics replaced the results of the first revision,
    /// so nothing can be compared with these anymore.
    #[test]
    fn caller_notices_the_lower_durability() {
        let mut db = DatabaseImpl::new();
        let input = Input::builder(true, true)
            .high_durability(Durability::HIGH)
            .new(&db);
        assert!(caller(&db, input));

        // Both stay `true`, now because of `low`. Starting at `a`, no query reads `high`.
        input.set_high(&mut db).to(false);
        catch_panic(&PANICS, || b(&db, input));
        catch_panic(&PANICS, || a(&db, input));
        assert!(a(&db, input));
        assert!(caller(&db, input));

        input.set_low(&mut db).to(false);
        assert!(!a(&db, input));
        assert!(!caller(&db, input));
    }
}
