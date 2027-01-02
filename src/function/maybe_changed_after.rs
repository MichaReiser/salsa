#[cfg(feature = "accumulator")]
use crate::accumulator::accumulated_map::InputAccumulatedValues;
use crate::attach::QueryDb;
use crate::cycle::CycleHeads;
use crate::cycle::revisions::Caller;
use crate::function::memo::{ErasedMemo, MemoHeader};
use crate::function::sync::{ClaimGuard, ClaimResult};
use crate::function::{Configuration, IngredientImpl, Reentrancy, SyncTable};
use crate::table::memo::MemoSlot;

use crate::key::DatabaseKeyIndex;
use crate::zalsa::{Zalsa, Zalsas};
use crate::zalsa_local::{QueryEdgeKind, QueryEdges, QueryOriginRef, QueryRevisions};
use crate::{Database, Id, Revision};

/// Result of memo validation.
#[derive(Debug, Copy, Clone)]
pub enum VerifyResult {
    /// Memo has changed and needs to be recomputed.
    Changed,

    /// Verifying the memo's dependencies reached a query that is already executing.
    ///
    /// The memo counts as changed, but don't execute its query to find out whether the value
    /// changed. The cycle may only exist because of a dependency from a previous revision.
    Cycle,

    /// Memo remains valid.
    ///
    /// The inner value tracks whether the memo or any of its dependencies have an
    /// accumulated value.
    Unchanged {
        #[cfg(feature = "accumulator")]
        accumulated: InputAccumulatedValues,
    },
}

impl VerifyResult {
    pub(crate) const fn changed_if(changed: bool) -> Self {
        if changed {
            Self::changed()
        } else {
            Self::unchanged()
        }
    }

    pub(crate) const fn changed() -> Self {
        Self::Changed
    }

    pub(crate) const fn unchanged() -> Self {
        Self::Unchanged {
            #[cfg(feature = "accumulator")]
            accumulated: InputAccumulatedValues::Empty,
        }
    }

    #[inline]
    #[cfg(feature = "accumulator")]
    pub(crate) fn unchanged_with_accumulated(accumulated: InputAccumulatedValues) -> Self {
        Self::Unchanged { accumulated }
    }

    #[inline]
    #[cfg(not(feature = "accumulator"))]
    pub(crate) fn unchanged_with_accumulated() -> Self {
        Self::unchanged()
    }

    /// Returns an unchanged result that propagates accumulated values from both
    /// the memo itself and its inputs.
    #[inline]
    fn unchanged_for_memo(revisions: &QueryRevisions) -> Self {
        #[cfg(not(feature = "accumulator"))]
        let _ = revisions;

        Self::unchanged_with_accumulated(
            #[cfg(feature = "accumulator")]
            revisions.accumulated_including_inputs(),
        )
    }

    pub(crate) const fn is_unchanged(&self) -> bool {
        matches!(self, Self::Unchanged { .. })
    }
}

