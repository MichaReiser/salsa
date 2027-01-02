//! A converged cycle stays valid if the queries it reads rerun and return equal values.
use salsa::{Database, Setter};
use std::cell::RefCell;
thread_local! { static LOG: RefCell<Vec<String>> = const { RefCell::new(Vec::new()) } }
fn log(s: impl Into<String>) {
    LOG.with_borrow_mut(|l| l.push(s.into()))
}
fn take() -> Vec<String> {
    LOG.with_borrow_mut(std::mem::take)
}

#[salsa::input]
struct In {
    #[returns(copy)]
    v: u32,
    #[returns(copy)]
    call_back: u32,
    #[returns(copy)]
    skip: bool,
}

#[salsa::tracked(returns(copy))]
fn outside(db: &dyn Database, i: In) -> u32 {
    log("outside");
    let v = i.v(db) / 10;
    match i.call_back(db) {
        1 => b(db, i) & v,
        2 => root(db, i) & v,
        3 => plain(db, i) & v,
        4 => handled(db, i) & v,
        _ => v,
    }
}
#[salsa::tracked(returns(copy), cycle_initial = |_, _, _, _| 0)]
fn handled(db: &dyn Database, i: In) -> u32 {
    log("handled");
    b(db, i)
}
#[salsa::tracked(returns(copy), cycle_initial = |_, _, _, _| 0)]
fn root(db: &dyn Database, i: In) -> u32 {
    log("root");
    a(db, i) | 1
}
#[salsa::tracked(returns(copy), cycle_initial = |_, _, _, _| 0)]
fn a(db: &dyn Database, i: In) -> u32 {
    log("a");
    if i.skip(db) {
        return 64;
    }
    b(db, i)
}
#[salsa::tracked(returns(copy), cycle_initial = |_, _, _, _| 0)]
fn b(db: &dyn Database, i: In) -> u32 {
    log("b");
    plain(db, i) | outside(db, i)
}
#[salsa::tracked(returns(copy))]
fn plain(db: &dyn Database, i: In) -> u32 {
    log("plain");
    root(db, i)
}
#[salsa::tracked(returns(copy))]
fn down(db: &dyn Database, i: In, from: u32) -> u32 {
    log("down");
    entry(db, i, from)
}
fn entry(db: &dyn Database, i: In, from: u32) -> u32 {
    match from {
        0 => root(db, i),
        1 => a(db, i),
        2 => b(db, i),
        _ => plain(db, i),
    }
}

#[test]
fn equal_outside_value_keeps_the_cycle() {
    for from in 0..4 {
        let mut db = salsa::DatabaseImpl::default();
        let i = In::new(&db, 20, 0, false);
        assert_eq!(root(&db, i), 3);
        down(&db, i, from);
        take();
        for v in 21..25 {
            i.set_v(&mut db).to(v);
            assert_eq!(down(&db, i, from), 3);
            assert_eq!(take(), ["outside"], "entry {from}");
        }
        // Solving from an ordinary participant panics, in a fresh database too.
        if from == 3 {
            continue;
        }
        i.set_v(&mut db).to(40);
        assert_eq!(down(&db, i, from), 5, "entry {from}");
        assert!(take().contains(&"b".to_string()));
    }
}
#[test]
fn outside_query_joins_the_cycle() {
    for from in 0..4 {
        for cb in [1, 2, 3, 4] {
            let run = |warm: bool| {
                std::panic::catch_unwind(|| {
                    let mut db = salsa::DatabaseImpl::default();
                    let i = In::new(&db, 20, if warm { 0 } else { cb }, false);
                    if warm {
                        root(&db, i);
                        down(&db, i, from);
                        i.set_call_back(&mut db).to(cb);
                    }
                    let r = entry(&db, i, from);
                    let all = [0, 1, 2, 3].map(|f| entry(&db, i, f));
                    (r, all)
                })
                .map_err(|e| {
                    e.downcast_ref::<String>()
                        .map(|s| s.lines().next().unwrap().to_string())
                })
            };
            let (warm, fresh) = (run(true), run(false));
            assert_eq!(warm, fresh, "entry {from}, call back {cb}");
            assert_eq!(fresh.is_err(), from == 3);
        }
    }
}
// `a` no longer calls `b`, so nothing in the new revision calls `outside`, which would call `b`.
#[test]
fn cycle_that_no_longer_exists() {
    for from in 0..4 {
        for cb in [0, 1, 2, 3, 4] {
            let mut db = salsa::DatabaseImpl::default();
            let i = In::new(&db, 20, 0, false);
            root(&db, i);
            down(&db, i, from);
            i.set_call_back(&mut db).to(cb);
            i.set_v(&mut db).to(45);
            i.set_skip(&mut db).to(true);
            if from < 2 {
                assert_eq!(entry(&db, i, from), [65, 64][from as usize], "{from} {cb}");
            }
        }
    }
}

