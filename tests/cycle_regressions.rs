#![cfg(feature = "inventory")]

//! Examples from issues about cycles.

/// https://github.com/salsa-rs/salsa/issues/1326
mod issue_1326 {
    use salsa::{Database, Setter};

    #[salsa::input]
    struct Input {
        #[returns(copy)]
        enabled: bool,
    }

    #[salsa::tracked(returns(copy), cycle_initial = |_, _, _, _| 0)]
    fn head(db: &dyn Database, input: Input) -> u32 {
        if input.enabled(db) {
            participant(db, input);
            consumer(db, input);
            1
        } else {
            0
        }
    }

    #[salsa::tracked(returns(copy))]
    fn participant(db: &dyn Database, input: Input) -> u32 {
        head(db, input)
    }

    #[salsa::tracked(returns(copy))]
    fn consumer(db: &dyn Database, input: Input) -> u32 {
        participant(db, input)
    }

    #[test]
    fn consumer_returns_the_converged_value() {
        let mut db = salsa::DatabaseImpl::new();
        let input = Input::new(&db, false);
        assert_eq!(consumer(&db, input), 0);

        input.set_enabled(&mut db).to(true);
        assert_eq!(head(&db, input), 1);
        assert_eq!(consumer(&db, input), 1);
    }
}

/// https://github.com/salsa-rs/salsa/issues/1336
mod issue_1336 {
    use salsa::{Database, Durability, Setter};

    #[salsa::input]
    struct Input {
        #[returns(copy)]
        enabled: bool,
    }

    #[salsa::interned]
    struct Value<'db> {
        #[returns(copy)]
        value: u32,
    }

    #[salsa::tracked(returns(copy), cycle_initial = |_, _, _, _| false)]
    fn outer(db: &dyn Database, input: Input) -> bool {
        if condition(db, input) {
            dependency(db, input);
        }
        true
    }

    #[salsa::tracked(returns(copy), cycle_initial = |_, _, _, _| false)]
    fn condition(db: &dyn Database, input: Input) -> bool {
        !outer(db, input)
    }

    #[salsa::tracked(returns(copy))]
    fn dependency(db: &dyn Database, input: Input) {
        if input.enabled(db) {
            reader(db, input);
        }
    }

    #[salsa::tracked(returns(copy), cycle_initial = |_, _, _, _| true)]
    fn reader(db: &dyn Database, input: Input) -> bool {
        producer(db, input).is_some()
    }

    #[salsa::tracked(returns(copy), cycle_initial = |_, _, _, _| None)]
    fn producer<'db>(db: &'db dyn Database, input: Input) -> Option<Value<'db>> {
        condition(db, input);
        let present = reader(db, input);
        let value = Value::new(db, u32::from(present));
        present.then_some(value)
    }

    #[salsa::tracked(returns(copy))]
    fn consumer<'db>(db: &'db dyn Database, input: Input) -> Option<Value<'db>> {
        producer(db, input)
    }

    #[test]
    fn consumer_validates_the_interned_value() {
        let mut db = salsa::DatabaseImpl::new();
        let input = Input::new(&db, false);
        outer(&db, input);
        reader(&db, input);
        consumer(&db, input);

        input.set_enabled(&mut db).to(true);
        consumer(&db, input);
        producer(&db, input);

        db.synthetic_write(Durability::LOW);
        let value = consumer(&db, input).map(|value| value.value(&db));
        assert_eq!(value, producer(&db, input).map(|value| value.value(&db)));
    }
}

/// https://github.com/salsa-rs/salsa/issues/1338
mod issue_1338 {
    use salsa::{Database, Durability, Setter};

    #[salsa::input]
    struct Input {
        #[returns(copy)]
        enabled: bool,
    }

