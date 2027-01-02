#![cfg(feature = "inventory")]

//! The caller of a query has to notice if the query's result changed because it entered or left a
//! cycle, or because another query of the cycle changed.

mod changed_entry {
    use salsa::{Database, Durability, Setter};

    #[salsa::input]
    struct Input {
        #[returns(copy)]
        seed: bool,
        #[returns(copy)]
        low: bool,
    }

    #[salsa::tracked(returns(copy), cycle_initial = |db, _, _, i: Input| i.seed(db))]
    fn a(db: &dyn Database, input: Input) -> bool {
        b(db, input)
    }

    #[salsa::tracked(returns(copy), cycle_initial = |_, _, _, _| false)]
    fn b(db: &dyn Database, input: Input) -> bool {
        a(db, input) || input.low(db)
    }

    #[salsa::tracked(returns(copy))]
    fn caller(db: &dyn Database, input: Input) -> bool {
        a(db, input)
    }

    #[test]
    fn new_entry_drops_the_changed_input() {
        let mut db = salsa::DatabaseImpl::new();
        let input = Input::new(&db, true, false);
        assert!(caller(&db, input));

        // Entering through B uses false as the initial value and skips A's `cycle_initial`.
        input.set_seed(&mut db).to(false);
        assert!(!b(&db, input));
        assert!(!caller(&db, input));
    }

    #[test]
    fn equal_result_with_lower_durability_updates_the_caller() {
        let mut db = salsa::DatabaseImpl::new();
        let input = Input::builder(true, true)
            .seed_durability(Durability::HIGH)
            .new(&db);
        assert!(caller(&db, input));

        // The result stays true, now because of the LOW input.
        input.set_seed(&mut db).to(false);
        assert!(b(&db, input));
        assert!(caller(&db, input));

        input.set_low(&mut db).to(false);
        assert!(!b(&db, input));
        assert!(!caller(&db, input));
    }
}

mod fallback {
    use salsa::{Database, Setter};

    #[salsa::input]
    struct Input {
        #[returns(copy)]
        linked: bool,
    }

    #[salsa::tracked(returns(copy), cycle_result = |_, _, _| 0)]
    fn a(db: &dyn Database, input: Input) -> u32 {
        if input.linked(db) {
            b(db, input)
        } else {
            a(db, input)
        }
    }

    #[salsa::tracked(returns(copy), cycle_result = |_, _, _| 0)]
    fn b(db: &dyn Database, input: Input) -> u32 {
        a(db, input) + 1
    }

    #[salsa::tracked(returns(copy))]
    fn caller(db: &dyn Database, input: Input) -> u32 {
        b(db, input) + 10
    }

    #[test]
    fn leaving_the_cycle_replaces_the_fallback() {
        let mut db = salsa::DatabaseImpl::new();
        let input = Input::new(&db, true);
        assert_eq!(a(&db, input), 0);
        assert_eq!(caller(&db, input), 10);

        // `a` now only calls itself and still returns its fallback. `b` is no
        // longer in a cycle, so its body result replaces its fallback.
        input.set_linked(&mut db).to(false);
        assert_eq!(a(&db, input), 0);
        assert_eq!(caller(&db, input), 11);
    }
}

mod tracked_struct {
    use salsa::{Database, Setter};

    #[salsa::input]
    struct Input {
        #[returns(copy)]
        linked: bool,
    }

    #[salsa::tracked(debug)]
    struct Flag<'db> {
        #[tracked]
        #[returns(copy)]
        on: bool,
    }

    #[salsa::tracked(returns(copy), cycle_initial = |_, _, _, _| false)]
    fn a(db: &dyn Database, input: Input) -> bool {
        input.linked(db) && b(db, input).on(db)
    }

    #[salsa::tracked(returns(copy))]
    fn b(db: &dyn Database, input: Input) -> Flag<'_> {
        Flag::new(db, a(db, input))
    }

    #[salsa::tracked(returns(copy))]
    fn caller(db: &dyn Database, input: Input) -> Flag<'_> {
        b(db, input)
    }

    #[test]
    fn leaving_the_cycle_recreates_the_struct() {
        let mut db = salsa::DatabaseImpl::new();
        let input = Input::new(&db, true);
        assert!(!a(&db, input));
        assert_eq!(caller(&db, input), b(&db, input));

        input.set_linked(&mut db).to(false);
        assert!(!a(&db, input));
        assert_eq!(caller(&db, input), b(&db, input));
    }

    /// Always `true`, and only the first iteration calls `creates`.
    #[salsa::tracked(returns(copy), cycle_initial = |_, _, _, _| false)]
    fn head(db: &dyn Database, input: Input) -> bool {
        if input.linked(db) && !head(db, input) {
            creates(db, input);
        }
        true
    }

    #[salsa::tracked(returns(copy))]
    fn creates(db: &dyn Database, input: Input) -> Flag<'_> {
        Flag::new(db, head(db, input))
    }

    #[salsa::tracked(returns(copy))]
    fn creates_caller(db: &dyn Database, input: Input) -> Flag<'_> {
        creates(db, input)
    }

    /// `creates` creates another struct in the first iteration, and again when it executes
    /// with the final value of `head`, even though that value didn't change.
    #[test]
    fn struct_was_replaced_in_the_first_iteration() {
        let mut db = salsa::DatabaseImpl::new();
        let input = Input::new(&db, false);
        creates_caller(&db, input);

        input.set_linked(&mut db).to(true);
        head(&db, input);
        let flag = creates(&db, input);
        assert_eq!(creates_caller(&db, input), flag);
    }
}

