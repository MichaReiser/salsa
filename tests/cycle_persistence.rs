#![cfg(all(feature = "persistence", feature = "inventory"))]

use salsa::{Database, DatabaseImpl, Setter};

#[salsa::input(persist)]
struct Input {
    #[returns(copy)]
    value: u32,
}

#[salsa::tracked(returns(copy), cycle_initial = |_, _, _, _| 0)]
fn head(db: &dyn Database, input: Input) -> u32 {
    participant(db, input)
}

#[salsa::tracked(returns(copy), cycle_initial = |_, _, _, _| 0)]
fn participant(db: &dyn Database, input: Input) -> u32 {
    head(db, input).max(input.value(db))
}

#[salsa::tracked(persist, returns(copy))]
fn caller(db: &dyn Database, input: Input) -> u32 {
    head(db, input)
}

/// The serialized database only contains `caller`, and not what the cycle depends on. So `caller` has
/// to execute again.
#[test]
fn cycle_that_is_not_persisted() {
    let mut db = DatabaseImpl::new();
    let input = Input::new(&db, 1);
    assert_eq!(caller(&db, input), 1);

    let serialized = serde_json::to_string(&<dyn Database>::as_serialize(&mut db)).unwrap();
    let mut db = DatabaseImpl::new();
    <dyn Database>::deserialize(
        &mut db,
        &mut serde_json::Deserializer::from_str(&serialized),
    )
    .unwrap();

    input.set_value(&mut db).to(2);
    assert_eq!(caller(&db, input), 2);
}
