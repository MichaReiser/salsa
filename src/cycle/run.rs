//! What a single run of a query in a cycle depended on.
//!
//! A query that reads a provisional value links to the run that produced it. That run has already
//! completed (this includes `cycle_initial`), so the links form a DAG even though the queries form a
//! cycle. They answer two questions:
//!
//! * **Is a value final?** Once a round converges, its head marks the runs that the round is made
//!   of ([`CycleRevisions::publish`]). Every other value stays provisional.
//! * **Is the cycle still valid?** [`CycleRevisions::settle`] checks everything that the converged
//!   round and the rounds before it read, in the original order. The members are valid together or
//!   not at all.
//!
//! The runs own only metadata, so replacing a memo releases its value as usual.

use smallvec::SmallVec;
use std::fmt;
use std::marker::PhantomData;
use std::ops::Deref;
use std::ptr::NonNull;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, OnceLock, Weak};

use crate::Database;
use crate::attach::QueryDb;
use crate::function::{
    ClaimGuard, ClaimResult, MemoHeader, ProvidedValue, Reentrancy, SyncTable, VerifyResult,
};
use crate::hash::{FxHashMap, FxHashSet};
use crate::revision::AtomicRevision;
use crate::zalsa::{Zalsa, Zalsas};
use crate::zalsa_local::{
    OriginAndExtra, QueryEdge, QueryEdgeIter, QueryOriginRef, QueryRevisionsExtraInner,
};
use crate::{DatabaseKeyIndex, Durability, Revision};

/// Both kinds take part in verification, but only `Current` reads belong to the same round.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum ReadKind {
    /// The value was computed in this round.
    Current,
    /// The value of a cycle head from the previous round, or its initial value.
    Feedback,
}

#[derive(Default, Debug)]
pub(crate) struct Reads(SmallVec<[Read; 1]>);

impl Reads {
    pub(crate) fn push(&mut self, before: usize, run: Arc<CycleRevisions>, kind: ReadKind) {
        if self.0.last().is_some_and(|last| {
            Arc::ptr_eq(&last.run, &run)
                && (last.kind == ReadKind::Current || kind == ReadKind::Feedback)
        }) {
            return;
        }
        self.0.push(Read {
            before: u32::try_from(before).unwrap(),
            kind,
            run,
        });
    }

    pub(crate) fn is_empty(&self) -> bool {
        self.0.is_empty()
    }

    // A common self-cycle reads the same external inputs in every round:
    // prefix, previous value, suffix. If the previous execution did the
    // same, both prefixes and both suffixes are consecutive duplicates
    // when walking the history. Skip that execution, retaining its own
    // feedback edge in the same position. Membership uses Current edges
    // only, so the skipped identity is irrelevant to publication.
    //
    // Returns the version of the skipped execution.
    fn skip_duplicate_feedback(
        &mut self,
        key: DatabaseKeyIndex,
        origin: QueryOriginRef<'_>,
    ) -> Option<usize> {
        let [read] = self.0.as_mut_slice() else {
            return None;
        };
        let version = read.run.version();
        if read.kind != ReadKind::Feedback
            || read.run.key != key
            || !origin.edges().iter().eq(read.run.origin().edges().iter())
        {
            return None;
        }
        match read.run.reads.0.as_slice() {
            [] => self.0.clear(),
            [previous] if previous.before == read.before && previous.kind == ReadKind::Feedback => {
                read.run = Arc::clone(&previous.run);
            }
            _ => return None,
        }
        Some(version)
    }
}

#[derive(Debug)]
struct Read {
    /// Number of direct edges preceding this read.
    before: u32,
    kind: ReadKind,
    run: Arc<CycleRevisions>,
}

impl CycleRevisions {
    /// Whether this run belongs to a converged round.
    #[inline]
    pub(crate) fn is_published(&self) -> bool {
        self.committed.get().is_some()
    }
}

