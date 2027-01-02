//! Random cycles on three threads, compared with a fresh database.
//!
//! The queries form a random graph. Their results only grow, so a solve has one correct answer,
//! whichever query it starts at. Between rounds an input changes, values are evicted, or the
//! database is saved and loaded. Within a round, queries can panic or cancel themselves.
//!
//! `CYCLE_RANDOM_CASES` and `CYCLE_RANDOM_SEED` run more cases than the default.

use std::cell::Cell;
use std::panic::{AssertUnwindSafe, catch_unwind};

use salsa::{Cancelled, Database, Durability, Setter};

use crate::sync::thread;

const NODES: usize = 6;
const THREADS: u64 = 3;

/// Calls `query` of the node `to`, unless `needs` names a bit that the result doesn't have yet.
#[derive(Clone, Copy, Debug)]
#[cfg_attr(feature = "persistence", derive(serde::Serialize, serde::Deserialize))]
struct Call {
    to: u32,
    needs: Option<u8>,
    query: Query,
}

#[derive(Clone, Copy, Debug)]
#[cfg_attr(feature = "persistence", derive(serde::Serialize, serde::Deserialize))]
enum Query {
    Plain,
    Recovers,
    WithoutRecovery,
    Fallback,
}

#[derive(Clone, Debug)]
struct Node {
    calls: Vec<Call>,
    base: u8,
    untracked: bool,
    specifies: bool,
    durability: Durability,
}

thread_local! {
    /// Number of query bodies to run until one of them unwinds.
    static UNWIND_AFTER: Cell<Option<(u64, Unwind)>> = const { Cell::new(None) };
}

#[derive(Clone, Copy, Debug)]
enum Unwind {
    Panic,
    Cancel,
}

macro_rules! define_queries {
    ($($persist:ident)?) => {
        #[salsa::input($($persist)?)]
        struct Input {
            #[returns(ref)]
            calls: Vec<Call>,
            #[returns(copy)]
            base: u8,
            #[returns(copy)]
            untracked: bool,
            #[returns(copy)]
            specifies: bool,
        }

        #[salsa::input($($persist)?)]
        struct Graph {
            #[returns(ref)]
            nodes: Vec<Input>,
        }

        #[salsa::tracked($($persist)?)]
        struct Output<'db> {
            #[returns(copy)]
            id: u32,
            #[tracked]
            #[returns(copy)]
            value: u64,
        }

        #[salsa::interned($($persist)?)]
        struct Key<'db> {
            #[returns(copy)]
            node: u32,
        }

        #[salsa::tracked(returns(copy), specify $(, $persist)?)]
        fn specified<'db>(db: &'db dyn Database, output: Output<'db>) -> u64 {
            output.value(db) | 1 << 7
        }

        #[salsa::tracked(returns(copy) $(, $persist)?)]
        fn read<'db>(db: &'db dyn Database, output: Output<'db>) -> u64 {
            output.value(db)
        }

        #[salsa::tracked(returns(copy), lru = 2, cycle_initial = initial $(, $persist)?)]
        fn plain<'db>(db: &'db dyn Database, graph: Graph, key: Key<'db>) -> u64 {
            body(db, graph, key, 0)
        }

        #[salsa::tracked(
            returns(copy), lru = 2, cycle_initial = initial, cycle_fn = recover $(, $persist)?
        )]
        fn recovers<'db>(db: &'db dyn Database, graph: Graph, key: Key<'db>) -> u64 {
            plain(db, graph, key) | body(db, graph, key, 50)
        }

        /// The caller is part of the key, so that a cycle never ends at this query.
        #[salsa::tracked(returns(copy) $(, $persist)?)]
        fn without_recovery<'db>(
            db: &'db dyn Database,
            graph: Graph,
            key: Key<'db>,
            _caller: Key<'db>,
        ) -> u64 {
            let value = plain(db, graph, key);
            value | read(db, Output::new(db, 3, value))
        }

        /// Only calls itself and always makes the same calls, because the result depends on which
        /// queries are in the cycle.
        #[salsa::tracked(
            returns(copy), lru = 2, cycle_result = |_, _, _, _| 1 << 9 $(, $persist)?
        )]
        fn fallback<'db>(db: &'db dyn Database, graph: Graph, key: Key<'db>) -> u64 {
            let input = graph.nodes(db)[key.node(db) as usize];
            let mut value = 1u64 << input.base(db);
            for call in input.calls(db) {
                if !matches!(call.query, Query::Recovers) {
                    value |= fallback(db, graph, Key::new(db, call.to)) << 1;
                }
            }
            value & 0x3ff
        }
    };
}

