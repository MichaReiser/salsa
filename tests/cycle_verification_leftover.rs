#![cfg(feature = "inventory")]

//! While a cycle is verified, a dependency that calls one of its members gets the member's last
//! value. Its result must not be used once the cycle is solved again.

use salsa::{Database, Setter};

#[salsa::input]
struct Input {
    #[returns(copy)]
    linked: bool,
}

#[salsa::tracked(returns(copy), cycle_initial = |_, _, _, _| 0)]
fn a(db: &dyn Database, input: Input) -> u32 {
    let last = forward(db, input);
    let b = b(db, input);
    if last == 2 || b == 0 {
        b.max(dependency(db, input))
    } else {
        b
    }
}

#[salsa::tracked(returns(copy))]
fn forward(db: &dyn Database, input: Input) -> u32 {
    a(db, input)
}

#[salsa::tracked(returns(copy), cycle_initial = |_, _, _, _| 0)]
fn b(db: &dyn Database, input: Input) -> u32 {
    a(db, input).max(1) + u32::from(a(db, input) == 1)
}

#[salsa::tracked(returns(copy))]
fn dependency(db: &dyn Database, input: Input) -> u32 {
    if !input.linked(db) {
        0
    } else if a(db, input) == 0 {
        5
    } else {
        2
    }
}

#[test]
fn old_value_is_not_reused() {
    let mut db = salsa::DatabaseImpl::new();
    let input = Input::new(&db, false);
    assert_eq!(a(&db, input), 2);

    input.set_linked(&mut db).to(true);
    // Entering through `b`, the first iteration of `a` calls `dependency`. Verifying the cycle
    // already did that, when `a` still had its old value.
    let fresh = salsa::DatabaseImpl::new();
    assert_eq!(b(&db, input), b(&fresh, Input::new(&fresh, true)));
}
