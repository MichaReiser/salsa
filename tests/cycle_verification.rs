#![cfg(feature = "inventory")]

//! A converged cycle is verified as a whole: either the results of all its queries are still valid,
//! or all of them execute again.

mod common;

use common::{ExecuteValidateLoggerDatabase, LogDatabase};
use expect_test::expect;
use salsa::{Database, DatabaseImpl, Durability, Setter};

#[salsa::input]
struct Input {
    #[returns(copy)]
    first: u32,
    #[returns(copy)]
    second: u32,
}

mod reads_of_other_queries {
    use super::*;

    #[salsa::tracked(returns(copy), cycle_initial = |_, _, _, _| 0)]
    fn head(db: &dyn Database, input: Input) -> u32 {
        if participant(db, input) == 0 {
            input.first(db)
        } else {
            input.second(db)
        }
    }

    #[salsa::tracked(returns(copy), cycle_initial = |_, _, _, _| 0)]
    fn participant(db: &dyn Database, input: Input) -> u32 {
        head(db, input)
    }

    /// `participant` only read the value of the previous iteration of `head`. But it's only final
    /// because `head` read `second` after that and returned the same value.
    #[test]
    fn participant_depends_on_later_reads() {
        let mut db = DatabaseImpl::new();
        let input = Input::new(&db, 1, 1);
        assert_eq!(head(&db, input), 1);
        assert_eq!(participant(&db, input), 1);

        input.set_second(&mut db).to(2);
        assert_eq!(participant(&db, input), 2);
    }
}

mod backdated_dependency {
    use super::*;

    #[salsa::tracked(returns(copy), cycle_initial = |_, _, _, _| 0)]
    fn head(db: &dyn Database, input: Input) -> u32 {
        participant(db, input)
    }

    #[salsa::tracked(returns(copy))]
    fn participant(db: &dyn Database, input: Input) -> u32 {
        head(db, input).max(dependency(db, input))
    }

    #[salsa::tracked(returns(copy))]
    fn dependency(db: &dyn Database, input: Input) -> u32 {
        input.first(db) / 10
    }

    #[test]
    fn keeps_the_cycle() {
        let mut db = ExecuteValidateLoggerDatabase::default();
        let input = Input::new(&db, 10, 0);
        assert_eq!(head(&db, input), 1);

        input.set_first(&mut db).to(11);
        db.clear_logs();
        assert_eq!(participant(&db, input), 1);
        db.assert_logs(expect![[r#"
            [
                "salsa_event(WillExecute { database_key: dependency(Id(0)) })",
                "salsa_event(DidValidateMemoizedValue { database_key: participant(Id(0)) })",
            ]"#]]);
    }
}

mod dependency_calls_back {
    use super::*;

    #[salsa::tracked(returns(copy), cycle_initial = |_, _, _, _| 0)]
    fn head(db: &dyn Database, input: Input) -> u32 {
        if head(db, input) == 1 {
            dependency(db, input);
        }
        1
    }

    #[salsa::tracked(returns(copy))]
    fn dependency(db: &dyn Database, input: Input) {
        if input.first(db) == 1 {
            assert_eq!(head(db, input), 1);
        }
    }

    /// `head` only calls `dependency` if its last value is 1. `dependency` must not read the initial
    /// value if it executes to verify `head`.
    #[test]
    fn initial_value_is_not_read() {
        let mut db = DatabaseImpl::new();
        let input = Input::new(&db, 0, 0);
        assert_eq!(head(&db, input), 1);

        input.set_first(&mut db).to(1);
        assert_eq!(head(&db, input), 1);
    }
}

mod dependency_of_the_first_iteration {
    use super::*;

    #[salsa::tracked(returns(copy), cycle_initial = |_, _, _, _| 0)]
    fn head(db: &dyn Database, input: Input) -> u32 {
        if head(db, input) == 0 {
            participant(db, input).max(3)
        } else {
            3
        }
    }

    #[salsa::tracked(returns(copy), cycle_initial = |_, _, _, _| 0)]
    fn participant(db: &dyn Database, input: Input) -> u32 {
        head(db, input).max(ordinary(db, input)).min(3)
    }

    #[salsa::tracked(returns(copy))]
    fn ordinary(db: &dyn Database, input: Input) -> u32 {
        if input.first(db) == 1 {
            participant(db, input)
        } else {
            1
        }
    }

    /// Only `participant` calls `ordinary`, so no cycle ends at `ordinary`, which can't recover from
    /// one. Verifying `head` must not introduce this cycle by executing `ordinary` first.
    #[test]
    fn no_cycle_at_an_ordinary_query() {
        let mut db = DatabaseImpl::new();
        let input = Input::new(&db, 0, 0);
        assert_eq!(head(&db, input), 3);

        input.set_first(&mut db).to(1);
        assert_eq!(head(&db, input), 3);
    }
}

mod leftover_result {
    use super::*;

    fn last(_: &dyn Database, _: salsa::Id, last: Option<&u32>, _: Input) -> u32 {
        last.copied().unwrap_or(0)
    }

    // This cycle only depends on `head` in the first revision.
    #[salsa::tracked(returns(copy), cycle_initial = last)]
    fn a(db: &dyn Database, input: Input) -> u32 {
        if b(db, input) == 1 {
            head(db, input);
        }
        if input.first(db) == 1 { 10 } else { 0 }
    }

    #[salsa::tracked(returns(copy), cycle_initial = last)]
    fn b(db: &dyn Database, input: Input) -> u32 {
        a(db, input).max(1)
    }

    #[salsa::tracked(returns(copy), cycle_initial = last)]
    fn outer(db: &dyn Database, input: Input) -> u32 {
        b(db, input);
        0
    }

    #[salsa::tracked(returns(copy), cycle_initial = last)]
    fn head(db: &dyn Database, input: Input) -> u32 {
        if input.first(db) == 0 {
            return 0;
        }
        outer(db, input);
        participant(db, input).max(1)
    }

    #[salsa::tracked(returns(copy), cycle_initial = last)]
    fn participant(db: &dyn Database, input: Input) -> u32 {
        if head(db, input) == 0 { 0 } else { 2 }
    }

    /// Verifying `b` executes `head` and `participant` in a cycle with `outer`, but then `outer` no
    /// longer depends on them. The next call must not continue from their provisional results.
    #[test]
    fn is_not_continued() {
        let mut db = DatabaseImpl::new();
        let input = Input::new(&db, 0, 0);
        assert_eq!((a(&db, input), b(&db, input)), (0, 1));

        input.set_first(&mut db).to(1);
        assert_eq!(outer(&db, input), 0);
        assert_eq!((head(&db, input), participant(&db, input)), (2, 2));
    }
}

mod evicted_value {
    use super::*;

    #[salsa::tracked(returns(copy), lru = 1, cycle_initial = |_, _, _, _| 0)]
    fn head(db: &dyn Database, input: Input) -> u32 {
        head(db, input).max(input.first(db))
    }

    #[salsa::tracked(returns(copy))]
    fn caller(db: &dyn Database, input: Input) -> u32 {
        head(db, input)
    }

    /// Verifying `caller` verifies `head`, whose value was evicted.
    #[test]
    fn is_computed_again() {
        let mut db = DatabaseImpl::new();
        let input = Input::new(&db, 1, 0);
        assert_eq!(caller(&db, input), 1);

        // There's only space for one value of `head`.
        head(&db, Input::new(&db, 1, 0));
        db.synthetic_write(Durability::LOW);
        assert_eq!(caller(&db, input), 1);
        assert_eq!(head(&db, input), 1);
    }
}