impl<C> IngredientImpl<C>
where
    C: Configuration,
{
    pub(super) fn maybe_changed_after<'db>(
        &'db self,
        db: &'db C::DbView,
        id: Id,
        revision: Revision,
    ) -> VerifyResult {
        let db = QueryDb::new(db);
        let zalsa = db.zalsa();
        db.zalsas().unwind_if_revision_cancelled();

        // The slot is stable across retries, but its contents can change while
        // we wait for another thread to release the claim.
        let memo_slot = self.memo_slot(zalsa, id);
        loop {
            crate::tracing::debug!(
                "{database_key_index:?}: maybe_changed_after(revision = {revision:?})",
                database_key_index = self.database_key_index(id)
            );

            // Check if we have a verified version: this is the hot path.
            let Some(memo) = memo_slot.get_erased() else {
                // No memo? Assume has changed.
                return VerifyResult::changed();
            };

            let header = memo.header();
            if self.shallow_verify_final_memo(
                zalsa,
                id,
                header,
                #[cfg(feature = "detailed-trace")]
                memo.has_value(),
            ) {
                return if header.revisions.changed_at > revision {
                    VerifyResult::changed()
                } else {
                    VerifyResult::unchanged_for_memo(&header.revisions)
                };
            }

            if let Some(result) = self.maybe_changed_after_cold(
                &db,
                self.database_key_index(id),
                revision,
                &memo_slot,
            ) {
                return result;
            }
        }
    }

    fn maybe_changed_after_cold(
        &self,
        db: &QueryDb<'_, C::DbView>,
        database_key_index: DatabaseKeyIndex,
        revision: Revision,
        memo_slot: &MemoSlot<'_>,
    ) -> Option<VerifyResult> {
        enum ColdResult<'db> {
            Retry,
            Verified(VerifyResult),
            Reexecute {
                claim_guard: ClaimGuard<'db>,
                old_memo: ErasedMemo<'db>,
            },
        }

        fn inner<'db>(
            sync_table: &'db SyncTable,
            db: &QueryDb<'db, dyn Database>,
            memo_slot: &MemoSlot<'db>,
            database_key_index: DatabaseKeyIndex,
            revision: Revision,
        ) -> ColdResult<'db> {
            let zalsas = db.zalsas();
            if let Some(memo) = memo_slot.get_erased()
                && memo.header().revisions.is_cyclic()
                && !memo.header().verify_cycle(db, Caller::Verify)
            {
                return ColdResult::Verified(VerifyResult::Cycle);
            }
            // We only need to know whether the dependency may have changed.
            // If waiting for a transferred lock would deadlock, report a
            // cycle instead of claiming it.
            let claim_guard = match sync_table.try_claim(
                zalsas,
                database_key_index.key_index(),
                Reentrancy::Deny,
            ) {
                ClaimResult::Claimed(guard) => guard,
                ClaimResult::Running(blocked_on) => {
                    return if blocked_on.try_block_on(zalsas, database_key_index) {
                        ColdResult::Retry
                    } else {
                        ColdResult::Verified(VerifyResult::Cycle)
                    };
                }
                ClaimResult::Cycle => {
                    // The query is already executing, and its value can still change.
                    crate::tracing::debug!(
                        "hit cycle at {database_key_index:?} in `maybe_changed_after`",
                    );
                    return ColdResult::Verified(VerifyResult::Cycle);
                }
            };

            // Load the current memo after claiming the query because it may have changed while
            // this query was blocked on another thread.
            let Some(old_memo) = memo_slot.get_erased() else {
                return ColdResult::Verified(VerifyResult::changed());
            };

            let old_header = old_memo.header();

            crate::tracing::debug!(
                "{database_key_index:?}: maybe_changed_after_cold, successful claim, \
                    revision = {revision:?}, old_memo = {old_memo:#?}",
                old_memo = old_header.tracing_debug(old_memo.has_value()),
            );

            match old_header.verify_memo(
                db,
                &claim_guard,
                #[cfg(feature = "detailed-trace")]
                old_memo.has_value(),
            ) {
                VerifyResult::Unchanged { .. } => {
                    // A provisional value can be reused by its cycle, but the caller asks about a
                    // final value, so assume that it changed.
                    let changed = old_header.revisions.changed_at > revision
                        || old_header.may_be_provisional();
                    return ColdResult::Verified(if changed {
                        VerifyResult::changed()
                    } else {
                        VerifyResult::unchanged_for_memo(&old_header.revisions)
                    });
                }
                // Executing this query now would read a provisional value of the executing query.
                // If that query no longer depends on this one, it never iterates over the resulting
                // provisional memo. Keep the old memo and let the caller execute instead. If it still
                // calls this query, `fetch` executes it.
                VerifyResult::Cycle => return ColdResult::Verified(VerifyResult::Cycle),
                VerifyResult::Changed => {}
            }

            // If the memo is not provisional, the generic continuation can check whether it has
            // an old value and re-execute. The result may equal the old value and be backdated, in
            // which case the new memo has not logically changed.
            if !old_header.may_be_provisional() && zalsas.local().can_execute_dependency() {
                ColdResult::Reexecute {
                    claim_guard,
                    old_memo,
                }
            } else {
                ColdResult::Verified(VerifyResult::changed())
            }
        }

        match inner(
            &self.sync_table,
            &db.as_dyn_database(),
            memo_slot,
            database_key_index,
            revision,
        ) {
            ColdResult::Retry => None,
            ColdResult::Verified(result) => Some(result),
            ColdResult::Reexecute {
                claim_guard,
                old_memo,
            } => {
                let old_memo = old_memo.downcast::<C>();

                if old_memo.value.is_none() {
                    return Some(VerifyResult::changed());
                }

                let memo = self.execute(db, claim_guard, Some(old_memo))?;
                let changed_at = memo.header.revisions.changed_at;

                // Always assume that a provisional value has changed.
                //
                // We don't know if a provisional value has actually changed. To determine whether
                // a provisional value has changed, we need to iterate the outer cycle, which cannot
                // be done here.
                Some(
                    if changed_at > revision || memo.header.may_be_provisional() {
                        VerifyResult::changed()
                    } else {
                        VerifyResult::unchanged_for_memo(&memo.header.revisions)
                    },
                )
            }
        }
    }

    /// Try to reuse a final memo without claiming the query. Only advancing
    /// `verified_at` needs the key for the validation event and tracked outputs.
    #[inline]
    pub(super) fn shallow_verify_final_memo(
        &self,
        zalsa: &Zalsa,
        id: Id,
        header: &MemoHeader,
        #[cfg(feature = "detailed-trace")] has_value: bool,
    ) -> bool {
        let update = header.shallow_verify_memo(
            zalsa,
            #[cfg(feature = "detailed-trace")]
            self.database_key_index(id),
            #[cfg(feature = "detailed-trace")]
            has_value,
        );

        if !update.yes() || header.may_be_provisional() {
            return false;
        }

        if update != ShallowUpdate::Verified {
            header.update_shallow(zalsa, self.database_key_index(id), update);
        }
        true
    }
}