#[cfg(feature = "persistence")]
define_queries!(persist);
#[cfg(not(feature = "persistence"))]
define_queries!();

#[cfg(feature = "accumulator")]
#[salsa::accumulator]
struct Report(u64);

/// Accumulates values that it read from cycles, because queries in a cycle can't accumulate.
/// Usually returns the same value, so that callers have to notice new reports.
#[cfg(feature = "accumulator")]
#[salsa::tracked(returns(copy))]
fn report<'db>(db: &'db dyn Database, graph: Graph, key: Key<'db>) -> bool {
    use salsa::Accumulator;

    let value = plain(db, graph, key);
    Report(value).accumulate(db);
    match key.node(db) {
        0 => value & 1 != 0,
        node => report(db, graph, Key::new(db, node - 1)),
    }
}

#[cfg(feature = "accumulator")]
fn reports(db: &dyn Database, graph: Graph) -> Vec<u64> {
    let key = Key::new(db, NODES as u32 - 1);
    report::accumulated::<Report>(db, graph, key)
        .iter()
        .map(|report| report.0)
        .collect()
}

/// Continues from the last value. Otherwise a query that becomes a cycle head again starts over,
/// and the cycle doesn't have to converge.
fn initial(
    _db: &dyn Database,
    _id: salsa::Id,
    last: Option<&u64>,
    _graph: Graph,
    _key: Key<'_>,
) -> u64 {
    last.copied().unwrap_or(0)
}

fn recover(
    _db: &dyn Database,
    _cycle: &salsa::Cycle,
    last: &u64,
    value: u64,
    _graph: Graph,
    _key: Key<'_>,
) -> u64 {
    last | value
}

fn body<'db>(db: &'db dyn Database, graph: Graph, key: Key<'db>, caller: u32) -> u64 {
    maybe_unwind(db);

    let node = key.node(db);
    let input = graph.nodes(db)[node as usize];
    if input.untracked(db) {
        db.report_untracked_read();
    }
    let mut value = 1u64 << input.base(db);
    let first = Output::new(db, 0, value);
    for call in input.calls(db) {
        if call.needs.is_some_and(|bit| value >> bit & 1 == 0) {
            continue;
        }
        let to = Key::new(db, call.to);
        value |= match call.query {
            Query::Plain => plain(db, graph, to),
            Query::Recovers => recovers(db, graph, to),
            Query::WithoutRecovery => {
                without_recovery(db, graph, to, Key::new(db, 100 + node + caller))
            }
            Query::Fallback => fallback(db, graph, to),
        };
        value |= read(db, Output::new(db, 1, value));
        if input.specifies(db) {
            let output = Output::new(db, 2, value);
            if value & 2 != 0 {
                specified::specify(db, output, value | 3 << 7);
            }
            value |= specified(db, output);
        }
    }
    value | read(db, first)
}

fn maybe_unwind(db: &dyn Database) {
    match UNWIND_AFTER.get() {
        Some((0, unwind)) => {
            UNWIND_AFTER.set(None);
            match unwind {
                Unwind::Panic => std::panic::resume_unwind(Box::new("boom")),
                Unwind::Cancel => {
                    db.cancellation_token().cancel();
                    db.unwind_if_revision_cancelled();
                }
            }
        }
        Some((bodies, unwind)) => UNWIND_AFTER.set(Some((bodies - 1, unwind))),
        None => {}
    }
}

/// A query that can be called from outside, for each node.
#[derive(Clone, Copy, Debug)]
struct Root(u32);

impl Root {
    const COUNT: u32 = NODES as u32 * 3;

    fn call(self, db: &dyn Database, graph: Graph) -> u64 {
        let key = Key::new(db, self.0 / 3);
        match self.0 % 3 {
            0 => plain(db, graph, key),
            1 => recovers(db, graph, key),
            _ => fallback(db, graph, key),
        }
    }
}

/// xorshift64*
#[derive(Clone)]
struct Random(u64);

impl Random {
    fn new(seed: u64) -> Self {
        let mut random = Self(seed.wrapping_mul(0x9E37_79B9_7F4A_7C15) | 1);
        for _ in 0..8 {
            random.below(2);
        }
        random
    }

    fn below(&mut self, limit: u64) -> u64 {
        self.0 ^= self.0 >> 12;
        self.0 ^= self.0 << 25;
        self.0 ^= self.0 >> 27;
        (self.0.wrapping_mul(0x2545_F491_4F6C_DD1D) >> 32) % limit
    }

