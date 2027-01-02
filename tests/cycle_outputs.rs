#![cfg(feature = "inventory")]

//! Queries in a cycle that create tracked structs or assign the values of other queries.

use salsa::{Database, DatabaseImpl, Setter};

#[salsa::input]
struct Input {
    #[returns(copy)]
    value: u32,
    #[returns(copy)]
    other: u32,
}

fn last(_: &dyn Database, _: salsa::Id, last: Option<&u32>, _: Input) -> u32 {
    last.copied().unwrap_or(0)
}

mod structs {
    use super::*;

    #[salsa::tracked]
    struct Item<'db> {
        #[returns(copy)]
        input: Input,
        #[tracked]
        #[returns(copy)]
        value: u32,
    }

    #[salsa::tracked(returns(copy))]
    fn read_item<'db>(db: &'db dyn Database, item: Item<'db>) -> u32 {
        item.value(db) + 10 * item.input(db).value(db)
    }

    #[salsa::tracked(returns(copy), cycle_initial = last)]
    fn head(db: &dyn Database, input: Input) -> u32 {
        match head(db, input) {
            0 => creates_item(db, input),
            value => value,
        }
    }

    #[salsa::tracked(returns(copy))]
    fn value_or_input<'db>(db: &'db dyn Database, item: Item<'db>) -> u32 {
        match item.value(db) {
            0 => item.input(db).value(db),
            value => value,
        }
    }

    #[salsa::tracked(returns(copy), cycle_initial = last)]
    fn creates_item(db: &dyn Database, input: Input) -> u32 {
        match head(db, input) {
            0 => value_or_input(db, Item::new(db, input, 0)),
            value => value,
        }
    }

    #[salsa::tracked(returns(copy))]
    fn other(db: &dyn Database, input: Input) -> u32 {
        let value = value_or_input(db, Item::new(db, input, 3));
        input.other(db);
        value
    }

    /// Only the first iteration of `head` calls `creates_item`, which then executes again without
    /// creating the item. Verifying `head` must not read the deleted item, or the one that reuses its
    /// slot.
    #[test]
    fn deleted_item_of_the_first_iteration() {
        let mut db = DatabaseImpl::new();
        let input = Input::builder(3, 0)
            .value_durability(salsa::Durability::HIGH)
            .new(&db);
        assert_eq!(head(&db, input), 3);
        input.set_other(&mut db).to(1);
        assert_eq!(creates_item(&db, input), 3);

        // `value_or_input` returns the same value for the new item.
        input.set_value(&mut db).to(2);
        assert_eq!(other(&db, input), 3);
        assert_eq!(head(&db, input), 2);
    }

    fn recover(db: &dyn Database, _: &salsa::Cycle, _: &u32, value: u32, input: Input) -> u32 {
        let item = Item::new(db, input, value);
        assert_eq!(item.value(db), value);
        read_item(db, item);
        value
    }

    #[salsa::tracked(returns(copy), cycle_initial = last, cycle_fn = recover)]
    fn recovers(db: &dyn Database, input: Input) -> u32 {
        participant(db, input) | recovers(db, input) | 2
    }

    #[salsa::tracked(returns(copy), cycle_initial = last)]
    fn participant(db: &dyn Database, input: Input) -> u32 {
        recovers(db, input) | 1
    }

    /// The `cycle_fn` creates an item from a provisional value.
    #[test]
    fn created_by_cycle_fn() {
        let mut db = DatabaseImpl::new();
        let input = Input::new(&db, 0, 0);
        assert_eq!(recovers(&db, input), 3);

        // Verifying the cycle already read the field of the item.
        input.set_value(&mut db).to(1);
        assert_eq!(participant(&db, input), 3);
    }
}

mod assigned_values {
    use super::*;

    #[salsa::tracked]
    struct Item<'db> {}

    #[salsa::tracked(returns(copy), specify)]
    fn assigned<'db>(_db: &'db dyn Database, _item: Item<'db>) -> u32 {
        panic!("must be assigned")
    }

    #[salsa::tracked(returns(copy), cycle_initial = |_, _, _, _| None)]
    fn head<'db>(db: &'db dyn Database, input: Input) -> Option<Item<'db>> {
        Some(head(db, input).unwrap_or_else(|| assigns(db, input)))
    }

    #[salsa::tracked(returns(copy))]
    fn assigns<'db>(db: &'db dyn Database, input: Input) -> Item<'db> {
        head(db, input);
        let item = Item::new(db);
        assigned::specify(db, item, input.value(db));
        item
    }

    /// Only the first iteration of `head` calls `assigns`, but the final value contains its item.
    #[test]
    fn in_the_first_iteration() {
        let mut db = DatabaseImpl::new();
        let input = Input::new(&db, 1, 0);
        let item = head(&db, input).unwrap();
        assert_eq!(assigned(&db, item), 1);

        input.set_other(&mut db).to(1);
        let item = head(&db, input).unwrap();
        assert_eq!(assigned(&db, item), 1);
    }

    #[salsa::tracked(returns(copy), cycle_initial = last)]
    fn calls_later(db: &dyn Database, input: Input) -> u32 {
        // Read all inputs, so that the last iteration is the first to execute `assigns_first`.
        input.value(db);
        if calls_later(db, input) != 0 {
            assigns_first(db, input);
        }
        1
    }

    #[salsa::tracked(returns(copy), cycle_initial = last)]
    fn assigns_first(db: &dyn Database, input: Input) -> u32 {
        let item = Item::new(db);
        assigned::specify(db, item, input.value(db));
        let value = assigned(db, item);
        calls_later(db, input);
        value + input.other(db)
    }

    /// Verifying the cycle must not execute the query whose value was assigned.
    #[test]
    fn before_reading_a_provisional_value() {
        let mut db = DatabaseImpl::new();
        let input = Input::new(&db, 1, 0);
        assert_eq!(calls_later(&db, input), 1);

        input.set_other(&mut db).to(1);
        assert_eq!(calls_later(&db, input), 1);
        assert_eq!(assigns_first(&db, input), 2);
    }
}