impl MemoHeader {
    /// See [`CycleRevisionsRef::verify_cycle`](crate::cycle::revisions::CycleRevisionsRef::verify_cycle).
    pub(super) fn verify_cycle(&self, db: &QueryDb<'_, dyn Database>, caller: Caller) -> bool {
        self.mark_final_if_finalized();
        match self.revisions.cycle() {
            Some(revisions) if !self.may_be_provisional() => {
                revisions.verify_cycle(db, self.verified_at.load(), caller)
            }
            _ => true,
        }
    }

    /// Verifies whether this memo is still valid in the current revision.
    pub(super) fn verify_memo(
        &self,
        db: &QueryDb<'_, dyn Database>,
        claim_guard: &ClaimGuard<'_>,
        #[cfg(feature = "detailed-trace")] has_value: bool,
    ) -> VerifyResult {
        let zalsa = db.zalsa();
        let database_key_index = claim_guard.database_key_index();

        self.mark_final_if_finalized();

        let can_shallow_update = self.shallow_verify_memo(
            zalsa,
            #[cfg(feature = "detailed-trace")]
            database_key_index,
            #[cfg(feature = "detailed-trace")]
            has_value,
        );
        if can_shallow_update.yes()
            && self.validate_may_be_provisional(
                db.zalsas(),
                database_key_index,
                #[cfg(feature = "detailed-trace")]
                has_value,
            )
        {
            self.update_shallow(zalsa, database_key_index, can_shallow_update);
            VerifyResult::unchanged()
        } else {
            self.deep_verify_memo(
                db,
                claim_guard,
                #[cfg(feature = "detailed-trace")]
                has_value,
            )
        }
    }