/// The part of a memo's revisions that only queries in a cycle need, and that others can link to.
///
/// The memo owns it like any other extra data. Runs that read the memo's value while it was
/// provisional link to it, so it outlives the memo if a later round replaces it.
#[repr(C)]
pub(crate) struct CycleRevisions {
    // Safety invariant: must be the first field, see [`OriginAndExtra`].
    pub(crate) extra: QueryRevisionsExtraInner,
    /// The query that ran.
    key: DatabaseKeyIndex,
    /// The head of the converged round that this run belongs to, whose `Current` reads own this run.
    committed: OnceLock<Weak<CycleRevisions>>,
    origin: OriginAndExtra,
    reads: Reads,
    /// Runs of the same query have the same version if their value, durability and date are known to
    /// be equal.
    version: AtomicUsize,
    /// Like `version`, but only for the value.
    value: AtomicUsize,
    /// The version of this query's previous result, if `reads` doesn't contain that read.
    skipped: Option<usize>,
    pub(crate) durability: Durability,
    /// Upper bound for the number of distinct edges along the longest chain of reads.
    edges: u32,
    /// When the cycle was last verified, or [`WITHDRAWN`]. A single value, so that a thread that
    /// verifies the cycle and a thread that runs a member again can't both succeed.
    verified_at: AtomicRevision,
    /// The last revision in which verifying the cycle failed. A member has to run again.
    dirty_at: AtomicRevision,
    /// Whether this run, or one that it read, assigned values to other queries.
    specifies: bool,
    /// Whether this run could see tracked structs that a provisional value led to, itself or through
    /// a run that it read. Checking a query that uses such a struct isn't possible before the
    /// struct's creator ran, so the cycle always runs again.
    pub(crate) sees_provisional_structs: bool,
}

const _: () = assert!(std::mem::offset_of!(CycleRevisions, extra) == 0);

static NEXT_VERSION: AtomicUsize = AtomicUsize::new(0);

/// The `verified_at` of a cycle that doesn't exist anymore, because a member ran again.
const WITHDRAWN: Revision = Revision::max();

impl fmt::Debug for CycleRevisions {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("CycleRevisions")
            .field("origin", &self.origin)
            .field("reads", &self.reads.0.len())
            .finish()
    }
}

/// A run that a memo owns. Unlike a plain reference, it can be turned into a link, see [`Self::share`].
#[derive(Clone, Copy)]
pub(crate) struct RunRef<'a> {
    // Safety invariant: comes from `Arc::into_raw`, and the strong reference that it stands for is
    // neither released nor used to mutate the run during `'a`.
    run: NonNull<CycleRevisions>,
    memo: PhantomData<&'a CycleRevisions>,
}

impl Deref for RunRef<'_> {
    type Target = CycleRevisions;

    #[inline]
    fn deref(&self) -> &CycleRevisions {
        self.get()
    }
}

impl<'a> RunRef<'a> {
    /// # Safety
    ///
    /// The caller must ensure that `run` comes from `Arc::<CycleRevisions>::into_raw`, and that the
    /// strong reference that it stands for is neither released nor used to mutate the run for as
    /// long as the returned lifetime.
    #[inline]
    pub(crate) unsafe fn from_raw(run: NonNull<CycleRevisions>) -> Self {
        Self {
            run,
            memo: PhantomData,
        }
    }