    fn node(&mut self) -> Node {
        let calls = (0..=self.below(3))
            .map(|_| Call {
                to: self.below(NODES as u64) as u32,
                needs: Some(self.below(9) as u8).filter(|bit| *bit < NODES as u8),
                query: [
                    Query::Plain,
                    Query::Recovers,
                    Query::WithoutRecovery,
                    Query::Fallback,
                ][self.below(4) as usize],
            })
            .collect();
        Node {
            calls,
            base: self.below(NODES as u64) as u8,
            // Rare, because an untracked read disables most of the reuse.
            untracked: self.below(8) == 0,
            specifies: self.below(2) == 0,
            durability: [Durability::LOW, Durability::MEDIUM, Durability::HIGH]
                [self.below(3) as usize],
        }
    }
}

fn build(db: &salsa::DatabaseImpl, nodes: &[Node]) -> Graph {
    let inputs = nodes
        .iter()
        .map(|node| {
            Input::builder(
                node.calls.clone(),
                node.base,
                node.untracked,
                node.specifies,
            )
            .durability(node.durability)
            .new(db)
        })
        .collect();
    Graph::builder(inputs).durability(Durability::HIGH).new(db)
}

fn expected(nodes: &[Node]) -> Vec<u64> {
    let db = salsa::DatabaseImpl::default();
    let graph = build(&db, nodes);
    (0..Root::COUNT).map(|i| Root(i).call(&db, graph)).collect()
}

/// Calls random queries on several threads, then every query on this one.
fn check_round(
    db: &salsa::DatabaseImpl,
    graph: Graph,
    expected: &[u64],
    unwind: bool,
    random: &mut Random,
) {
    let threads: Vec<_> = (0..THREADS)
        .map(|_| {
            let db = db.clone();
            let expected = expected.to_vec();
            let mut random = Random::new(random.below(u64::MAX));
            thread::spawn(move || {
                for _ in 0..if cfg!(feature = "shuttle") { 2 } else { 5 } {
                    let root = Root(random.below(Root::COUNT.into()) as u32);
                    let unwinds = unwind && random.below(2) == 0;
                    if unwinds {
                        let kind = [Unwind::Panic, Unwind::Cancel][random.below(2) as usize];
                        UNWIND_AFTER.set(Some((random.below(12), kind)));
                    }
                    if unwind {
                        let result = catch_unwind(AssertUnwindSafe(|| root.call(&db, graph)));
                        UNWIND_AFTER.set(None);
                        match result {
                            Ok(value) => assert_eq!(value, expected[root.0 as usize], "{root:?}"),
                            Err(payload) => {
                                let expected = match payload.downcast_ref::<Cancelled>() {
                                    // Another thread panicked.
                                    Some(Cancelled::PropagatedPanic) => true,
                                    Some(cancelled) => {
                                        unwinds && matches!(cancelled, Cancelled::Local)
                                    }
                                    None => {
                                        unwinds && payload.downcast_ref::<&str>() == Some(&"boom")
                                    }
                                };
                                if !expected {
                                    std::panic::resume_unwind(payload);
                                }
                            }
                        }
                    } else {
                        let value = root.call(&db, graph);
                        assert_eq!(value, expected[root.0 as usize], "{root:?}");
                    }
                }
            })
        })
        .collect();
    for thread in threads {
        thread.join().unwrap();
    }
    for i in 0..Root::COUNT {
        let value = Root(i).call(db, graph);
        assert_eq!(value, expected[i as usize], "{:?} at the end", Root(i));
    }
    #[cfg(feature = "accumulator")]
    {
        let expected: Vec<_> = (0..Root::COUNT)
            .step_by(3)
            .rev()
            .map(|i| expected[i as usize])
            .collect();
        assert_eq!(reports(db, graph), expected);
    }
}

fn set_node(db: &mut salsa::DatabaseImpl, graph: Graph, index: usize, node: &Node) {
    let input = graph.nodes(db)[index];
    let durability = node.durability;
    input
        .set_calls(db)
        .with_durability(durability)
        .to(node.calls.clone());
    input.set_base(db).with_durability(durability).to(node.base);
    input
        .set_untracked(db)
        .with_durability(durability)
        .to(node.untracked);
    input
        .set_specifies(db)
        .with_durability(durability)
        .to(node.specifies);
}