    /// Checks whether the memo is current or can be verified by durability alone.
    /// Does only a shallow O(1) check, doesn't walk the dependencies.
    ///
    /// In general, a provisional memo (from cycle iteration) does not verify. Since we don't
    /// eagerly finalize all provisional memos in cycle iteration, the caller with a claim
    /// first checks whether it belongs to the converged iteration.
    #[inline]
    pub(super) fn shallow_verify_memo(
        &self,
        zalsa: &Zalsa,
        #[cfg(feature = "detailed-trace")] database_key_index: DatabaseKeyIndex,
        #[cfg(feature = "detailed-trace")] has_value: bool,
    ) -> ShallowUpdate {
        #[cfg(feature = "detailed-trace")]
        crate::tracing::debug!(
            "{database_key_index:?}: shallow_verify_memo(memo = {memo:#?})",
            memo = self.tracing_debug(has_value)
        );
        let verified_at = self.verified_at.load();
        let revision_now = zalsa.current_revision();

        if verified_at == revision_now {
            // Already verified.
            return ShallowUpdate::Verified;
        }

        self.shallow_verify_memo_cold(
            zalsa,
            #[cfg(feature = "detailed-trace")]
            database_key_index,
            verified_at,
        )
    }

    #[cold]
    #[inline(never)]
    fn shallow_verify_memo_cold(
        &self,
        zalsa: &Zalsa,
        #[cfg(feature = "detailed-trace")] database_key_index: DatabaseKeyIndex,
        verified_at: Revision,
    ) -> ShallowUpdate {
        if self.revisions.is_cyclic() {
            return self.shallow_verify_participant(zalsa, verified_at);
        }
        let last_changed = zalsa.last_changed_revision(self.revisions.durability);
        #[cfg(feature = "detailed-trace")]
        crate::tracing::trace!(
            "{database_key_index:?}: check_durability({database_key_index:#?}, last_changed={:?} <= verified_at={:?}) = {:?}",
            last_changed,
            verified_at,
            last_changed <= verified_at,
        );
        if last_changed <= verified_at {
            // No input of the suitable durability has changed since last verified.
            ShallowUpdate::HigherDurability
        } else {
            ShallowUpdate::No
        }
    }

    /// The queries in a cycle are valid together or not at all.
    fn shallow_verify_participant(&self, zalsa: &Zalsa, verified_at: Revision) -> ShallowUpdate {
        if let Some(revisions) = self.revisions.cycle()
            && let Some(head) = revisions.outermost_head()
            && zalsa.last_changed_revision(self.revisions.durability)
                <= verified_at.max(head.verified_at.load())
            && head.mark_verified(zalsa.current_revision())
        {
            ShallowUpdate::HigherDurability
        } else {
            ShallowUpdate::No
        }
    }

    fn update_shallow(
        &self,
        zalsa: &Zalsa,
        database_key_index: DatabaseKeyIndex,
        update: ShallowUpdate,
    ) {
        if let ShallowUpdate::HigherDurability = update {
            self.mark_as_verified(zalsa, database_key_index);
            self.mark_outputs_as_verified(zalsa, database_key_index);
        }
    }

    /// Validates this memo if it is a provisional memo. Returns true for:
    /// * non provisional memos
    /// * provisional memos that have been successfully marked as verified final, that is, its
    ///   cycle heads have all been finalized.
    /// * provisional memos that have been created in the same revision and iteration and are part of the same cycle.
    #[inline]
    fn validate_may_be_provisional(
        &self,
        zalsas: Zalsas<'_>,
        database_key_index: DatabaseKeyIndex,
        #[cfg(feature = "detailed-trace")] has_value: bool,
    ) -> bool {
        !self.may_be_provisional()
            || self.validate_provisional(
                zalsas,
                database_key_index,
                #[cfg(feature = "detailed-trace")]
                has_value,
            )
    }

    #[cold]
    #[inline(never)]
    fn validate_provisional(
        &self,
        zalsas: Zalsas<'_>,
        database_key_index: DatabaseKeyIndex,
        #[cfg(feature = "detailed-trace")] has_value: bool,
    ) -> bool {
        let cycle_heads = self.cycle_heads();

        if cycle_heads.is_empty() {
            return true;
        }

        #[cfg(feature = "detailed-trace")]
        crate::tracing::trace!(
            "{database_key_index:?}: validate_may_be_provisional(memo = {memo:#?})",
            memo = self.tracing_debug(has_value),
        );

        let verified_at = self.verified_at.load();
        if let QueryOriginRef::Assigned(_) = self.origin() {
            // Whoever has the ID of the struct got it from the execution that assigned this value. If
            // the query that creates the struct executes again, it either assigns an equal value or
            // creates another struct.
            return verified_at == zalsas.zalsa().current_revision();
        }
        validate_same_iteration(zalsas, database_key_index, verified_at, cycle_heads)
    }

