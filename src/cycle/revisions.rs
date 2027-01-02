//! What the execution of a query in a cycle depended on.
//!
//! A query that reads a provisional value depends on the execution that computed it, and not only on
//! the query: the next iteration replaces the memo. So the [`CycleRevisions`] of both executions are
//! linked. The execution that is read has already completed (`cycle_initial` is one too), so the links
//! never form a cycle, even though the queries do. They answer two questions:
//!
//! * **Is a value final?** Once a cycle converges, its outermost head finalizes the executions that
//!   the last iteration consists of ([`CycleRevisionsRef::finalize`]). Everything else stays
//!   provisional.
//! * **Is the cycle still valid in a later revision?** [`CycleRevisionsRef::verify_cycle`] verifies
//!   the dependencies of the last iteration and of all iterations that it is based on, in the order in
//!   which they were read. The queries in a cycle are valid together or not at all.
//!
//! The links don't keep any values alive, only the revisions.

use thin_vec::ThinVec;

use std::fmt;
use std::marker::PhantomData;
use std::ops::Deref;
use std::ptr::NonNull;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, OnceLock, Weak};

use crate::Database;
use crate::attach::QueryDb;
use crate::function::{ClaimGuard, ClaimResult, MemoHeader, Reentrancy, VerifyResult};
use crate::hash::{FxHashMap, FxHashSet};
use crate::revision::AtomicRevision;
use crate::zalsa::{Zalsa, Zalsas};
use crate::zalsa_local::{OriginAndExtra, QueryEdge, QueryOriginRef, QueryRevisionsExtraInner};
use crate::{DatabaseKeyIndex, Id, Revision};

/// The part of a memo's revisions that only queries in a cycle need. The memo owns it, and so does
/// every execution that read the memo's value while it was provisional.
#[repr(C)]
pub(crate) struct CycleRevisions {
    // Safety invariant: must be the first field, see [`OriginAndExtra`].
    /// The same as for a query that isn't in a cycle.
    pub(crate) extra: QueryRevisionsExtraInner,
    /// The query that executed. The links only lead to other `CycleRevisions`, but verifying the cycle
    /// has to claim its outermost head, and convergence compares the values of the same query.
    key: DatabaseKeyIndex,
    /// The outermost head of the converged cycle. Not set for a provisional result, and that is how
    /// the value of a replaced iteration is told apart from a final one. Without it, verifying a
    /// participant would also miss what the head read after the participant completed.
    final_head: OnceLock<Weak<CycleRevisions>>,
    /// The dependencies on final values, and the outputs.
    origin: OriginAndExtra,
    /// The dependencies on provisional values.
    provisional: ProvisionalDependencies,
    /// Two executions of a query have the same version if their value, durability and `changed_at` are
    /// known to be equal. Without it, [`CycleRevisionsRef::has_converged`] can't tell whether an
    /// iteration used the values that it computed, because the links don't contain values.
    version: AtomicUsize,
    /// The revision in which the cycle was last verified, or [`INVALIDATED`]. Without it, every query
    /// in the cycle would verify the cycle again, and one thread could keep the memo of a participant
    /// while another one already executes the cycle again.
    pub(crate) verified_at: AtomicRevision,
}

const _: () = assert!(std::mem::offset_of!(CycleRevisions, extra) == 0);

static NEXT_VERSION: AtomicUsize = AtomicUsize::new(0);

/// The `verified_at` of a cycle that isn't valid anymore.
const INVALIDATED: Revision = Revision::max();

/// The iteration in which a provisional value was computed, relative to the execution that read it.
/// Both kinds have to be verified, but only the values of the last iteration become final.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum ReadKind {
    CurrentIteration,
    /// The last provisional value of a cycle head, or its initial value.
    PreviousIteration,
}

#[derive(Debug)]
struct ProvisionalDependency {
    kind: ReadKind,
    /// The number of edges that precede this dependency.
    edge_count: usize,
    revisions: Arc<CycleRevisions>,
}

#[derive(Default, Debug)]
pub(crate) struct ProvisionalDependencies(ThinVec<ProvisionalDependency>);

impl ProvisionalDependencies {
    pub(crate) fn push(
        &mut self,
        kind: ReadKind,
        edge_count: usize,
        revisions: Arc<CycleRevisions>,
    ) {
        // Queries often read the same value several times in a row.
        if let Some(last) = self.0.last()
            && last.kind == kind
            && Arc::ptr_eq(&last.revisions, &revisions)
        {
            return;
        }
        self.0.push(ProvisionalDependency {
            kind,
            edge_count,
            revisions,
        });
    }
}