    #[inline]
    pub(crate) fn get(self) -> &'a CycleRevisions {
        // SAFETY: By the invariant of `run`, a strong reference keeps the run alive during `'a`, and
        // nobody mutates it except through its atomics and `OnceLock`.
        unsafe { self.run.as_ref() }
    }

    pub(crate) fn share(self) -> Arc<CycleRevisions> {
        let run = self.run.as_ptr().cast_const();
        // SAFETY: By the invariant of `run`, it comes from `Arc::into_raw` (with the global
        // allocator), and its strong count is at least one.
        unsafe { Arc::increment_strong_count(run) };
        // SAFETY: As above. The returned `Arc` takes over the strong reference that was just added.
        unsafe { Arc::from_raw(run) }
    }

    /// The run that validates this one: the head of the converged round, or the run itself while
    /// it's provisional. The head is owned by its memo. `None` if that memo was replaced, which
    /// ends the cycle for all of its members.
    pub(crate) fn root(self) -> Option<Arc<CycleRevisions>> {
        match self.committed.get() {
            Some(root) => root.upgrade(),
            None => Some(self.share()),
        }
    }

    /// Finds out whether the converged cycle that this memo belongs to is still valid. The answer
    /// is in the root's `verified_at` and `dirty_at` afterwards.
    ///
    /// Must be called without a claim on this query, so that a dependency that now calls a member
    /// doesn't find it claimed. Returns `true` if this thread is verifying the cycle right now,
    /// which means that a dependency of the cycle now depends on this query.
    #[cold]
    pub(crate) fn settle(self, db: &QueryDb<'_, dyn Database>, verified_at: Revision) -> bool {
        let zalsas = db.zalsas();
        let (zalsa, local) = zalsas.into_tuple();
        let Some(root) = self.root().filter(|root| !root.is_withdrawn()) else {
            return false;
        };
        let verified_at = verified_at.max(root.verified_at.load());
        let now = zalsa.current_revision();
        let id = Arc::as_ptr(&root).addr();
        if local.is_verifying(id) {
            root.dirty_at.store(now);
            return true;
        }
        if root.verified_at.load() == now
            || root.dirty_at.load() == now
            || root.untracked()
            || root.specifies
            || root.sees_provisional_structs
        {
            return false;
        }
        if zalsa.last_changed_revision(root.durability) <= verified_at {
            root.mark_verified(now);
            return false;
        }
        // Behave as if the root was running: it makes the same reads in the same order for as
        // long as they return the same values.
        let Some(claim) = root.claim_to_verify(zalsas, || {
            root.verified_at.load() == now || root.dirty_at.load() == now || root.is_withdrawn()
        }) else {
            return false;
        };
        let mut stack = vec![Frame::new(&root)];
        match claim {
            Some(claim) => stack[0].claim = Some(claim),
            None => {
                root.dirty_at.store(now);
                return false;
            }
        }
        let _verifying = Verifying::new(zalsas, id);
        root.replay(&self, zalsas, &mut stack, |edge| {
            match edge.key().maybe_changed_after(db, verified_at) {
                VerifyResult::Changed => false,
                // Cycles don't support accumulated values, which running them again reports.
                #[cfg(feature = "accumulator")]
                VerifyResult::Unchanged { accumulated } => accumulated.is_empty(),
                #[cfg(not(feature = "accumulator"))]
                VerifyResult::Unchanged { .. } => true,
            }
        });
        while let Some(frame) = stack.pop() {
            frame.release();
        }
        false
    }

    /// Whether the cycle has converged with this run of its outermost head: the runs that are about
    /// to be published agree on the value of every query that they read from an earlier round, and
    /// computed the same value for it again.
    ///
    /// Comparing the head's own value isn't enough. A run can also have used the value of a nested
    /// head, or of a query on another thread that isn't done yet.
    pub(crate) fn has_converged(self) -> bool {
        let mut seen = FxHashSet::default();
        let mut computed = FxHashSet::default();
        let mut assumed = FxHashMap::default();
        let mut assume = |key, version| *assumed.entry(key).or_insert(version) == version;
        let mut queue = SmallVec::<[&CycleRevisions; 8]>::new();
        queue.push(&self);
        while let Some(run) = queue.pop() {
            if !seen.insert(std::ptr::from_ref(run)) {
                continue;
            }
            computed.insert((run.key, run.version()));
            if run.is_published() {
                // Part of another cycle that has converged on its own.
                continue;
            }
            if let Some(version) = run.skipped {
                if !assume(run.key, version) {
                    return false;
                }
                continue;
            }
            for read in &run.reads.0 {
                match read.kind {
                    ReadKind::Current => queue.push(&read.run),
                    ReadKind::Feedback => {
                        if !assume(read.run.key, read.run.version()) {
                            return false;
                        }
                    }
                }
            }
        }
        assumed.into_iter().all(|value| computed.contains(&value))
    }

    /// Publish exactly the executions that contributed to the converged
    /// round. Feedback edges point at earlier rounds and are relevant to
    /// verification, but cannot make the earlier value final.
    pub(crate) fn publish(self, zalsa: &Zalsa) {
        let root = Arc::downgrade(&self.share());
        let mut queue = SmallVec::<[&CycleRevisions; 8]>::new();
        queue.push(&self);
        while let Some(run) = queue.pop() {
            if run.committed.get().is_some() || run.committed.set(root.clone()).is_err() {
                continue;
            }
            if run.specifies {
                for memo in run.assigned(zalsa) {
                    memo.finalize_assigned(run);
                }
            }
            for read in &run.reads.0 {
                if read.kind == ReadKind::Current {
                    queue.push(&read.run);
                }
            }
        }
    }
}

