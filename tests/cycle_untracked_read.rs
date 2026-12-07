#![cfg(feature = "inventory")]

//! Flattening a cycle must preserve untracked reads from provisional results.
//! Regression tests for <https://github.com/salsa-rs/salsa/issues/1341>.

use std::cell::Cell;

use common::LogDatabase;
use salsa::{Database, Durability};

mod common;

thread_local! {
    static VALUE: Cell<u32> = const { Cell::new(0) };
}

fn untracked_value(db: &dyn Database) -> u32 {
    db.report_untracked_read();
    VALUE.get()
}

#[salsa::tracked(returns(copy), cycle_initial = |_, _, _| 0)]
fn outer(db: &dyn Database) -> u32 {
    inner(db)
}

#[salsa::tracked(returns(copy), cycle_initial = |_, _, _| 0)]
fn inner(db: &dyn Database) -> u32 {
    outer(db).max(untracked_value(db))
}

#[test]
fn untracked_read_in_participant_invalidates_head() {
    let mut db = salsa::DatabaseImpl::default();
    VALUE.set(1);
    assert_eq!(outer(&db), 1);

    VALUE.set(2);
    db.synthetic_write(Durability::LOW);
    assert_eq!(outer(&db), 2);
}

#[salsa::tracked(returns(copy))]
fn caller(db: &dyn LogDatabase) -> u32 {
    db.push_log("caller".to_owned());
    inner(db)
}

#[test]
fn finalized_participant_does_not_propagate_untracked_reads() {
    let mut db = common::LoggerDatabase::default();
    VALUE.set(1);
    assert_eq!(outer(&db), 1);
    assert_eq!(caller(&db), 1);
    db.assert_logs_len(1);

    // The cycle reexecutes, but its result is unchanged and can be backdated.
    db.synthetic_write(Durability::LOW);
    assert_eq!(caller(&db), 1);
    db.assert_logs_len(0);
}

#[salsa::tracked(returns(copy), cycle_initial = |_, _, _| 0)]
fn self_cycle(db: &dyn Database) -> u32 {
    self_cycle(db).max(untracked_value(db))
}

#[test]
fn untracked_read_in_self_cycle_invalidates_head() {
    let mut db = salsa::DatabaseImpl::default();
    VALUE.set(1);
    assert_eq!(self_cycle(&db), 1);

    VALUE.set(2);
    db.synthetic_write(Durability::LOW);
    assert_eq!(self_cycle(&db), 2);
}

#[salsa::tracked(returns(copy), cycle_initial = |db, _, _| untracked_value(db))]
fn initialized(db: &dyn Database) -> u32 {
    participant(db)
}

#[salsa::tracked(returns(copy), cycle_initial = |db, _, _| untracked_value(db))]
fn participant(db: &dyn Database) -> u32 {
    initialized(db)
}

#[test]
fn untracked_read_in_initializer_invalidates_participant() {
    let mut db = salsa::DatabaseImpl::default();
    VALUE.set(1);
    assert_eq!(initialized(&db), 1);
    // Finalize the participant that read the head's initial value.
    assert_eq!(participant(&db), 1);

    VALUE.set(2);
    db.synthetic_write(Durability::LOW);
    // Enter through the former participant so the head can't invalidate it for us.
    assert_eq!(participant(&db), 2);
}

mod eviction {
    use salsa::Database;

    use super::{VALUE, untracked_value};

    #[salsa::input]
    struct Key {}

    #[salsa::tracked(returns(copy), cycle_result = |_, _, _| 0)]
    fn outer(db: &dyn Database, key: Key) -> u32 {
        bridge(db, key)
    }

    #[salsa::tracked(returns(copy), lru = 1)]
    fn bridge(db: &dyn Database, key: Key) -> u32 {
        inner(db, key)
    }

    #[salsa::tracked(returns(copy), cycle_result = |_, _, _| 0)]
    fn inner(db: &dyn Database, key: Key) -> u32 {
        outer(db, key) + untracked_value(db)
    }

    #[test]
    fn ordinary_participant_keeps_its_value_across_eviction() {
        let mut db = salsa::DatabaseImpl::default();
        VALUE.set(1);
        let a = Key::new(&db);
        let b = Key::new(&db);
        for key in [a, b] {
            assert_eq!(outer(&db, key), 0);
            // Finalize `bridge` while leaving `inner` provisional.
            assert_eq!(bridge(&db, key), 0);
        }

        db.trigger_lru_eviction();
        // Recomputing `bridge(a)` could now read the cached `outer(a)` and
        // return 0 + 1 instead of the cycle fallback, all in the same revision.
        assert_eq!(outer(&db, a), 0);
        assert_eq!(bridge(&db, a), 0);
    }
}
