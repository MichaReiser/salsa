#![cfg(feature = "inventory")]
//! Reproducers of issues with cycles. The modules are named after the issue.
macro_rules! input {
    () => {
        #[salsa::input]
        struct Input {
            #[returns(copy)]
            linked: bool,
        }
    };
}

mod i1310 {
    use salsa::Setter;
    #[salsa::input]
    struct Input {
        #[returns(copy)]
        linked: bool,
    }
    #[salsa::tracked(returns(copy), cycle_initial = |_, _, _, _| 0)]
    fn a(db: &dyn salsa::Database, i: Input) -> u32 {
        if i.linked(db) { b(db, i) } else { 0 }
    }
    #[salsa::tracked(returns(copy), cycle_initial = |_, _, _, _| 0)]
    fn b(db: &dyn salsa::Database, i: Input) -> u32 {
        a(db, i)
    }
    #[test]
    fn broken_cycle() {
        let mut db = salsa::DatabaseImpl::new();
        let i = Input::new(&db, false);
        a(&db, i);
        b(&db, i);
        i.set_linked(&mut db).to(true);
        a(&db, i);
        b(&db, i);
        i.set_linked(&mut db).to(false);
        a(&db, i);
        assert_eq!(b(&db, i), 0);
    }
}
mod i1326 {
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
    fn old_consumer_observes_converged_value() {
        let mut db = salsa::DatabaseImpl::new();
        let input = Input::new(&db, false);
        assert_eq!(consumer(&db, input), 0);
        input.set_enabled(&mut db).to(true);
        assert_eq!(head(&db, input), 1);
        assert_eq!(consumer(&db, input), 1);
    }
}
mod i1336 {
    use salsa::{Database, Setter};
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
    #[test]
    fn validated_caller_retains_a_live_value() {
        let mut db = salsa::DatabaseImpl::new();
        let input = Input::new(&db, false);
        outer(&db, input);
        recursive_reader(&db, input);
        consumer(&db, input);
        input.set_enabled(&mut db).to(true);
        consumer(&db, input);
        producer(&db, input);
        db.synthetic_write(salsa::Durability::LOW);
        if let Some(value) = consumer(&db, input) {
            assert_eq!(value.value(&db), 1);
        }
        // Fresh database agrees
        let got = consumer(&db, input).map(|v| v.value(&db));
        let db2 = salsa::DatabaseImpl::new();
        let i2 = Input::new(&db2, true);
        assert_eq!(got, producer(&db, input).map(|v| v.value(&db)));
        let _ = consumer(&db2, i2);
    }
    #[salsa::tracked(returns(copy))]
    fn consumer<'db>(db: &'db dyn Database, input: Input) -> Option<Value<'db>> {
        producer(db, input)
    }
    #[salsa::tracked(returns(copy), cycle_initial = |_, _, _, _| true)]
    fn recursive_reader(db: &dyn Database, input: Input) -> bool {
        producer(db, input).is_some()
    }
    #[salsa::tracked(returns(copy), cycle_initial = |_, _, _, _| None)]
    fn producer<'db>(db: &'db dyn Database, input: Input) -> Option<Value<'db>> {
        condition(db, input);
        let present = recursive_reader(db, input);
        let value = Value::new(db, u32::from(present));
        present.then_some(value)
    }
    #[salsa::tracked(returns(copy), cycle_initial = |_, _, _, _| false)]
    fn condition(db: &dyn Database, input: Input) -> bool {
        !outer(db, input)
    }
    #[salsa::tracked(returns(copy), cycle_initial = |_, _, _, _| false)]
    fn outer(db: &dyn Database, input: Input) -> bool {
        if condition(db, input) {
            dependency(db, input);
        }
        true
    }
    #[salsa::tracked(returns(copy))]
    fn dependency(db: &dyn Database, input: Input) {
        if input.enabled(db) {
            recursive_reader(db, input);
        }
    }
}
mod i1338a {
    use salsa::{Database, Setter};
    #[salsa::input]
    struct Input {
        #[returns(copy)]
        enabled: bool,
    }
    #[derive(Clone, Copy, Debug, Eq, PartialEq, Hash)]
    enum Node {
        Outer,
        Left,
        Right,
    }
    #[salsa::tracked(returns(copy), cycle_initial = |_, _, _, _, _| false)]
    fn query(db: &dyn Database, input: Input, node: Node) -> bool {
        match node {
            Node::Outer => !input.enabled(db) || query(db, input, Node::Right),
            Node::Left => {
                query(db, input, Node::Right);
                true
            }
            Node::Right => query(db, input, Node::Left) || participant(db, input),
        }
    }
    #[salsa::tracked(returns(copy))]
    fn participant(db: &dyn Database, input: Input) -> bool {
        query(db, input, Node::Outer)
    }
    #[test]
    fn discarded_initial_value_cannot_finalize_a_participant() {
        let mut db = salsa::DatabaseImpl::new();
        let input = Input::new(&db, false);
        assert!(query(&db, input, Node::Left));
        input.set_enabled(&mut db).to(true);
        assert!(query(&db, input, Node::Outer));
        assert!(participant(&db, input));
    }
}
mod i1338b {
    use salsa::{Database, Setter};
    #[salsa::interned(debug)]
    struct Value<'db> {
        #[returns(copy)]
        value: u32,
    }
    #[salsa::input]
    struct Input {
        #[returns(copy)]
        enabled: bool,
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
    fn retains_dependencies_of_first_provisional_value() {
        let mut db = salsa::DatabaseImpl::default();
        let input = Input::new(&db, false);
        assert!(outer(&db, input));
        input.set_enabled(&mut db).to(true);
        assert!(outer(&db, input));
        // `consumer` and `producer` settle on `None`. The issue expected the interned value of the
        // first round, which a fresh database doesn't return either.
        assert_eq!(consumer(&db, input), None);
        db.synthetic_write(salsa::Durability::LOW);
        assert_eq!(consumer(&db, input), None);

        let mut fresh = salsa::DatabaseImpl::default();
        let input = Input::new(&fresh, true);
        assert!(outer(&fresh, input));
        assert_eq!(consumer(&fresh, input), None);
        fresh.synthetic_write(salsa::Durability::LOW);
        assert_eq!(consumer(&fresh, input), None);
    }
}
macro_rules! i1339 { ($m:ident, $($s:tt)*) => { mod $m {
    use salsa::{Database, Durability, Setter};
    #[salsa::input] struct Input { #[returns(copy)] enabled: bool, #[returns(copy)] value: u32 }
    $($s)*
    #[salsa::tracked(returns(copy), cycle_initial = |_, _, _, _| ())] fn outer_head<'db>(db: &'db dyn Database, entity: Entity<'db>) { let input = entity.input(db); if !gate(db, input) { validation_branch(db, input); } }
    #[salsa::tracked(returns(copy), cycle_initial = |_, _, _, _| false)] fn gate(db: &dyn Database, input: Input) -> bool { outer_head(db, create(db, input)); true }
    #[salsa::tracked(returns(copy))] fn validation_branch(db: &dyn Database, input: Input) { nested_head(db, input); consumer(db, input); }
    #[salsa::tracked(returns(copy), cycle_initial = |_, _, _, _| false)] fn nested_head(db: &dyn Database, input: Input) -> bool { if input.enabled(db) { participant(db, input); outer_head(db, create(db, input)); true } else { false } }
    #[salsa::tracked(returns(copy), cycle_initial = |_, _, _, _| false)] fn participant(db: &dyn Database, input: Input) -> bool { nested_head(db, input) }
    #[salsa::tracked(returns(copy), cycle_initial = |_, _, _, _| false)] fn consumer(db: &dyn Database, input: Input) -> bool { participant(db, input) }
    #[salsa::tracked(returns(copy))] fn create(db: &dyn Database, input: Input) -> Entity<'_> { Entity::new(db, input, input.value(db)) }
    #[test] fn stale_head_key() {
        let mut db = salsa::DatabaseImpl::new();
        let input = Input::builder(false, 1).enabled_durability(Durability::HIGH).new(&db);
        assert!(gate(&db, input));
        input.set_enabled(&mut db).to(true);
        outer_head(&db, create(&db, input)); assert!(nested_head(&db, input));
        input.set_value(&mut db).to(2);
        consumer(&db, input); assert_eq!(create(&db, input).value(&db), 2);
    } } } }