impl CycleRevisions {
    /// The memos of values that this run may have assigned.
    fn assigned<'db>(&'db self, zalsa: &'db Zalsa) -> impl Iterator<Item = &'db MemoHeader> {
        self.origin().outputs().filter_map(move |output| {
            zalsa
                .lookup_ingredient(output.ingredient_index())
                .as_function()
                .and_then(|function| function.memo(zalsa, output.key_index()))
                .map(|memo| memo.header())
        })
    }

    /// The previous round of a cycle head.
    fn previous_round(&self) -> Option<&Self> {
        self.reads
            .0
            .iter()
            .rev()
            .find(|read| read.kind == ReadKind::Feedback && read.run.key == self.key)
            .map(|read| &*read.run)
    }

    /// What a dependency of this run would see if it called the query of this run.
    fn provided_value(&self, zalsa: &Zalsa) -> ProvidedValue {
        // The previous round ran before this one, so everything that it read is unchanged. Its value
        // still isn't safe to use if it can contain tracked structs of the cycle. Reading their
        // fields would prevent the next solve from updating them.
        let is_last = self.previous_round().is_some_and(|previous| {
            zalsa
                .lookup_ingredient(self.key.ingredient_index())
                .as_function()
                .and_then(|function| function.memo(zalsa, self.key.key_index()))
                .and_then(|memo| memo.header().revisions().cycle())
                .is_some_and(|last| {
                    last.is_published()
                        && last.value.load(Ordering::Relaxed)
                            == previous.value.load(Ordering::Relaxed)
                })
        });
        if is_last {
            ProvidedValue::Last
        } else {
            ProvidedValue::Initial
        }
    }

    fn version(&self) -> usize {
        self.version.load(Ordering::Relaxed)
    }

    /// Records that this run computed the same value as `previous`, and whether its durability and
    /// date are the same too. Must be called before this run is stored in a memo.
    pub(crate) fn confirm(&self, previous: &Self, same_metadata: bool) {
        self.value
            .store(previous.value.load(Ordering::Relaxed), Ordering::Relaxed);
        if same_metadata {
            self.version.store(previous.version(), Ordering::Relaxed);
        }
    }

    /// Members are valid together or not at all: once one of them runs again, the others must not
    /// be kept, even if everything that they read is unchanged.
    ///
    /// Returns `false` if another thread verified the cycle first. The members are valid then.
    pub(crate) fn withdraw(&self, now: Revision) -> bool {
        self.verified_at
            .update(|verified_at| (verified_at != now).then_some(WITHDRAWN))
    }