mod only_called_in_the_first_iteration {
    use salsa::{Database, Durability, Setter};

    #[salsa::input]
    struct Input {
        #[returns(copy)]
        skip: bool,
    }

    #[salsa::tracked(returns(copy), cycle_initial = |_, _, _, _| false)]
    fn a(db: &dyn Database, input: Input) -> bool {
        let last = a(db, input);
        if !(last && input.skip(db)) {
            b(db, input);
        }
        true
    }

    #[salsa::tracked(returns(copy), cycle_result = |_, _, _| false)]
    fn b(db: &dyn Database, input: Input) -> bool {
        a(db, input)
    }

    #[salsa::tracked(returns(copy))]
    fn caller(db: &dyn Database, input: Input) -> bool {
        b(db, input)
    }

    #[test]
    fn provisional_memo_is_replaced() {
        let mut db = salsa::DatabaseImpl::new();
        let input = Input::new(&db, false);
        assert!(a(&db, input));
        assert!(!caller(&db, input));

        // Only the first iteration of `a` calls `b`, so `b` only has a provisional memo.
        input.set_skip(&mut db).to(true);
        assert!(a(&db, input));

        // `b` isn't in a cycle anymore and only reads `a`, which didn't change.
        db.synthetic_write(Durability::LOW);
        assert!(b(&db, input));
        assert!(caller(&db, input));
    }
}

mod evicted_after_the_cycle {
    use salsa::{Database, DatabaseImpl, Setter};

    #[salsa::input]
    struct Input {
        #[returns(copy)]
        linked: bool,
        #[returns(copy)]
        other: u32,
    }

    #[salsa::tracked(returns(copy), cycle_result = |_, _, _| 0)]
    fn a(db: &dyn Database, input: Input) -> u32 {
        if input.linked(db) {
            b(db, input);
        }
        a(db, input)
    }

    #[salsa::tracked(returns(copy), lru = 1, cycle_result = |_, _, _| 0)]
    fn b(db: &dyn Database, input: Input) -> u32 {
        a(db, input) + 1
    }

    #[salsa::tracked(returns(copy))]
    fn caller(db: &dyn Database, input: Input) -> u32 {
        b(db, input) + 10
    }

    #[salsa::tracked(returns(copy))]
    fn other_caller(db: &dyn Database, input: Input) -> u32 {
        b(db, input) + 20
    }

    fn evict_b(db: &mut DatabaseImpl, other: Input) {
        b(db, other);
        other.set_other(db).to(1);
    }

    #[test]
    fn caller_skips_the_revision_of_the_change() {
        let mut db = DatabaseImpl::new();
        let input = Input::new(&db, true, 0);
        let other = Input::new(&db, false, 0);
        assert_eq!(a(&db, input), 0);
        assert_eq!(caller(&db, input), 10);
        input.set_linked(&mut db).to(false);
        assert_eq!(other_caller(&db, input), 21);

        // The memo of `b` is verified without a value, and then `b` executes again.
        evict_b(&mut db, other);
        assert_eq!(other_caller(&db, input), 21);
        assert_eq!(b(&db, input), 1);
        assert_eq!(caller(&db, input), 11);
    }
}

#[cfg(feature = "persistence")]
mod persisted {
    use salsa::{Database, DatabaseImpl, Setter};

    #[salsa::input(persist)]
    struct Input {
        #[returns(copy)]
        linked: bool,
    }

    #[salsa::tracked(persist, returns(copy), cycle_result = |_, _, _| 0)]
    fn a(db: &dyn Database, input: Input) -> u32 {
        if input.linked(db) {
            b(db, input);
        }
        a(db, input)
    }

    #[salsa::tracked(persist, returns(copy), cycle_result = |_, _, _| 0)]
    fn b(db: &dyn Database, input: Input) -> u32 {
        a(db, input) + 1
    }

    #[salsa::tracked(persist, returns(copy))]
    fn caller(db: &dyn Database, input: Input) -> u32 {
        b(db, input) + 10
    }

    #[test]
    fn leaving_the_cycle_after_loading_the_database() {
        let mut db = DatabaseImpl::new();
        let input = Input::new(&db, true);
        assert_eq!(a(&db, input), 0);
        assert_eq!(caller(&db, input), 10);

        let serialized = serde_json::to_string(&<dyn Database>::as_serialize(&mut db)).unwrap();
        let mut db = DatabaseImpl::new();
        <dyn Database>::deserialize(
            &mut db,
            &mut serde_json::Deserializer::from_str(&serialized),
        )
        .unwrap();

        input.set_linked(&mut db).to(false);
        assert_eq!(b(&db, input), 1);
        assert_eq!(caller(&db, input), 11);
    }
}