/// See [`CycleRevisions::dependencies`].
enum Dependency<'a> {
    Provisional(&'a CycleRevisions),
    Final(QueryEdge),
}

impl CycleRevisions {
    pub(crate) fn new(
        key: DatabaseKeyIndex,
        origin: OriginAndExtra,
        provisional: ProvisionalDependencies,
        extra: QueryRevisionsExtraInner,
    ) -> Arc<Self> {
        Arc::new(Self {
            extra,
            key,
            final_head: OnceLock::new(),
            origin,
            provisional,
            version: NEXT_VERSION.fetch_add(1, Ordering::Relaxed).into(),
            verified_at: AtomicRevision::start(),
        })
    }

    pub(crate) fn origin(&self) -> QueryOriginRef<'_> {
        self.origin.origin()
    }

    pub(crate) fn is_derived_untracked(&self) -> bool {
        self.origin.is_derived_untracked()
    }

    /// Whether the value is part of a converged iteration.
    #[inline]
    pub(crate) fn is_finalized(&self) -> bool {
        self.final_head.get().is_some()
    }

    fn version(&self) -> usize {
        self.version.load(Ordering::Relaxed)
    }

    /// Records that the value, durability and `changed_at` are the same as in `previous`. Must be
    /// called before the memo is inserted.
    pub(crate) fn set_equal_to(&self, previous: &Self) {
        self.version.store(previous.version(), Ordering::Relaxed);
    }

    /// The execution of the same cycle head in the previous iteration.
    fn previous_iteration(&self) -> Option<&Self> {
        self.provisional
            .0
            .iter()
            .rev()
            .find(|read| read.kind == ReadKind::PreviousIteration && read.revisions.key == self.key)
            .map(|read| &*read.revisions)
    }

    /// Visits this execution and all executions that it depends on, also of earlier iterations.
    fn visit_all_iterations<'a>(&'a self, mut visit: impl FnMut(&'a CycleRevisions)) {
        let mut seen = FxHashSet::default();
        let mut queue = vec![self];
        while let Some(revisions) = queue.pop() {
            if seen.insert(std::ptr::from_ref(revisions)) {
                visit(revisions);
                queue.extend(revisions.provisional.0.iter().map(|read| &*read.revisions));
            }
        }
    }

    /// Everything that the value depends on, in the order in which it was read.
    fn dependencies(&self) -> impl Iterator<Item = Dependency<'_>> {
        let mut provisional = self.provisional.0.iter().peekable();
        let mut edges = self.origin().edges().iter();
        let mut edge_count = 0;
        let read_by_this_execution = std::iter::from_fn(move || {
            if let Some(read) = provisional.next_if(|read| read.edge_count == edge_count) {
                return Some(Dependency::Provisional(&read.revisions));
            }
            edge_count += 1;
            edges.next().map(Dependency::Final)
        });
        self.previous_iteration()
            .map(Dependency::Provisional)
            .into_iter()
            .chain(read_by_this_execution)
    }

    /// The memos of the values that the query may have assigned with `specify`.
    fn assigned_memos<'db>(&'db self, zalsa: &'db Zalsa) -> impl Iterator<Item = &'db MemoHeader> {
        self.origin()
            .outputs()
            .filter_map(move |output| memo_header(zalsa, output))
    }

    /// Marks the cycle as verified in this revision, which makes all queries in it valid.
    ///
    /// Returns `false` if another thread already invalidated it.
    pub(crate) fn mark_verified(&self, current_revision: Revision) -> bool {
        self.set_verified_at(current_revision, current_revision)
    }

    /// Call this before a query in the cycle executes again. The others can't be reused then, even if
    /// all of their dependencies are unchanged.
    ///
    /// Returns `false` if another thread already verified the cycle.
    pub(crate) fn invalidate(&self, current_revision: Revision) -> bool {
        self.set_verified_at(current_revision, INVALIDATED)
    }

    /// The first thread decides whether the cycle is valid in this revision. Returns whether it has
    /// decided the same.
    fn set_verified_at(&self, current_revision: Revision, new: Revision) -> bool {
        let old = self.verified_at.load();
        if old == current_revision || old == INVALIDATED {
            return old == new;
        }
        match self.verified_at.compare_exchange(old, new) {
            Ok(()) => true,
            Err(other) => other == new,
        }
    }

    pub(crate) fn is_verified(&self, current_revision: Revision) -> bool {
        self.verified_at.load() == current_revision
    }

    fn is_verified_or_invalidated(&self, current_revision: Revision) -> bool {
        let verified_at = self.verified_at.load();
        verified_at == current_revision || verified_at == INVALIDATED
    }

    /// Claims the query, so that nobody executes it while the cycle is verified. Returns `None` if
    /// there's nothing left to verify, or if [`Caller::Verify`] can't claim it.
    fn claim_to_verify<'db>(&self, zalsas: Zalsas<'db>, caller: Caller) -> Option<ClaimGuard<'db>> {
        let zalsa = zalsas.zalsa();
        let current_revision = zalsa.current_revision();
        let id = self.key.key_index();
        let table = zalsa
            .lookup_ingredient(self.key.ingredient_index())
            .as_function()
            .expect("cycle heads must be function ingredients")
            .sync_table();
        loop {
            let (claim, can_retry) = match table.try_claim(zalsas, id, Reentrancy::Deny) {
                ClaimResult::Claimed(claim) => (Some(claim), true),
                ClaimResult::Running(running) => match caller {
                    Caller::Fetch => {
                        running.block_on(zalsas, self.key);
                        (None, true)
                    }
                    Caller::Verify => (None, running.try_block_on(zalsas, self.key)),
                },
                ClaimResult::Cycle => (
                    None,
                    caller == Caller::Fetch && table.interrupt_verification(zalsas, id, true),
                ),
            };
            // Another thread may have been faster.
            if self.is_verified_or_invalidated(current_revision) {
                if let Some(claim) = claim {
                    claim.complete_without_execution();
                }
                return None;
            }
            if claim.is_some() || !can_retry {
                return claim;
            }
        }
    }
}