    /// Members are valid together, so whoever verifies one of them speaks for the others.
    ///
    /// Returns `false` if a member already runs again.
    pub(crate) fn mark_verified(&self, now: Revision) -> bool {
        self.verified_at
            .update(|verified_at| (verified_at != WITHDRAWN).then_some(now))
    }

    pub(crate) fn is_verified(&self, now: Revision) -> bool {
        self.verified_at.load() == now
    }

    pub(crate) fn is_withdrawn(&self) -> bool {
        self.verified_at.load() == WITHDRAWN
    }

    pub(crate) fn new(
        key: DatabaseKeyIndex,
        origin: OriginAndExtra,
        mut reads: Reads,
        durability: Durability,
        sees_provisional_structs: bool,
        extra: QueryRevisionsExtraInner,
    ) -> Arc<Self> {
        let specifies = origin.origin().edges().iter_outputs().next().is_some()
            || reads.0.iter().any(|r| r.run.specifies);
        let skipped = if specifies {
            None
        } else {
            reads.skip_duplicate_feedback(key, origin.origin())
        };
        let version = NEXT_VERSION.fetch_add(1, Ordering::Relaxed);
        let edges = origin.origin().edges().iter().len()
            + reads
                .0
                .iter()
                .map(|r| r.run.edges as usize)
                .max()
                .unwrap_or(0);
        Arc::new(Self {
            extra,
            edges: u32::try_from(edges).unwrap_or(u32::MAX),
            key,
            specifies,
            sees_provisional_structs,
            committed: OnceLock::new(),
            origin,
            reads,
            version: version.into(),
            value: version.into(),
            skipped,
            durability,
            verified_at: AtomicRevision::start(),
            dirty_at: AtomicRevision::start(),
        })
    }

    /// A member of a cycle that comes from a snapshot. It doesn't know the other members, so it's only
    /// valid in the revision of the snapshot.
    #[cfg(feature = "persistence")]
    pub(crate) fn loaded(
        key: DatabaseKeyIndex,
        origin: OriginAndExtra,
        durability: Durability,
        extra: QueryRevisionsExtraInner,
    ) -> Arc<Self> {
        Self::new(key, origin, Reads::default(), durability, true, extra)
    }

    fn new_edge_set(&self) -> FxHashSet<QueryEdge> {
        FxHashSet::with_capacity_and_hasher(self.edges.min(1024) as usize, Default::default())
    }

    pub(crate) fn is_run_of(&self, key: DatabaseKeyIndex) -> bool {
        self.key == key
    }