#[cfg(feature = "persistence")]
fn save_and_load(db: &mut salsa::DatabaseImpl) -> Option<salsa::DatabaseImpl> {
    let json = serde_json::to_string(&<dyn Database>::as_serialize(db)).unwrap();
    // Loading panics if a tracked struct was deleted before, with or without cycles.
    let mut loaded = catch_unwind(AssertUnwindSafe(|| {
        let mut loaded = salsa::DatabaseImpl::default();
        let mut deserializer = serde_json::Deserializer::from_str(&json);
        <dyn Database>::deserialize(&mut loaded, &mut deserializer).unwrap();
        loaded
    }))
    .ok()?;
    // Verifying a loaded result requires that this process has called its query before.
    let call = |query| Call {
        to: 1,
        needs: None,
        query,
    };
    let node = |calls| Node {
        calls,
        base: 1,
        untracked: false,
        specifies: true,
        durability: Durability::LOW,
    };
    let graph = build(
        &loaded,
        &[
            node(vec![
                call(Query::Plain),
                call(Query::Recovers),
                call(Query::WithoutRecovery),
                call(Query::Fallback),
            ]),
            node(vec![]),
        ],
    );
    plain(&loaded, graph, Key::new(&loaded, 0));
    loaded.synthetic_write(Durability::LOW);
    Some(loaded)
}

fn check_case(seed: u64, unwind: bool) {
    let mut random = Random::new(seed);
    let mut nodes: Vec<_> = (0..NODES).map(|_| random.node()).collect();
    let mut db = salsa::DatabaseImpl::default();
    let graph = build(&db, &nodes);
    for _ in 0..if cfg!(feature = "shuttle") { 3 } else { 5 } {
        check_round(&db, graph, &expected(&nodes), unwind, &mut random);

        #[cfg(feature = "persistence")]
        if random.below(4) == 0
            && let Some(loaded) = save_and_load(&mut db)
        {
            db = loaded;
        }

        if random.below(2) == 0 {
            db.trigger_lru_eviction();
        } else {
            let index = random.below(NODES as u64) as usize;
            nodes[index] = random.node();
            set_node(&mut db, graph, index, &nodes[index]);
        }
    }
}

fn variable(name: &str, default: u64) -> u64 {
    std::env::var(name).map_or(default, |value| value.parse().unwrap())
}

fn check_cases(default: u64, check: impl Fn(u64)) {
    let start = variable("CYCLE_RANDOM_SEED", 0);
    let cases = variable("CYCLE_RANDOM_CASES", if cfg!(miri) { 1 } else { default });
    for seed in start..start + cases {
        if let Err(payload) = catch_unwind(AssertUnwindSafe(|| check(seed))) {
            eprintln!("failed with CYCLE_RANDOM_SEED={seed} CYCLE_RANDOM_CASES=1");
            std::panic::resume_unwind(payload);
        }
    }
}

#[test]
#[cfg(not(feature = "shuttle"))]
fn random_cycles() {
    check_cases(200, |seed| check_case(seed, false));
}

#[test]
#[cfg(not(feature = "shuttle"))]
fn random_cycles_with_unwinding() {
    check_cases(200, |seed| check_case(seed, true));
}

#[test]
#[cfg(feature = "shuttle")]
fn random_cycles() {
    check_cases(20, |seed| {
        let mut config = shuttle::Config::default();
        config.stack_size = 1 << 20;
        let iterations = 50;
        if seed % 2 == 0 {
            let scheduler = shuttle::scheduler::PctScheduler::new(10, iterations);
            shuttle::Runner::new(scheduler, config).run(move || check_case(seed, false));
        } else {
            let scheduler = shuttle::scheduler::RandomScheduler::new(iterations);
            shuttle::Runner::new(scheduler, config).run(move || check_case(seed, false));
        }
    });
}

/// The cycle can end at query 4 while another thread only verifies it. That thread then discards
/// the initial value, so everyone who read it, also through another query, has to run again.
#[test]
#[cfg(not(feature = "shuttle"))]
fn initial_value_is_discarded_on_another_thread() {
    let call = |to, query| Call {
        to,
        needs: None,
        query,
    };
    let node = |base, calls| Node {
        calls,
        base,
        untracked: false,
        specifies: false,
        durability: Durability::LOW,
    };
    let mut before: Vec<_> = (0..NODES).map(|_| node(1, vec![])).collect();
    before[0] = node(2, vec![call(3, Query::Plain)]);
    before[4] = node(3, vec![call(0, Query::Plain)]);
    let mut after = before.clone();
    after[3] = node(
        4,
        vec![call(0, Query::Plain), call(4, Query::WithoutRecovery)],
    );
    let (expected_before, expected_after) = (expected(&before), expected(&after));

    check_cases(200, |seed| {
        let mut random = Random::new(seed);
        let mut db = salsa::DatabaseImpl::default();
        let graph = build(&db, &before);
        check_round(&db, graph, &expected_before, false, &mut random);
        set_node(&mut db, graph, 3, &after[3]);
        check_round(&db, graph, &expected_after, false, &mut random);
    });
}