/// The [`CycleRevisions`] that a memo owns. Unlike a plain reference, it can be turned into another
/// owner, see [`Self::to_arc`].
#[derive(Clone, Copy)]
pub(crate) struct CycleRevisionsRef<'a> {
    // Safety invariant: comes from `Arc::into_raw`, and the strong reference that it stands for is
    // neither released nor used to mutate the revisions during `'a`.
    pointer: NonNull<CycleRevisions>,
    memo: PhantomData<&'a CycleRevisions>,
}

impl Deref for CycleRevisionsRef<'_> {
    type Target = CycleRevisions;

    #[inline]
    fn deref(&self) -> &CycleRevisions {
        self.get()
    }
}

impl<'a> CycleRevisionsRef<'a> {
    /// # Safety
    ///
    /// The caller must ensure that `pointer` comes from `Arc::<CycleRevisions>::into_raw`, and that the
    /// strong reference that it stands for is neither released nor used to mutate the revisions for as
    /// long as the returned lifetime.
    #[inline]
    pub(crate) unsafe fn from_raw(pointer: NonNull<CycleRevisions>) -> Self {
        Self {
            pointer,
            memo: PhantomData,
        }
    }

    #[inline]
    pub(crate) fn get(self) -> &'a CycleRevisions {
        // SAFETY: By the invariant of `pointer`, a strong reference keeps the revisions alive during
        // `'a`, and nobody mutates them except through atomics and `OnceLock`.
        unsafe { self.pointer.as_ref() }
    }

    pub(crate) fn to_arc(self) -> Arc<CycleRevisions> {
        let pointer = self.pointer.as_ptr().cast_const();
        // SAFETY: By the invariant of `pointer`, it comes from `Arc::into_raw` (with the global
        // allocator), and its strong count is at least one.
        unsafe { Arc::increment_strong_count(pointer) };
        // SAFETY: As above. The returned `Arc` takes over the strong reference that was just added.
        unsafe { Arc::from_raw(pointer) }
    }

    /// The outermost head of the converged cycle, or the query itself while its result is provisional.
    ///
    /// Returns `None` if the memo of the head was replaced. The head was executed again then, so the
    /// other memos of the cycle aren't valid anymore either.
    pub(crate) fn outermost_head(self) -> Option<Arc<CycleRevisions>> {
        match self.final_head.get() {
            Some(head) => head.upgrade(),
            None => Some(self.to_arc()),
        }
    }

    /// Whether the last iteration, with this execution of the outermost head, has converged: it
    /// computed the same value again for every query whose value it used from the previous iteration.
    ///
    /// Comparing the values of the outermost head isn't enough. A participant can also have used the
    /// value of a nested head, or of a query that another thread is still iterating.
    pub(crate) fn has_converged(self) -> bool {
        let mut seen = FxHashSet::default();
        let mut computed = FxHashSet::default();
        let mut used = FxHashMap::default();
        let mut queue = vec![self.get()];
        while let Some(revisions) = queue.pop() {
            if !seen.insert(std::ptr::from_ref(revisions)) {
                continue;
            }
            if revisions.is_finalized() {
                // Another thread finished a cycle that this execution was part of. It can have
                // dependencies that aren't linked here. The next iteration reads the final value.
                return false;
            }
            computed.insert((revisions.key, revisions.version()));
            for read in &revisions.provisional.0 {
                let version = read.revisions.version();
                match read.kind {
                    ReadKind::CurrentIteration => queue.push(&read.revisions),
                    ReadKind::PreviousIteration => {
                        if *used.entry(read.revisions.key).or_insert(version) != version {
                            return false;
                        }
                    }
                }
            }
        }
        used.into_iter().all(|value| computed.contains(&value))
    }

    /// Makes the values of the converged iteration final, with this execution of the outermost head.
    /// The values of earlier iterations stay provisional.
    pub(crate) fn finalize(self, zalsa: &Zalsa) {
        // Must happen first, because other threads can read the memos once `final_head` is set.
        // Queries that assign values in a cycle are always untracked. The converged value can contain a
        // struct of an earlier iteration, so its assigned values become final too.
        if self.is_derived_untracked() {
            self.visit_all_iterations(|revisions| {
                for memo in revisions.assigned_memos(zalsa) {
                    memo.finalize_assigned(revisions.key);
                }
            });
        }
        let head = Arc::downgrade(&self.to_arc());
        let mut queue = vec![self.get()];
        while let Some(revisions) = queue.pop() {
            if revisions.is_finalized() {
                continue;
            }
            if revisions.final_head.set(head.clone()).is_err() {
                continue;
            }
            for read in &revisions.provisional.0 {
                if read.kind == ReadKind::CurrentIteration {
                    queue.push(&read.revisions);
                }
            }
        }
    }

    /// Finds out whether the converged cycle that this memo belongs to is still valid. Afterwards, its
    /// outermost head is either verified or invalidated.
    ///
    /// Must be called without a claim on this query. It claims the outermost head instead. A query that
    /// calls back into the cycle meanwhile waits for that claim, or ends the verification if waiting
    /// would deadlock: a dependency of the cycle now depends on the cycle, so it isn't the same cycle
    /// anymore. See [`SyncTable::interrupt_verification`].
    ///
    /// Returns `false` if [`Caller::Verify`] gave up.
    #[cold]
    pub(crate) fn verify_cycle(
        self,
        db: &QueryDb<'_, dyn Database>,
        verified_at: Revision,
        caller: Caller,
    ) -> bool {
        let zalsas = db.zalsas();
        let zalsa = zalsas.zalsa();
        let current_revision = zalsa.current_revision();
        let Some(head) = self.outermost_head() else {
            return true;
        };
        if head.is_verified_or_invalidated(current_revision) {
            return true;
        }
        if head.is_derived_untracked() {
            head.invalidate(current_revision);
            return true;
        }
        let verified_at = verified_at.max(head.verified_at.load());
        let Some(claim) = head.claim_to_verify(zalsas, caller) else {
            return head.is_verified_or_invalidated(current_revision);
        };
        let is_valid = zalsas.local().with_cycle_verification(|| {
            DeepVerification::new(db, verified_at).is_cycle_unchanged(&self, &head)
        });
        if !is_valid {
            head.invalidate(current_revision);
        }
        claim.complete_without_execution();
        true
    }
}