    pub(crate) fn origin(&self) -> QueryOriginRef<'_> {
        self.origin.origin()
    }

    pub(crate) fn untracked(&self) -> bool {
        matches!(self.origin(), QueryOriginRef::DerivedUntracked(_))
    }

    fn sync_table<'db>(&self, zalsa: &'db Zalsa) -> &'db SyncTable {
        zalsa
            .lookup_ingredient(self.key.ingredient_index())
            .as_function()
            .expect("members are queries")
            .sync_table()
    }

    /// Claims the query of this run, so that nobody runs it while its reads are checked. Returns
    /// `None` if `done` after waiting for another thread, and `Some(None)` if the query already runs,
    /// on this thread or on one that waits for it.
    #[allow(clippy::option_option)]
    fn claim_to_verify<'db>(
        &self,
        zalsas: Zalsas<'db>,
        done: impl Fn() -> bool,
    ) -> Option<Option<ClaimGuard<'db>>> {
        let key = self.key;
        let table = self.sync_table(zalsas.zalsa());
        loop {
            match table.try_claim(zalsas, key.key_index(), Reentrancy::Deny) {
                ClaimResult::Claimed(claim) => {
                    // Another thread may have been faster.
                    if done() {
                        claim.complete_without_execution();
                        return None;
                    }
                    claim.mark_as_verifying();
                    return Some(Some(claim));
                }
                ClaimResult::Running(running) => running.block_on(zalsas, key),
                ClaimResult::Cycle => return Some(None),
            }
            if done() {
                return None;
            }
        }
    }

    /// Visit the reads in their original execution order. An explicit stack
    /// bounds the native stack even for histories spanning many iterations.
    /// Cache success on immutable runs so that shared subgraphs are checked
    /// once across requests for different participants.
    ///
    /// `stack` contains the frame of this run, whose query is claimed.
    fn replay<'run, 'db>(
        &'run self,
        own: &'run Self,
        zalsas: Zalsas<'db>,
        stack: &mut Vec<Frame<'run, 'db>>,
        mut check: impl FnMut(QueryEdge) -> bool,
    ) {
        let zalsa = zalsas.zalsa();
        let now = zalsa.current_revision();
        // The dependency can have called a member.
        let is_dirty = || self.dirty_at.load() == now || self.is_withdrawn();
        // This member may have created an interned key before calling
        // the original head. Check its reads first, then the full run
        // (which can depend on inputs read after this member returned).
        if !std::ptr::eq(own, self) && own.verified_at.load() != now {
            stack.push(Frame::new(own));
        }
        let mut seen = self.new_edge_set();
        // The first queries on the stack that are claimed, unless they run already.
        let mut claimed = 0;
        // A call made by this member can supply the publishing head's
        // argument. Without one its creator could still be stale.
        let supplies_argument =
            |run: &Self| std::ptr::eq(run, self) || run.key.key_index() == self.key.key_index();
        let mut supplied = supplies_argument(own) || {
            let argument = self.key.key_index();
            let ingredient = zalsa.lookup_ingredient(zalsa.ingredient_index(argument));
            ingredient.is_input()
        };
        while let Some(frame) = stack.last_mut() {
            if !supplied && std::ptr::eq(frame.run, self) {
                return;
            }
            if !std::mem::replace(&mut frame.started, true)
                && let Some(previous) = frame.run.previous_round()
                && previous.verified_at.load() != now
            {
                supplied |= supplies_argument(previous);
                stack.push(Frame::new(previous));
                continue;
            }
            if let Some(read) = frame.next_read() {
                supplied |= supplies_argument(read);
                if read.verified_at.load() != now {
                    stack.push(Frame::new(read));
                }
            } else if let Some(edge) = frame.edges.next() {
                frame.index += 1;
                if !seen.insert(edge) {
                    continue;
                }
                let read = edge.key();
                let slot = zalsa.ingredient_index(read.key_index());
                let mut is_unchanged = slot == read.ingredient_index()
                    || zalsa
                        .lookup_ingredient(slot)
                        .ready_for_validation(zalsa, read.key_index());
                // Checking a query can run it. If it calls a member then, it has to find out.
                if is_unchanged
                    && claimed < stack.len()
                    && zalsa
                        .lookup_ingredient(read.ingredient_index())
                        .as_function()
                        .is_some_and(|function| {
                            function
                                .memo(zalsa, read.key_index())
                                .is_none_or(|memo| memo.header().verified_at.load() != now)
                        })
                {
                    for i in claimed..stack.len() {
                        let run = stack[i].run;
                        if stack.get(i + 1).is_some_and(|next| next.run.key == run.key) {
                            // The next frame is this query's previous round, so this one has yet
                            // to start.
                            continue;
                        }
                        if stack[i].claim.is_none() {
                            match run.claim_to_verify(zalsas, is_dirty) {
                                Some(claim) => stack[i].claim = claim,
                                None => is_unchanged = false,
                            }
                        }
                        // The head of the converged round can still wait for the member that was
                        // called.
                        if stack[i].started {
                            run.sync_table(zalsa)
                                .set_provided_value(run.key.key_index(), run.provided_value(zalsa));
                        }
                    }
                    claimed = stack.len();
                }
                if !is_unchanged || !check(edge) || is_dirty() {
                    self.dirty_at.store(now);
                    return;
                }
            } else {
                if !frame.run.mark_verified(now) {
                    return;
                }
                if stack.len() == 1 {
                    // The caller releases the claim.
                    return;
                }
                if let Some(frame) = stack.pop() {
                    frame.release();
                }
                // The query below can have been waiting for its previous round.
                claimed = claimed.min(stack.len() - 1);
            }
        }
    }
}