mod unneeded_dependency {
    use super::*;
    #[salsa::input]
    struct Edit {
        #[returns(copy)]
        v: u32,
    }
    #[salsa::tracked(returns(copy))]
    fn gate(db: &dyn Database, e: Edit) -> u32 {
        e.v(db)
    }
    #[salsa::tracked(returns(copy))]
    fn itself(db: &dyn Database, e: Edit) -> u32 {
        if e.v(db) == 1 { itself(db, e) } else { 0 }
    }
    #[salsa::tracked(returns(copy), cycle_initial = |_, _, _, _| 0)]
    fn head(db: &dyn Database, e: Edit) -> u32 {
        itself(db, e) | member(db, e)
    }
    #[salsa::tracked(returns(copy), cycle_initial = |_, _, _, _| 0)]
    fn member(db: &dyn Database, e: Edit) -> u32 {
        if gate(db, e) == 1 { 7 } else { head(db, e) }
    }
    // `member` doesn't need `itself` anymore, but `head` reads it first. `itself` panics whenever it is called.
    #[test]
    fn is_not_called() {
        let mut db = salsa::DatabaseImpl::default();
        let e = Edit::new(&db, 1);
        assert_eq!(member(&db, e), 7);
        let e = Edit::new(&db, 0);
        assert_eq!(head(&db, e), 0);
        e.set_v(&mut db).to(1);
        assert_eq!(member(&db, e), 7);
    }
}
mod starting_value {
    use super::*;
    #[salsa::input]
    struct Edit {
        #[returns(copy)]
        v: u32,
    }
    #[salsa::tracked(returns(copy), cycle_initial = |_, _, _, _| 0)]
    fn head(db: &dyn Database, e: Edit) -> u32 {
        if head(db, e) == 1 {
            ordinary(db, e);
        }
        1
    }
    #[salsa::tracked(returns(copy))]
    fn ordinary(db: &dyn Database, e: Edit) -> u32 {
        if e.v(db) == 1 {
            assert_eq!(head(db, e), 1, "saw a starting value");
        }
        0
    }
    // `head` calls `ordinary` only once its own value is 1, so a fresh database returns 1.
    // Verification must not show `ordinary` the starting value 0 either.
    #[test]
    fn seen_by_ordinary_query() {
        let mut db = salsa::DatabaseImpl::default();
        let e = Edit::new(&db, 1);
        assert_eq!(head(&db, e), 1);
        let e = Edit::new(&db, 0);
        assert_eq!(head(&db, e), 1);
        e.set_v(&mut db).to(1);
        assert_eq!(head(&db, e), 1);
    }
}
mod threads {
    use super::*;
    #[salsa::input]
    struct Net {
        #[returns(copy)]
        v: u32,
        #[returns(copy)]
        n: u32,
        #[returns(copy)]
        back: u32,
    }
    #[salsa::interned]
    struct K {
        #[returns(copy)]
        i: Net,
        #[returns(copy)]
        k: u32,
    }
    #[salsa::tracked(returns(copy), cycle_initial = |_, _, _, _| 0)]
    fn out<'db>(db: &'db dyn Database, k: K<'db>) -> u32 {
        let (i, j) = (k.i(db), k.k(db));
        let v = 1 << ((i.v(db) / 4 + j) % 30);
        if i.back(db) == j + 1 {
            v | node(db, k)
        } else {
            v
        }
    }
    #[salsa::tracked(returns(copy), cycle_initial = |_, _, _, _| 0)]
    fn node<'db>(db: &'db dyn Database, k: K<'db>) -> u32 {
        let (i, j) = (k.i(db), k.k(db));
        let next = node(db, K::new(db, i, (j + 1) % i.n(db)));
        next | out(db, k)
    }
    #[test]
    fn many_entries() {
        for n in 2..6 {
            let mut db = salsa::DatabaseImpl::default();
            let i = Net::new(&db, 0, n, 0);
            for v in 0..if cfg!(miri) { 20 } else { 1500u32 } {
                i.set_v(&mut db).to(v);
                i.set_back(&mut db).to((v / 7) % (n + 1));
                let want = (0..n).fold(0, |w, j| w | 1 << ((v / 4 + j) % 30));
                let hs: Vec<_> = (0..n)
                    .map(|j| {
                        let db = db.clone();
                        std::thread::spawn(move || node(&db, K::new(&db, i, j)))
                    })
                    .collect();
                for h in hs {
                    assert_eq!(h.join().unwrap(), want, "n={n} v={v}");
                }
            }
        }
    }
}
