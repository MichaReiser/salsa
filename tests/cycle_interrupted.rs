#![cfg(feature = "inventory")]

//! Tests for calling a cycle again after it panicked, in the same revision.

mod date {
    //! A solve that panics replaces the last final results. The next solve must still report when
    //! the input that invalidated them changed.

    use salsa::{Database, Durability, Setter};
    use std::panic::{AssertUnwindSafe, catch_unwind};
    use std::sync::atomic::{AtomicBool, Ordering};

    static PANIC: AtomicBool = AtomicBool::new(false);

    #[salsa::input]
    struct Input {
        #[returns(copy)]
        seed: bool,
        #[returns(copy)]
        low: bool,
    }

    #[salsa::tracked(returns(copy), cycle_initial = |_, _, _, _| false)]
    fn a(db: &dyn Database, input: Input) -> bool {
        let value = b(db, input);
        assert!(!PANIC.load(Ordering::Relaxed), "expected");
        value || input.seed(db)
    }

    #[salsa::tracked(returns(copy), cycle_initial = |_, _, _, _| false)]
    fn b(db: &dyn Database, input: Input) -> bool {
        a(db, input) || input.low(db)
    }

    #[salsa::tracked(returns(copy))]
    fn caller(db: &dyn Database, input: Input) -> bool {
        b(db, input)
    }

    #[test]
    fn caller_notices_the_lower_durability() {
        let mut db = salsa::DatabaseImpl::new();
        let input = Input::builder(true, true)
            .seed_durability(Durability::HIGH)
            .new(&db);
        assert!(caller(&db, input));

        // `a` and `b` stay `true`, now because of the LOW input. Entering through `a`, neither reads
        // `seed`. Each panicking solve only leaves the initial value of its head.
        input.set_seed(&mut db).to(false);
        for entry in [b, a] {
            PANIC.store(true, Ordering::Relaxed);
            assert!(catch_unwind(AssertUnwindSafe(|| entry(&db, input))).is_err());
            PANIC.store(false, Ordering::Relaxed);
        }
        assert!(a(&db, input));
        assert!(caller(&db, input));

        input.set_low(&mut db).to(false);
        assert!(!a(&db, input));
        assert!(!caller(&db, input));
    }
}

mod leftover {
    //! Results of the solve that panicked don't belong to the next one.

    use std::panic::{AssertUnwindSafe, catch_unwind};
    use std::sync::atomic::{AtomicBool, Ordering};

    static PANIC: AtomicBool = AtomicBool::new(true);

    #[salsa::tracked]
    struct Item<'db> {}

    #[salsa::tracked(returns(copy), specify)]
    fn specified<'db>(_db: &'db dyn salsa::Database, _item: Item<'db>) -> u32 {
        0
    }

    #[salsa::tracked(returns(copy), cycle_initial = |_, _, _| 0)]
    fn head(db: &dyn salsa::Database) -> u32 {
        participant(db);
        assert!(!PANIC.load(Ordering::Relaxed), "expected");
        // Remember if `specifies` ever returned 0.
        if specifies(db) == 0 || head(db) == 2 {
            2
        } else {
            1
        }
    }

    #[salsa::tracked(returns(copy))]
    fn participant(db: &dyn salsa::Database) -> u32 {
        head(db)
    }

    #[salsa::tracked(returns(copy))]
    fn specifies(db: &dyn salsa::Database) -> u32 {
        // Uses the initial value of `head`.
        participant(db);
        let item = Item::new(db);
        specified::specify(db, item, 1);
        // Starting `head` again must not outdate the value that was just assigned.
        head(db);
        specified(db, item)
    }

    #[test]
    fn is_not_reused() {
        let db = salsa::DatabaseImpl::new();
        assert!(catch_unwind(AssertUnwindSafe(|| head(&db))).is_err());
        PANIC.store(false, Ordering::Relaxed);
        assert_eq!(head(&db), 1);
    }
}