/// Tells this thread that it's verifying a cycle, see [`RunRef::settle`].
struct Verifying<'db>(Zalsas<'db>);

impl<'db> Verifying<'db> {
    /// `root` is the address of the head of the converged round.
    fn new(zalsas: Zalsas<'db>, root: usize) -> Self {
        zalsas.local().push_verification(root);
        Self(zalsas)
    }
}

impl Drop for Verifying<'_> {
    fn drop(&mut self) {
        self.0.local().pop_verification();
    }
}

struct Frame<'a, 'db> {
    claim: Option<ClaimGuard<'db>>,
    started: bool,
    run: &'a CycleRevisions,
    edges: QueryEdgeIter<'a>,
    index: usize,
    reads: &'a [Read],
}

impl<'a> Frame<'a, '_> {
    fn new(run: &'a CycleRevisions) -> Self {
        Self {
            claim: None,
            started: false,
            run,
            edges: run.origin().edges().iter(),
            index: 0,
            reads: &run.reads.0,
        }
    }

    fn release(self) {
        if let Some(claim) = self.claim {
            claim.complete_without_execution();
        }
    }

    fn next_read(&mut self) -> Option<&'a CycleRevisions> {
        let (read, tail) = self.reads.split_first()?;
        if read.before as usize == self.index {
            self.reads = tail;
            Some(&read.run)
        } else {
            None
        }
    }
}

impl Drop for CycleRevisions {
    fn drop(&mut self) {
        // The last public memo retaining a long history may release all its
        // ancestors. Avoid recursive drops along such a chain.
        let mut pending = std::mem::take(&mut self.reads.0);
        while let Some(read) = pending.pop() {
            if let Some(mut run) = Arc::into_inner(read.run) {
                pending.append(&mut run.reads.0);
            }
        }
    }
}

#[cfg(feature = "salsa_unstable")]
pub(crate) mod memory {
    use std::cell::RefCell;
    use std::sync::Arc;

    use super::{CycleRevisions, Read, RunRef};
    use crate::hash::FxHashSet;

    type Seen = FxHashSet<*const CycleRevisions>;
    thread_local! {
        // Metadata for one database report is collected through heterogeneous
        // ingredient and memo vtables. Account shared allocations just once
        // across their calls, on the first memo that reaches them.
        static SEEN: RefCell<Option<Seen>> = const { RefCell::new(None) };
    }

    pub(crate) struct Report(Option<Seen>);

    impl Report {
        pub(crate) fn start() -> Self {
            Self(SEEN.replace(Some(Default::default())))
        }
    }

    impl Drop for Report {
        fn drop(&mut self) {
            SEEN.replace(self.0.take());
        }
    }

    pub(crate) fn size(run: RunRef<'_>) -> usize {
        SEEN.with_borrow_mut(|seen| {
            let mut fallback = Seen::default();
            let seen = seen.as_mut().unwrap_or(&mut fallback);
            let mut pending = smallvec::SmallVec::<[Arc<CycleRevisions>; 4]>::new();
            pending.push(run.share());
            pending.extend(run.root());
            let mut size = 0;
            while let Some(run) = pending.pop() {
                if !seen.insert(Arc::as_ptr(&run)) {
                    continue;
                }
                size += size_of::<CycleRevisions>()
                    + 2 * size_of::<usize>()
                    + run.origin.allocation_size()
                    + run.extra.allocation_size();
                if run.reads.0.spilled() {
                    size += run.reads.0.capacity() * size_of::<Read>();
                }
                pending.extend(run.reads.0.iter().map(|r| Arc::clone(&r.run)));
            }
            size
        })
    }
}
