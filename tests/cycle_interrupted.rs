#![cfg(feature = "inventory")]

//! Tests for calling a cycle again after it panicked, in the same revision.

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
