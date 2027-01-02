#![cfg(feature = "inventory")]
use salsa::{Database, Durability, Setter};
#[salsa::input]
struct Input {
    #[returns(copy)]
    seed: u32,
    #[returns(copy)]
    low: bool,
}
#[salsa::tracked(returns(copy), cycle_initial = |_, _, _, _| false)]
fn a(db: &dyn Database, i: Input) -> bool {
    b(db, i) || i.seed(db) == 1
}
#[salsa::tracked(returns(copy), cycle_initial = |_, _, _, _| false)]
fn b(db: &dyn Database, i: Input) -> bool {
    a(db, i) || i.low(db)
}
#[salsa::tracked(returns(copy))]
fn caller(db: &dyn Database, i: Input) -> bool {
    b(db, i)
}
#[test]
fn caller_skips_a_revision() {
    let mut db = salsa::DatabaseImpl::new();
    let i = Input::builder(1, true)
        .seed_durability(Durability::HIGH)
        .new(&db);
    assert!(caller(&db, i));
    // `b` becomes LOW, but `caller` isn't called in this revision
    i.set_seed(&mut db).to(2);
    assert!(b(&db, i));
    // `b` stays LOW and doesn't read `seed`
    i.set_seed(&mut db).to(3);
    assert!(a(&db, i));
    assert!(caller(&db, i));
    i.set_low(&mut db).to(false);
    assert!(!b(&db, i));
    assert!(!caller(&db, i), "stale");
}