    #[cold]
    #[inline(never)]
    fn is_cycle_verified(&self, zalsa: &Zalsa) -> bool {
        self.revisions
            .cycle()
            .and_then(|revisions| revisions.outermost_head())
            .is_some_and(|head| head.is_verified(zalsa.current_revision()))
    }

    /// VerifyResult::Unchanged if the memo's value and `changed_at` time is up-to-date in the
    /// current revision. When this returns Unchanged with no cycle heads, it also updates the
    /// memo's `verified_at` field if needed to make future calls cheaper.
    ///
    /// Takes a [`ClaimGuard`] argument because this function recursively
    /// walks dependencies of `old_memo` and may even execute them to see if their
    /// outputs have changed.
    fn deep_verify_memo(
        &self,
        db: &QueryDb<'_, dyn Database>,
        claim_guard: &ClaimGuard<'_>,
        #[cfg(feature = "detailed-trace")] has_value: bool,
    ) -> VerifyResult {
        let zalsa = db.zalsa();
        let database_key_index = claim_guard.database_key_index();

        match self.origin() {
            QueryOriginRef::Derived(edges) => {
                #[cfg(feature = "detailed-trace")]
                crate::tracing::debug!(
                    "{database_key_index:?}: deep_verify_memo(old_memo = {old_memo:#?})",
                    old_memo = self.tracing_debug(has_value)
                );

                let is_provisional = self.may_be_provisional();

                // If the value is from the same revision but is still provisional, consider it changed
                // because we're now in a new iteration.
                if is_provisional {
                    return VerifyResult::changed();
                }

                // Completing a derived query with provisional reads records an
                // execution even if the query itself has no recovery callback.
                debug_assert!(!self.was_cycle_participant() || self.revisions.cycle().is_some());

                let verified_at = self.verified_at.load();

                let result = if self.revisions.is_cyclic() {
                    // `Self::verify_cycle` verified it before we claimed this query.
                    VerifyResult::changed_if(!self.is_cycle_verified(zalsa))
                } else {
                    deep_verify_edges(db, &self.revisions, verified_at, edges, database_key_index)
                };

                if result.is_unchanged() {
                    self.mark_as_verified(zalsa, database_key_index);
                }

                result
            }

            QueryOriginRef::Assigned(_) => {
                // If the value was assigned by another query,
                // and that query were up-to-date,
                // then we would have updated the `verified_at` field already.
                // So the fact that we are here means that it was not specified
                // during this revision or is otherwise stale.
                //
                // Example of how this can happen:
                //
                // Conditionally specified queries
                // where the value is specified
                // in rev 1 but not in rev 2.
                VerifyResult::changed()
            }
            QueryOriginRef::DerivedUntracked(_) => {
                // Untracked inputs? Have to assume that it changed.
                VerifyResult::changed()
            }
        }
    }
}