/// Verifies the dependencies of a converged cycle, in the order in which its queries read them.
struct DeepVerification<'a, 'db> {
    db: &'a QueryDb<'db, dyn Database>,
    verified_at: Revision,
    /// The dependencies that are verified already. Most iterations read the same.
    edges: FxHashSet<QueryEdge>,
    /// The arguments of the queries in the cycle that were reached so far.
    arguments: FxHashSet<Id>,
}

impl<'a, 'db> DeepVerification<'a, 'db> {
    fn new(db: &'a QueryDb<'db, dyn Database>, verified_at: Revision) -> Self {
        Self {
            db,
            verified_at,
            edges: FxHashSet::default(),
            arguments: FxHashSet::default(),
        }
    }

    /// Starts with the participant that is called in this revision, because its argument exists. The
    /// argument of the outermost head can be a struct that another query creates, possibly with
    /// other fields by now. It's only safe to use once the query that creates it is verified, which
    /// is the case if the participant depends on a call with the same argument.
    fn is_cycle_unchanged(&mut self, participant: &CycleRevisions, head: &CycleRevisions) -> bool {
        let zalsa = self.db.zalsa();
        let argument = head.key.key_index();
        let ingredient = zalsa.lookup_ingredient(zalsa.ingredient_index(argument));
        self.is_unchanged(participant, head)
            && (ingredient.is_input() || self.arguments.contains(&argument))
            && self.is_unchanged(head, head)
    }