    #[salsa::interned(debug)]
    struct Value<'db> {
        #[returns(copy)]
        value: u32,
    }

    #[salsa::tracked(returns(copy), cycle_initial = |_, _, _, _| false)]
    fn outer(db: &dyn Database, input: Input) -> bool {
        if participant(db, input) {
            consumer(db, input);
        }
        true
    }

    #[salsa::tracked(returns(copy), cycle_initial = |_, _, _, _| false)]
    fn participant(db: &dyn Database, input: Input) -> bool {
        outer(db, input)
    }

    #[salsa::tracked(returns(copy), cycle_initial = |_, _, _, _| None)]
    fn consumer<'db>(db: &'db dyn Database, input: Input) -> Option<Value<'db>> {
        if let Some(value) = consumer(db, input) {
            return Some(value);
        }
        let first = producer(db, input);
        inner(db, input);
        producer(db, input);
        first
    }

    #[salsa::tracked(returns(copy), cycle_initial = |_, _, _, _| None)]
    fn producer<'db>(db: &'db dyn Database, input: Input) -> Option<Value<'db>> {
        if !inner(db, input) {
            input.enabled(db);
            Some(Value::new(db, 432))
        } else {
            if !input.enabled(db) {
                outer(db, input);
            }
            None
        }
    }

    #[salsa::tracked(returns(copy), cycle_initial = |_, _, _, _| false)]
    fn inner(db: &dyn Database, input: Input) -> bool {
        if input.enabled(db) && !outer(db, input) {
            producer(db, input);
        }
        true
    }

    #[test]
    fn same_result_as_a_fresh_database() {
        let fresh = salsa::DatabaseImpl::default();
        let input = Input::new(&fresh, true);
        assert!(outer(&fresh, input));
        assert_eq!(consumer(&fresh, input), None);

        let mut db = salsa::DatabaseImpl::default();
        let input = Input::new(&db, false);
        assert!(outer(&db, input));
        input.set_enabled(&mut db).to(true);
        assert!(outer(&db, input));
        assert_eq!(consumer(&db, input), None);

        db.synthetic_write(Durability::LOW);
        assert_eq!(consumer(&db, input), None);
    }
}

/// https://github.com/salsa-rs/salsa/issues/1339
mod issue_1339 {
    use salsa::{Database, Durability, Setter};

    #[salsa::input]
    struct Input {
        #[returns(copy)]
        enabled: bool,
        #[returns(copy)]
        value: u32,
    }

    #[salsa::interned]
    struct Entity<'db> {
        #[returns(copy)]
        input: Input,
        #[returns(copy)]
        value: u32,
    }

    #[salsa::tracked(returns(copy))]
    fn create(db: &dyn Database, input: Input) -> Entity<'_> {
        Entity::new(db, input, input.value(db))
    }

    #[salsa::tracked(returns(copy), cycle_initial = |_, _, _, _| ())]
    fn outer<'db>(db: &'db dyn Database, entity: Entity<'db>) {
        let input = entity.input(db);
        if !gate(db, input) {
            ordinary(db, input);
        }
    }

    #[salsa::tracked(returns(copy))]
    fn ordinary(db: &dyn Database, input: Input) {
        nested(db, input);
        consumer(db, input);
    }

    #[salsa::tracked(returns(copy), cycle_initial = |_, _, _, _| false)]
    fn gate(db: &dyn Database, input: Input) -> bool {
        outer(db, create(db, input));
        true
    }

    #[salsa::tracked(returns(copy), cycle_initial = |_, _, _, _| false)]
    fn nested(db: &dyn Database, input: Input) -> bool {
        if input.enabled(db) {
            participant(db, input);
            outer(db, create(db, input));
            true
        } else {
            false
        }
    }

    #[salsa::tracked(returns(copy), cycle_initial = |_, _, _, _| false)]
    fn participant(db: &dyn Database, input: Input) -> bool {
        nested(db, input)
    }

    #[salsa::tracked(returns(copy), cycle_initial = |_, _, _, _| false)]
    fn consumer(db: &dyn Database, input: Input) -> bool {
        participant(db, input)
    }

    #[test]
    fn argument_of_the_cycle_head_changes() {
        let mut db = salsa::DatabaseImpl::new();
        let input = Input::builder(false, 1)
            .enabled_durability(Durability::HIGH)
            .new(&db);
        assert!(gate(&db, input));

        input.set_enabled(&mut db).to(true);
        outer(&db, create(&db, input));
        assert!(nested(&db, input));

        input.set_value(&mut db).to(2);
        consumer(&db, input);
        assert_eq!(create(&db, input).value(&db), 2);
    }
}

/// https://github.com/salsa-rs/salsa/issues/1341
mod issue_1341 {
    use salsa::{Database, Durability};
    use std::sync::atomic::{AtomicU32, Ordering::Relaxed};