fn deep_verify_edges(
    db: &QueryDb<'_, dyn Database>,
    #[allow(unused)] old_revisions: &QueryRevisions,
    old_verified_at: Revision,
    edges: QueryEdges<'_>,
    database_key_index: DatabaseKeyIndex,
) -> VerifyResult {
    #[cfg(feature = "accumulator")]
    let mut inputs = InputAccumulatedValues::Empty;

    // Fully tracked inputs? Iterate over the inputs and check them, one by one.
    //
    // NB: It's important here that we are iterating the inputs in the order that
    // they executed. It's possible that if the value of some input I0 is no longer
    // valid, then some later input I1 might never have executed at all, so verifying
    // it is still up to date is meaningless.
    for edge in edges {
        match edge.kind() {
            QueryEdgeKind::Input => {
                let dependency_index = edge.key();
                let input_result = dependency_index.maybe_changed_after(db, old_verified_at);

                match input_result {
                    VerifyResult::Changed | VerifyResult::Cycle => {
                        return input_result;
                    }
                    #[cfg(feature = "accumulator")]
                    VerifyResult::Unchanged { accumulated } => {
                        inputs |= accumulated;
                    }
                    #[cfg(not(feature = "accumulator"))]
                    VerifyResult::Unchanged { .. } => {}
                }
            }
            QueryEdgeKind::Output => {
                let dependency_index = edge.key();
                // Subtle: Mark outputs as validated now, even though we may
                // later find an input that requires us to re-execute the function.
                // Even if it re-execute, the function will wind up writing the same value,
                // since all prior inputs were green. It's important to do this during
                // this loop, because it's possible that one of our input queries will
                // re-execute and may read one of our earlier outputs
                // (e.g., in a scenario where we do something like
                // `e = Entity::new(..); query(e);` and `query` reads a field of `e`).
                //
                // NB. Accumulators are also outputs, but the above logic doesn't
                // quite apply to them. Since multiple values are pushed, the first value
                // may be unchanged, but later values could be different.
                // In that case, however, the data accumulated
                // by this function cannot be read until this function is marked green,
                // so even if we mark them as valid here, the function will re-execute
                // and overwrite the contents.
                dependency_index.mark_validated_output(db.zalsa(), database_key_index);
            }
        }
    }
    let result = VerifyResult::unchanged_with_accumulated(
        #[cfg(feature = "accumulator")]
        inputs,
    );

    // This value is only read once the memo is verified. It's therefore safe
    // to write a non-final value here.
    #[cfg(feature = "accumulator")]
    old_revisions.accumulated_inputs.store(inputs);

    result
}

/// If this is a provisional memo, validate that it was cached in the same iteration of the
/// same cycle(s) that we are still executing. If so, it is valid for reuse. This avoids
/// runaway re-execution of the same queries within a fixpoint iteration.
fn validate_same_iteration(
    zalsas: Zalsas<'_>,
    memo_database_key_index: DatabaseKeyIndex,
    memo_verified_at: Revision,
    cycle_heads: &CycleHeads,
) -> bool {
    let (zalsa, zalsa_local) = zalsas.into_tuple();
    crate::tracing::trace!("validate_same_iteration({memo_database_key_index:?})",);

    // This is an optimization to avoid unnecessary re-execution within the same revision.
    // Don't apply it when verifying memos from past revisions. We want them to re-execute
    // to verify their cycle heads and all participating queries.
    if memo_verified_at != zalsa.current_revision() {
        return false;
    }

    // Always return `false` for cycle initial values "unless" they are running in the same thread.
    if cycle_heads
        .iter_not_eq(memo_database_key_index)
        .next()
        .is_none()
    {
        let on_stack = zalsa_local.with_query_stack(|stack| {
            stack
                .iter()
                .rev()
                .any(|query| query.database_key_index == memo_database_key_index)
        });

        return on_stack;
    }

    cycle_heads.iter().all(|head| {
        let head_database_key = head.database_key_index;
        let head_key_index = head_database_key.key_index();
        let function = zalsa
            .lookup_ingredient(head_database_key.ingredient_index())
            .as_function()
            .expect("cycle heads must be function ingredients");

        // Waiting for this head must form a cycle, even if its lock was transferred.
        if !function
            .sync_table()
            .would_detect_cycle(zalsa, head_key_index, Reentrancy::Deny)
        {
            return false;
        }
        crate::tracing::trace!("Waiting for {head_database_key:?} results in a cycle");

        function.memo(zalsa, head_key_index).is_some_and(|memo| {
            let header = memo.header();
            header.verified_at.load() == memo_verified_at
                && header.revisions.iteration() == head.iteration.load()
        })
    })
}

#[derive(Copy, Clone, Eq, PartialEq)]
pub(super) enum ShallowUpdate {
    /// The memo is from this revision and has already been verified
    Verified,

    /// The revision for the memo's durability hasn't changed. It can be marked as verified
    /// in this revision.
    HigherDurability,

    /// The memo requires a deep verification.
    No,
}

impl ShallowUpdate {
    pub(super) fn yes(&self) -> bool {
        matches!(
            self,
            ShallowUpdate::Verified | ShallowUpdate::HigherDurability
        )
    }
}