    /// Whether the tracked structs that `revisions` created still exist. If the query was only in the
    /// cycle in an earlier iteration, it can execute again on its own, which deletes them.
    fn still_has_structs(&self, revisions: &CycleRevisions, head: &CycleRevisions) -> bool {
        revisions.extra.tracked_struct_ids.is_empty()
            || memo_header(self.db.zalsa(), revisions.key)
                .and_then(|memo| memo.cycle())
                .is_some_and(|current| {
                    std::ptr::eq(&*current, revisions)
                        || current
                            .outermost_head()
                            .is_some_and(|current_head| std::ptr::eq(&*current_head, head))
                })
    }

    fn is_unchanged(&mut self, revisions: &CycleRevisions, head: &CycleRevisions) -> bool {
        let current_revision = self.db.zalsa().current_revision();
        self.arguments.insert(revisions.key.key_index());
        // Not recursive, because a cycle can have many iterations.
        let mut stack = vec![(revisions, revisions.dependencies())];
        while let Some((revisions, dependencies)) = stack.last_mut() {
            match dependencies.next() {
                Some(Dependency::Provisional(read)) => {
                    self.arguments.insert(read.key.key_index());
                    if !self.still_has_structs(read, head) {
                        return false;
                    }
                    if !read.is_verified(current_revision) {
                        stack.push((read, read.dependencies()));
                    }
                }
                Some(Dependency::Final(edge)) => {
                    if self.edges.insert(edge) && !self.is_edge_unchanged(edge) {
                        return false;
                    }
                }
                None => {
                    if !revisions.mark_verified(current_revision) {
                        return false;
                    }
                    stack.pop();
                }
            }
        }
        true
    }

    fn is_edge_unchanged(&self, edge: QueryEdge) -> bool {
        match edge.key().maybe_changed_after(self.db, self.verified_at) {
            VerifyResult::Changed | VerifyResult::Cycle => false,
            // Cycles don't support accumulated values. Executing them again reports that.
            #[cfg(feature = "accumulator")]
            VerifyResult::Unchanged { accumulated } => accumulated.is_empty(),
            #[cfg(not(feature = "accumulator"))]
            VerifyResult::Unchanged { .. } => true,
        }
    }
}

/// Why a query needs to know whether a cycle is still valid.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Caller {
    /// To read the value. Unwinds if an outer verification on this thread has to end.
    Fetch,
    /// To verify one of its dependencies. Gives up if waiting for another thread would deadlock,
    /// because the caller can always execute instead.
    Verify,
}

impl fmt::Debug for CycleRevisions {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        // Don't follow the links, there can be many.
        f.debug_struct("CycleRevisions")
            .field("origin", &self.origin)
            .field("provisional_dependencies", &self.provisional.0.len())
            .finish()
    }
}

fn memo_header(zalsa: &Zalsa, query: DatabaseKeyIndex) -> Option<&MemoHeader> {
    zalsa
        .lookup_ingredient(query.ingredient_index())
        .as_function()?
        .memo(zalsa, query.key_index())
        .map(|memo| memo.header())
}

impl Drop for CycleRevisions {
    /// Drops the previous iterations in a loop, because dropping them recursively could overflow the
    /// stack.
    fn drop(&mut self) {
        let mut pending = std::mem::take(&mut self.provisional.0);
        while let Some(read) = pending.pop() {
            if let Some(mut revisions) = Arc::into_inner(read.revisions) {
                pending.append(&mut revisions.provisional.0);
            }
        }
    }
}

#[cfg(feature = "salsa_unstable")]
impl CycleRevisionsRef<'_> {
    /// The size of all executions of the cycle for its outermost head, and nothing for the other
    /// queries in it, so that no execution is counted twice.
    pub(crate) fn allocation_size(self) -> usize {
        if self
            .outermost_head()
            .is_some_and(|head| !std::ptr::eq(&*head, self.get()))
        {
            return 0;
        }
        let mut size = 0;
        self.visit_all_iterations(|revisions| {
            size += size_of::<CycleRevisions>()
                + 2 * size_of::<usize>()
                + revisions.origin.allocation_size()
                + revisions.extra.allocation_size()
                + revisions.provisional.0.capacity() * size_of::<ProvisionalDependency>();
        });
        size
    }
}
