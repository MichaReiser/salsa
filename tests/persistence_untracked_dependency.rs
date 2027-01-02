#![cfg(all(feature = "persistence", feature = "inventory"))]

//! A persisted query must execute again after loading if it depends on an untracked read of a query
//! that isn't persisted.

mod common;

use common::{ExecuteValidateLoggerDatabase, LogDatabase};
use expect_test::expect;
use salsa::{Database, Durability};

#[salsa::tracked(persist, returns(copy))]
fn persisted(db: &dyn Database) -> u32 {
    not_persisted(db)
}

#[salsa::tracked(returns(copy))]
fn not_persisted(db: &dyn Database) -> u32 {
    db.report_untracked_read();
    0
}

#[test]
fn executes_again_after_loading() {
    let mut db = ExecuteValidateLoggerDatabase::default();
    persisted(&db);
    let serialized = serde_json::to_string(&<dyn Database>::as_serialize(&mut db)).unwrap();

    let mut db = ExecuteValidateLoggerDatabase::default();
    <dyn Database>::deserialize(
        &mut db,
        &mut serde_json::Deserializer::from_str(&serialized),
    )
    .unwrap();
    db.synthetic_write(Durability::LOW);
    persisted(&db);

    db.assert_logs(expect![[r#"
        [
            "salsa_event(WillExecute { database_key: persisted(Id(0)) })",
            "salsa_event(WillExecute { database_key: not_persisted(Id(80)) })",
        ]"#]]);
}