    static VALUE: AtomicU32 = AtomicU32::new(1);

    #[salsa::tracked(returns(copy), cycle_initial = |_, _, _| 0)]
    fn head(db: &dyn Database) -> u32 {
        participant(db)
    }

    #[salsa::tracked(returns(copy), cycle_initial = |_, _, _| 0)]
    fn participant(db: &dyn Database) -> u32 {
        let value = head(db);
        db.report_untracked_read();
        value.max(VALUE.load(Relaxed))
    }

    #[test]
    fn untracked_read_of_a_participant() {
        let mut db = salsa::DatabaseImpl::default();
        assert_eq!(head(&db), 1);

        VALUE.store(2, Relaxed);
        db.synthetic_write(Durability::LOW);
        assert_eq!(head(&db), 2);
    }
}

/// https://github.com/salsa-rs/salsa/issues/1350
mod issue_1350 {
    use salsa::{Database, Setter};

    #[salsa::input]
    struct Input {
        #[returns(copy)]
        increment: bool,
        #[returns(copy)]
        limit: u32,
    }

    #[salsa::tracked(returns(copy), cycle_initial = |_, _, _, _| 0)]
    fn first(db: &dyn Database, input: Input) -> u32 {
        let limit = input.limit(db);
        first(db, input).max(second(db, input)).min(limit)
    }

    #[salsa::tracked(returns(copy), cycle_initial = |_, _, _, _| 0)]
    fn second(db: &dyn Database, input: Input) -> u32 {
        let limit = input.limit(db);
        first(db, input).max(third(db, input)).min(limit)
    }

    #[salsa::tracked(returns(copy), cycle_initial = |_, _, _, _| 0)]
    fn third(db: &dyn Database, input: Input) -> u32 {
        if input.increment(db) {
            (first(db, input) + 1).min(2)
        } else {
            second(db, input).min(third(db, input))
        }
    }

    #[test]
    fn participants_depend_on_the_inputs_of_the_cycle() {
        let mut db = salsa::DatabaseImpl::default();
        let input = Input::new(&db, false, 2);
        assert_eq!(third(&db, input), 0);
        assert_eq!((first(&db, input), second(&db, input)), (0, 0));

        input.set_increment(&mut db).to(true);
        assert_eq!(first(&db, input), 2);
        assert_eq!((second(&db, input), third(&db, input)), (2, 2));
    }
}

/// https://github.com/salsa-rs/salsa/issues/1410
mod issue_1410 {
    use salsa::{Database, Durability};

    #[salsa::input]
    struct Input {
        #[returns(copy)]
        value: u32,
    }

    #[salsa::tracked(returns(copy), cycle_result = |_, _, _| 1)]
    fn a(db: &dyn Database, input: Input) -> u32 {
        b(db, input) + input.value(db)
    }

    #[salsa::tracked(returns(copy), cycle_result = |_, _, _| 1)]
    fn b(db: &dyn Database, input: Input) -> u32 {
        a(db, input)
    }

    /// Nobody reads `a` again in the first revision, after `b` converged.
    #[test]
    fn participant_keeps_its_fallback() {
        let mut db = salsa::DatabaseImpl::default();
        let input = Input::new(&db, 1);
        assert_eq!(b(&db, input), 1);

        db.synthetic_write(Durability::LOW);
        assert_eq!(a(&db, input), 1);
    }
}

/// https://github.com/salsa-rs/salsa/issues/1411
mod issue_1411 {
    use salsa::{Database, Setter};

    #[salsa::input]
    struct Input {
        #[returns(copy)]
        linked: bool,
    }

    #[salsa::tracked(returns(copy), cycle_initial = |_, _, _, _| false)]
    fn head(db: &dyn Database, input: Input) -> bool {
        if head(db, input) {
            participant(db, input);
        }
        true
    }

    #[salsa::tracked(returns(copy), cycle_initial = |_, _, _, _| ())]
    fn participant(db: &dyn Database, input: Input) {
        if input.linked(db) {
            assert!(head(db, input));
        }
    }

    #[test]
    fn participant_only_executes_in_the_second_iteration() {
        let mut db = salsa::DatabaseImpl::default();
        let input = Input::new(&db, false);
        assert!(head(&db, input));

        input.set_linked(&mut db).to(true);
        assert!(head(&db, input));
    }
}