i1339!(
    i1339_interned,
    #[salsa::interned]
    struct Entity<'db> {
        #[returns(copy)]
        input: Input,
        #[returns(copy)]
        value: u32,
    }
);
i1339!(
    i1339_tracked,
    #[salsa::tracked]
    struct Entity<'db> {
        #[returns(copy)]
        input: Input,
        #[tracked]
        #[returns(copy)]
        value: u32,
    }
);
mod i1341 {
    use salsa::{Database, Durability};
    use std::cell::Cell;
    thread_local! { static VALUE: Cell<u32> = const { Cell::new(0) }; }
    #[salsa::tracked(returns(copy), cycle_initial = |_, _, _| 0)]
    fn outer(db: &dyn Database) -> u32 {
        inner(db)
    }
    #[salsa::tracked(returns(copy), cycle_initial = |_, _, _| 0)]
    fn inner(db: &dyn Database) -> u32 {
        let previous = outer(db);
        db.report_untracked_read();
        previous.max(VALUE.get())
    }
    #[test]
    fn participant() {
        let mut db = salsa::DatabaseImpl::default();
        VALUE.set(1);
        assert_eq!(outer(&db), 1);
        VALUE.set(2);
        db.synthetic_write(Durability::LOW);
        assert_eq!(outer(&db), 2);
    }
    #[salsa::tracked(returns(copy), cycle_initial = |_, _, _| 0)]
    fn self_cycle(db: &dyn Database) -> u32 {
        let previous = self_cycle(db);
        db.report_untracked_read();
        previous.max(VALUE.get())
    }
    #[test]
    fn same_head() {
        let mut db = salsa::DatabaseImpl::default();
        VALUE.set(1);
        assert_eq!(self_cycle(&db), 1);
        VALUE.set(2);
        db.synthetic_write(Durability::LOW);
        assert_eq!(self_cycle(&db), 2);
    }
}
mod i1350 {
    use salsa::{Database, Setter};
    #[salsa::input]
    struct Input {
        #[returns(copy)]
        increment: bool,
        #[returns(copy)]
        limit: u8,
    }
    #[salsa::tracked(returns(copy), cycle_initial=|_, _, _, _|0)]
    fn first(db: &dyn Database, input: Input) -> u8 {
        let limit = input.limit(db);
        first(db, input).max(second(db, input)).min(limit)
    }
    #[salsa::tracked(returns(copy), cycle_initial=|_, _, _, _|0)]
    fn second(db: &dyn Database, input: Input) -> u8 {
        let limit = input.limit(db);
        first(db, input).max(third(db, input)).min(limit)
    }
    #[salsa::tracked(returns(copy), cycle_initial=|_, _, _, _|0)]
    fn third(db: &dyn Database, input: Input) -> u8 {
        if input.increment(db) {
            (first(db, input) + 1).min(2)
        } else {
            second(db, input).min(third(db, input))
        }
    }
    #[test]
    fn retains_transitive_inputs() {
        let mut db = salsa::DatabaseImpl::default();
        let input = Input::new(&db, false, 2);
        assert_eq!(
            (third(&db, input), first(&db, input), second(&db, input)),
            (0, 0, 0)
        );
        input.set_increment(&mut db).to(true);
        assert_eq!(
            (first(&db, input), second(&db, input), third(&db, input)),
            (2, 2, 2)
        );
    }
}
mod i1410 {
    use salsa::{Database, Setter};
    #[salsa::input]
    struct Input {
        step: i32,
    }
    #[salsa::tracked(returns(copy), cycle_result = |_, _, _| 1)]
    fn a(db: &dyn Database, input: Input) -> i32 {
        b(db, input) + input.step(db)
    }
    #[salsa::tracked(returns(copy), cycle_result = |_, _, _| 1)]
    fn b(db: &dyn Database, input: Input) -> i32 {
        a(db, input)
    }
    #[test]
    fn unrelated_write() {
        let mut db = salsa::DatabaseImpl::default();
        let i = Input::new(&db, 1);
        let u = Input::new(&db, 0);
        assert_eq!(b(&db, i), 1);
        u.set_step(&mut db).to(42);
        assert_eq!(a(&db, i), 1);
    }
    // The participant that re-executes has no cycle handling of its own.
    #[salsa::tracked(returns(copy), cycle_result = |_, _, _| 1)]
    fn c(db: &dyn Database, input: Input) -> i32 {
        d(db, input) + input.step(db)
    }
    #[salsa::tracked(returns(copy))]
    fn d(db: &dyn Database, input: Input) -> i32 {
        e(db, input) + 10
    }
    #[salsa::tracked(returns(copy), cycle_result = |_, _, _| 1)]
    fn e(db: &dyn Database, input: Input) -> i32 {
        c(db, input)
    }
    #[test]
    fn plain_participant() {
        let mut db = salsa::DatabaseImpl::default();
        let i = Input::new(&db, 1);
        let u = Input::new(&db, 0);
        assert_eq!(c(&db, i), 1);
        u.set_step(&mut db).to(42);
        assert_eq!(d(&db, i), 11);
        assert_eq!(e(&db, i), 1);
        assert_eq!(c(&db, i), 1);
    }
}
mod i1411_conflict {
    use salsa::{Database, Setter};
    input!();
    #[salsa::tracked(returns(copy), cycle_initial = |_, _, _, _| false)]
    fn outer(db: &dyn Database, input: Input) -> bool {
        if outer(db, input) {
            inner(db, input);
        }
        true
    }
    #[salsa::tracked(cycle_initial = |_, _, _, _| ())]
    fn inner(db: &dyn Database, input: Input) {
        inner_body(db, input);
    }
    #[salsa::tracked(cycle_initial = |_, _, _, _| ())]
    fn inner_body(db: &dyn Database, input: Input) {
        inner(db, input);
        back_edges(db, input);
    }
    #[salsa::tracked(cycle_initial = |_, _, _, _| ())]
    fn back_edges(db: &dyn Database, input: Input) {
        if input.linked(db) {
            outer(db, input);
            inner_body(db, input);
        }
    }
    #[test]
    fn conflicting_head_iterations() {
        let mut db = salsa::DatabaseImpl::default();
        let input = Input::new(&db, false);
        assert!(outer(&db, input));
        input.set_linked(&mut db).to(true);
        assert!(outer(&db, input));
    }
}
mod i1411_late {
    use salsa::{Database, Setter};
    input!();
    #[salsa::tracked(returns(copy), cycle_initial = |_, _, _, _| false)]
    fn outer(db: &dyn Database, input: Input) -> bool {
        if outer(db, input) {
            late(db, input);
        }
        true
    }
    #[salsa::tracked(cycle_initial = |_, _, _, _| ())]
    fn late(db: &dyn Database, input: Input) {
        if input.linked(db) {
            assert!(outer(db, input));
        }
    }
    #[test]
    fn late_reader() {
        let mut db = salsa::DatabaseImpl::default();
        let input = Input::new(&db, false);
        assert!(outer(&db, input));
        input.set_linked(&mut db).to(true);
        assert!(outer(&db, input));
    }
}
macro_rules! fallback { ($($n:ident($db:ident, $i:ident) $b:block)*) => { $(#[salsa::tracked(returns(copy), cycle_result = |_, _, _: Input| false)] fn $n($db: &dyn Database, $i: Input) -> bool $b)* } }
macro_rules! fix { ($($n:ident = $init:literal ($db:ident, $i:ident) $b:block)*) => { $(#[salsa::tracked(returns(copy), cycle_initial = |_, _, _, _| $init)] fn $n($db: &dyn Database, $i: Input) -> bool $b)* } }
mod i1411_verification {
    use salsa::{Database, Setter};
    input!();
    fallback! { a(db, i) { if i.linked(db) { for _ in 0..250 { c(db, i); } } true } b(db, i) { a(db, i) } c(db, i) { b(db, i); e(db, i); true } d(db, i) { e(db, i); a(db, i); true } e(db, i) { d(db, i) } }
    #[test]
    fn head_hit_during_verification() {
        let mut db = salsa::DatabaseImpl::default();
        let i = Input::new(&db, false);
        e(&db, i);
        i.set_linked(&mut db).to(true);
        d(&db, i);
    }
}
mod i1411_execution {
    use salsa::{Database, Setter};
    input!();
    fallback! { a(db, i) { if !d(db, i) { a(db, i); } true } b(db, i) { a(db, i) } c(db, i) { if i.linked(db) { for _ in 0..250 { g(db, i); } } true } d(db, i) { if !b(db, i) { c(db, i); } true }
    e(db, i) { if !g(db, i) { a(db, i); } true } f(db, i) { b(db, i); e(db, i); true } g(db, i) { f(db, i) } }
    #[test]
    fn head_hit_during_execution() {
        let mut db = salsa::DatabaseImpl::default();
        let i = Input::new(&db, false);
        a(&db, i);
        i.set_linked(&mut db).to(true);
        d(&db, i);
    }
}
mod i1411_stale {
    use salsa::{Database, Setter};
    input!();
    fix! { a = false (db, i) { c(db, i) } b = false (db, i) { if !a(db, i) { f(db, i); } true } c = false (db, i) { b(db, i) } d = false (db, i) { if e(db, i) { for _ in 0..250 { a(db, i); } } true }
    e = true (db, i) { d(db, i) } f = false (db, i) { if i.linked(db) { e(db, i); b(db, i); } true } }
    #[test]
    fn stale_head_stamp() {
        let mut db = salsa::DatabaseImpl::default();
        let i = Input::new(&db, false);
        e(&db, i);
        i.set_linked(&mut db).to(true);
        d(&db, i);
    }
}
mod i1411_nonprov {
    use salsa::{Database, Setter};
    input!();
    fix! { a = false (db, i) { if g(db, i) { c(db, i); }; if e(db, i) { a(db, i); } true } b = false (db, i) { a(db, i); true } c = false (db, i) { b(db, i) } d = false (db, i) { if e(db, i) { b(db, i); } true }
    e = true (db, i) { d(db, i) } f = false (db, i) { if i.linked(db) && !f(db, i) { b(db, i); } true } g = true (db, i) { f(db, i) } }
    #[test]
    fn non_provisional_head() {
        let mut db = salsa::DatabaseImpl::default();
        let i = Input::new(&db, false);
        c(&db, i);
        i.set_linked(&mut db).to(true);
        d(&db, i);
    }
}
