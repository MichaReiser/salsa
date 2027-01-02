use smallvec::SmallVec;

use crate::active_query::CompletedQuery;
use crate::attach::QueryDb;
use crate::cycle::run::RunRef;
use crate::cycle::{CycleHeads, CycleRecoveryStrategy, IterationStamp, ProvisionalStatus};
use crate::function::memo::{Memo, MemoHeader};
use crate::function::{ClaimGuard, Configuration, IngredientImpl, Reentrancy};
use crate::hash::FxIndexMap;
use crate::plumbing::ZalsaLocal;
use crate::sync::thread;
use crate::zalsa::{Zalsa, Zalsas};
use crate::zalsa_local::{ActiveQueryGuard, QueryRevisions};
use crate::{Cycle, tracing};
use crate::{DatabaseKeyIndex, Event, EventKind, Id};

impl<C> IngredientImpl<C>
where
    C: Configuration,
{
    /// Executes the claimed query and stores a new memo with the result,
    /// backdated if possible. Once this completes, the query will have been
    /// popped off the active query stack.
    ///
    /// # Parameters
    ///
    /// * `db`, the database view and its storage.
    /// * `claim_guard`, the claim on the query to execute.
    /// * `opt_old_memo`, the older memo, if any existed. Used for backdating.
    ///
    /// # Returns
    /// The newly computed memo or `None` if this query is part of a larger cycle
    /// and `execute` blocked on a cycle head running on another thread. In this case,
    /// the memo is potentially outdated and needs to be refetched.
    #[inline(never)]
    pub(super) fn execute<'db>(
        &'db self,
        db: &QueryDb<'db, C::DbView>,
        claim_guard: ClaimGuard<'db>,
        opt_old_memo: Option<&'db Memo<C>>,
    ) -> Option<&'db Memo<C>> {
        claim_guard.start_execution();
        let database_key_index = claim_guard.database_key_index();
        let zalsa = claim_guard.zalsa();

        if let Some(old_memo) = opt_old_memo
            && !old_memo.header.may_be_provisional()
            && let Some(run) = old_memo.header.revisions.cycle()
            && let Some(root) = run.root()
            && !root.withdraw(zalsa.current_revision())
        {
            // Another thread just verified the cycle.
            return None;
        }

        let id = database_key_index.key_index();

        crate::tracing::info!("{:?}: executing query", database_key_index);

        zalsa.event(&|| {
            Event::new(EventKind::WillExecute {
                database_key: database_key_index,
            })
        });

        let (new_value, mut completed_query, completion) = match C::CYCLE_STRATEGY {
            CycleRecoveryStrategy::Panic => {
                let (new_value, active_query) = Self::execute_query(
                    db,
                    claim_guard.zalsa_local().push_query(database_key_index),
                    opt_old_memo.map(|memo| &memo.header),
                );

                (
                    new_value,
                    active_query.pop(IterationStamp::default()),
                    Completion::Release,
                )
            }
            CycleRecoveryStrategy::FallbackImmediate | CycleRecoveryStrategy::Fixpoint => {
                let _cancellation_guard =
                    DisableLocalCancellationGuard::new(claim_guard.zalsa_local());

                self.execute_maybe_iterate(db, opt_old_memo, database_key_index)
            }
        };

        if let Some(old_memo) = opt_old_memo {
            // If the new value is equal to the old one, then it didn't
            // really change, even if some of its inputs have. So we can
            // "backdate" its `changed_at` revision to be the same as the
            // old value.
            self.backdate_if_appropriate(
                old_memo,
                database_key_index,
                &mut completed_query.revisions,
                &new_value,
            );

            // Diff the new outputs with the old, to discard any no-longer-emitted
            // outputs and update the tracked struct IDs for seeding the next revision.
            old_memo
                .header
                .diff_outputs(zalsa, database_key_index, &completed_query);
        }

        #[cfg(not(feature = "persistence"))]
        completed_query.revisions.discard_edges_if_never_change();

        let memo = self.insert_memo(
            zalsa,
            id,
            Memo::new(
                Some(new_value),
                zalsa.current_revision(),
                completed_query.revisions,
            ),
        );

        if let Some(run) = memo.header.revisions.cycle()
            && !memo.header.may_be_provisional()
        {
            run.publish(zalsa);
        }

        // Publish the provisional memo before transferring the lock. Readers
        // then wait for the same thread even if they enter the cycle through
        // different queries. A fetch can still claim this query if waiting
        // would deadlock.
        let transfer_to = match completion {
            Completion::Transfer(outer_cycle) => Some(outer_cycle),
            Completion::Release | Completion::Outdated => None,
        };
        if claim_guard.complete_execution(transfer_to) || matches!(completion, Completion::Outdated)
        {
            None
        } else {
            Some(memo)
        }
    }

    fn execute_maybe_iterate<'db>(
        &'db self,
        db: &QueryDb<'db, C::DbView>,
        opt_old_memo: Option<&'db Memo<C>>,
        database_key_index: DatabaseKeyIndex,
    ) -> (C::Output<'db>, CompletedQuery, Completion) {
        let zalsa = db.zalsa();

        // Our provisional value from the previous iteration, when doing fixpoint iteration.
        // This is different from `opt_old_memo` which might be from a different revision.
        let mut last_provisional_memo_opt: Option<&Memo<C>> = None;

        let current_revision = zalsa.current_revision();
        let mut iteration = IterationStamp::initial(zalsa.runtime().interrupted_solves());
        let mut is_interrupted = false;

        if let Some(old_memo) = opt_old_memo
            && old_memo.header.verified_at.load() == current_revision
            && old_memo.value.is_some()
        {
            if old_memo.header.may_be_provisional()
                && old_memo.header.revisions.iteration().attempt() != iteration.attempt()
            {
                // That solve was interrupted. Like an ordinary query, start over.
                is_interrupted = true;
            } else {
                iteration = old_memo.header.revisions.iteration();
                // Only a head's value is a previous round's value. A query that becomes a head now
                // needs at least two executions.
                if old_memo.header.cycle_heads().contains(&database_key_index) {
                    last_provisional_memo_opt = Some(old_memo);
                }
            }
        }

        let _interrupt_guard = InterruptSolveIfPanicking {
            ingredient: self,
            zalsa,
            id: database_key_index.key_index(),
        };

        let active_query = db.zalsas().local().push_query(database_key_index);
        let mut opt_old_header = opt_old_memo.map(|memo| &memo.header);
        if is_interrupted && let Some(old_header) = opt_old_header.take() {
            old_header.seed_active_query(zalsa, &active_query);
            old_header.discard();
        }
        let (new_value, active_query) = Self::execute_query(db, active_query, opt_old_header);

        // Most queries finish their first iteration without cycle heads. Pop directly
        // to avoid copying `CompletedQuery` into and out of `try_complete_query`'s result.
        // Later iterations must advance the stamp even if no cycle heads remain.
        let (new_value, completed_query, completion) =
            if iteration.is_initial_iteration() && !active_query.has_cycle_heads() {
                (
                    new_value,
                    active_query.pop(IterationStamp::default()),
                    Completion::Release,
                )
            } else {
                self.iterate(
                    db,
                    database_key_index,
                    iteration,
                    last_provisional_memo_opt,
                    (new_value, active_query),
                )
            };

        tracing::debug!(
            "{database_key_index:?}: execute_maybe_iterate: result.revisions = {revisions:#?}",
            revisions = &completed_query.revisions
        );

        (new_value, completed_query, completion)
    }

    // Keep the retry loop in a separate stack frame so nested queries don't all
    // reserve space for cycle recovery while executing their first iteration.
    #[cold]
    fn iterate<'db>(
        &'db self,
        db: &QueryDb<'db, C::DbView>,
        database_key_index: DatabaseKeyIndex,
        mut iteration: IterationStamp,
        mut last_provisional_memo_opt: Option<&'db Memo<C>>,
        mut execution: (C::Output<'db>, ActiveQueryGuard<'db>),
    ) -> (C::Output<'db>, CompletedQuery, Completion) {
        let zalsa = db.zalsa();
        let id = database_key_index.key_index();
        let current_revision = zalsa.current_revision();
        let mut value_before_nested_round = None;

        loop {
            let (mut new_value, active_query) = execution;

            // The initial value has a later stamp if another solve was interrupted meanwhile.
            if let Some(memo) = self.get_memo(zalsa, id)
                && memo.header.may_be_provisional()
                && memo.header.verified_at.load() == current_revision
            {
                iteration = iteration.max(memo.header.revisions.iteration());
            }

            let (mut active_query, mut cycle_heads, outer_cycle, mut cycle_iteration) =
                match try_complete_query(active_query, db.zalsas(), iteration) {
                    QueryExecutionOutcome::Completed(completed_query) => {
                        break (new_value, completed_query, Completion::Release);
                    }
                    QueryExecutionOutcome::Outdated {
                        active_query,
                        cycle_heads,
                    } => {
                        let completed_query =
                            complete_cycle_participant(active_query, cycle_heads, iteration);
                        break (new_value, completed_query, Completion::Outdated);
                    }
                    QueryExecutionOutcome::Participant {
                        mut active_query,
                        cycle_heads,
                        outer_cycle,
                    } => {
                        // For FallbackImmediate, use the fallback value instead of the computed value
                        // for all cycle participants. This ensures that the results don't depend on the query call order, see
                        // https://github.com/salsa-rs/salsa/pull/798#issuecomment-2812855285.
                        if C::CYCLE_STRATEGY == CycleRecoveryStrategy::FallbackImmediate {
                            new_value =
                                C::cycle_initial(db.view(), id, None, C::id_to_input(zalsa, id));
                            assert_no_new_cycle_heads(
                                &cycle_heads,
                                active_query.take_cycle_heads(),
                                database_key_index,
                            );
                        }

                        let completed_query =
                            complete_cycle_participant(active_query, cycle_heads, iteration);
                        break (
                            new_value,
                            completed_query,
                            Completion::Transfer(outer_cycle),
                        );
                    }
                    QueryExecutionOutcome::CycleHead {
                        active_query,
                        cycle_heads,
                        outer_cycle,
                        cycle_iteration,
                    } => (active_query, cycle_heads, outer_cycle, cycle_iteration),
                };

            // Get the last provisional value for this query so that we can compare it with the new value
            // to test if the cycle converged.
            let last_provisional_memo = last_provisional_memo_opt.unwrap_or_else(|| {
                // This is our first time around the loop; a provisional value must have been
                // inserted into the memo table when the cycle was hit, so let's pull our
                // initial provisional value from there.
                let memo = self.get_memo(zalsa, id).unwrap_or_else(|| {
                    unreachable!(
                        "{database_key_index:#?} is a cycle head, \
                         but no provisional memo found"
                    )
                });

                debug_assert!(memo.header.may_be_provisional());
                memo
            });

            let last_provisional_value = last_provisional_memo.value();

            let last_provisional_value = last_provisional_value.expect(
                "`fetch_cold_cycle` should have inserted a provisional memo with Cycle::initial",
            );
            tracing::debug!(
                "{database_key_index:?}: execute: \
                I am a cycle head, comparing last provisional value with new value"
            );

            // For FallbackImmediate, the value always converges immediately (we use the
            // fallback directly). We still iterate if metadata hasn't converged.
            // For Fixpoint, ask the recovery function what value to use and check convergence.
            let value_converged = if C::CYCLE_STRATEGY == CycleRecoveryStrategy::FallbackImmediate {
                // Use the fallback value instead of the computed value.
                new_value = C::cycle_initial(db.view(), id, None, C::id_to_input(zalsa, id));
                true
            } else {
                let cycle = Cycle {
                    head_ids: cycle_heads.ids(),
                    id,
                    iteration: cycle_iteration.iteration_as_u32(),
                };

                // Passing the previous result to recovery is an implicit read. Record it
                // here to preserve dependency order relative to body and recovery reads.
                active_query.report_previous_result_read(&last_provisional_memo.header.revisions);

                // We are in a cycle that hasn't converged; ask the user's
                // cycle-recovery function what to do (it may return the same value or a different one):
                new_value = C::recover_from_cycle(
                    db.view(),
                    &cycle,
                    last_provisional_value,
                    new_value,
                    C::id_to_input(zalsa, id),
                );

                C::values_equal(&new_value, last_provisional_value)
            };

            let new_cycle_heads = active_query.take_cycle_heads();
            assert_no_new_cycle_heads(&cycle_heads, new_cycle_heads, database_key_index);

            // If the enclosing solve is oscillating, distinguish a new nested head's
            // result from its initializer. A sibling that observed the seed must
            // re-execute when the outer query fetches it after this head returns.
            if !value_converged
                && last_provisional_memo_opt.is_none()
                && outer_cycle.is_some_and(|outer| outer_repeated_value(zalsa, outer))
            {
                cycle_iteration = cycle_iteration
                    .increment_iteration()
                    .expect("too many cycle iterations");
                cycle_heads.update_iteration_count_mut(database_key_index, cycle_iteration);
            }

            let mut completed_query = match try_complete_cycle_head(
                active_query,
                zalsa,
                cycle_heads,
                &last_provisional_memo.header.revisions,
                outer_cycle,
                iteration,
                cycle_iteration,
                value_converged,
            ) {
                Ok(completed_query) => {
                    break (
                        new_value,
                        completed_query,
                        outer_cycle.map_or(Completion::Release, Completion::Transfer),
                    );
                }
                Err((completed_query, new_iteration)) => {
                    iteration = new_iteration;
                    completed_query
                }
            };

            // A changing branch can promote a participant to a head in one round
            // and demote it in the next. If the outer value goes A -> B -> A,
            // another promotion can repeat the same sequence of seed reads.
            if !value_converged
                && value_before_nested_round.is_some_and(|v| C::values_equal(v, &new_value))
            {
                completed_query.revisions.set_repeated_value();
            }
            let heads = completed_query.revisions.cycle_heads();
            value_before_nested_round =
                if !value_converged && heads.iter_not_eq(database_key_index).next().is_some() {
                    last_provisional_memo_opt.and_then(Memo::value)
                } else {
                    None
                };

            let new_memo = self.insert_memo(
                zalsa,
                id,
                Memo::new(Some(new_value), current_revision, completed_query.revisions),
            );

            last_provisional_memo_opt = Some(new_memo);

            let active_query = db.zalsas().local().push_query(database_key_index);
            // The next iteration may recreate tracked structs that were stale this time.
            // Seed their IDs so that we can reuse them or remove them on convergence.
            active_query.seed_tracked_struct_ids(&completed_query.stale_tracked_structs, true);
            execution = Self::execute_query(db, active_query, Some(&new_memo.header));
        }
    }

    #[inline]
    fn execute_query<'db>(
        db: &QueryDb<'db, C::DbView>,
        active_query: ActiveQueryGuard<'db>,
        opt_old_header: Option<&MemoHeader>,
    ) -> (C::Output<'db>, ActiveQueryGuard<'db>) {
        let zalsa = db.zalsa();
        if let Some(old_header) = opt_old_header {
            old_header.seed_active_query(zalsa, &active_query);
        }

        // Query was not previously executed, or value is potentially
        // stale, or value is absent. Let's execute!
        let new_value = C::execute(
            db.view(),
            C::id_to_input(zalsa, active_query.database_key_index.key_index()),
        );

        (new_value, active_query)
    }
}

/// What happens to the claim once the new memo is stored.
enum Completion {
    Release,
    /// The query is part of a cycle, whose head takes over the lock.
    Transfer(DatabaseKeyIndex),
    /// A thread that ran one of the cycle heads doesn't wait for this query anymore, so that head
    /// gets a new value without it. The query has to run again.
    Outdated,
}

enum QueryExecutionOutcome<'db> {
    Completed(CompletedQuery),
    Participant {
        active_query: ActiveQueryGuard<'db>,
        cycle_heads: CycleHeads,
        outer_cycle: DatabaseKeyIndex,
    },
    /// None of the cycle heads that it read from waits for this query.
    Outdated {
        active_query: ActiveQueryGuard<'db>,
        cycle_heads: CycleHeads,
    },
    CycleHead {
        active_query: ActiveQueryGuard<'db>,
        cycle_heads: CycleHeads,
        outer_cycle: Option<DatabaseKeyIndex>,
        cycle_iteration: IterationStamp,
    },
}

impl MemoHeader {
    fn seed_active_query(&self, zalsa: &Zalsa, active_query: &ActiveQueryGuard<'_>) {
        // If we already executed this query once, then use the tracked-struct ids from the
        // previous execution as the starting point for the new one.
        active_query.seed_tracked_struct_ids(
            self.revisions.tracked_struct_ids(),
            self.revisions.cycle().is_some(),
        );

        // Carry over outputs and revision metadata from a previous iteration so that
        // tracked structs owned by the query remain alive even if this iteration no
        // longer creates them. Inputs are recorded when the previous result is read.
        // The same applies to a discarded result, if the solve that should have replaced it was
        // interrupted too.
        if self.may_be_provisional()
            && (self.verified_at.load() == zalsa.current_revision() || self.is_discarded())
        {
            active_query.seed_iteration(&self.revisions);
        }

        self.seed_changed_at(zalsa, active_query);
    }

    /// An ordinary query reads the change that invalidated its old result again. A query in a cycle
    /// may not: what it reads also depends on where the cycle is entered, and on whether there
    /// still is a cycle. Start from the revision of that change, so that the new result never looks
    /// older than it.
    #[inline]
    pub(super) fn seed_changed_at(&self, zalsa: &Zalsa, active_query: &ActiveQueryGuard<'_>) {
        if self.revisions.is_cyclic() {
            self.seed_changed_at_cold(zalsa, active_query);
        }
    }

    #[cold]
    fn seed_changed_at_cold(&self, zalsa: &Zalsa, active_query: &ActiveQueryGuard<'_>) {
        let changed_at = if !self.may_be_provisional() {
            zalsa.last_changed_revision(self.revisions.durability)
        } else if self.verified_at.load() == zalsa.current_revision() {
            // An earlier round of this solve, or of one that was interrupted.
            self.revisions.changed_at
        } else {
            // That solve replaced the last final result, so it's unknown what changed.
            zalsa.current_revision()
        };
        active_query.report_changed_at(changed_at);
    }
}

fn try_complete_query<'db>(
    mut active_query: ActiveQueryGuard<'db>,
    zalsas: Zalsas<'db>,
    iteration: IterationStamp,
) -> QueryExecutionOutcome<'db> {
    let database_key_index = active_query.database_key_index;

    // Take the cycle heads to not-fight-rust's-borrow-checker.
    let mut cycle_heads = active_query.take_cycle_heads();

    if cycle_heads.is_empty() {
        // `execute_maybe_iterate` handles the initial iteration without cycle heads.
        // If a later iteration loses its heads, we still need to advance its stamp.
        debug_assert!(!iteration.is_initial_iteration());
        let iteration = next_iteration(database_key_index, iteration);

        return QueryExecutionOutcome::Completed(active_query.pop(iteration));
    }

    let zalsa = zalsas.zalsa();
    let (max_iteration, depends_on_self) =
        collect_all_cycle_heads(zalsa, &mut cycle_heads, database_key_index, iteration);

    let outer_cycle = outer_cycle(zalsas, &cycle_heads, database_key_index);

    // Did the new result we got depend on our own provisional value, in a cycle?
    // If not, return because this query is not a cycle head.
    if !depends_on_self {
        let Some(outer_cycle) = outer_cycle else {
            return QueryExecutionOutcome::Outdated {
                active_query,
                cycle_heads,
            };
        };

        return QueryExecutionOutcome::Participant {
            active_query,
            cycle_heads,
            outer_cycle,
        };
    }

    // If this is the outermost cycle, use the maximum iteration count of all cycles.
    // This is important for when later iterations introduce new cycle heads (that then
    // become the outermost cycle). We want to ensure that the iteration count keeps increasing
    // for all queries or they won't be re-executed because `validate_same_iteration` would
    // pass when we go from 1 -> 0 and then increment by 1 to 1).
    let cycle_iteration = if outer_cycle.is_none() {
        max_iteration
    } else {
        // Otherwise keep the iteration count because outer cycles
        // already have a cycle head with this exact iteration count (and we don't allow
        // heads from different iterations).
        iteration
    };

    QueryExecutionOutcome::CycleHead {
        active_query,
        cycle_heads,
        outer_cycle,
        cycle_iteration,
    }
}

#[must_use]
struct DisableLocalCancellationGuard<'a> {
    zalsa_local: &'a ZalsaLocal,
    was_disabled: bool,
}

impl<'a> DisableLocalCancellationGuard<'a> {
    #[inline]
    fn new(zalsa_local: &'a ZalsaLocal) -> Self {
        Self {
            zalsa_local,
            was_disabled: zalsa_local.set_cancellation_disabled(true),
        }
    }
}

impl Drop for DisableLocalCancellationGuard<'_> {
    #[inline]
    fn drop(&mut self) {
        self.zalsa_local
            .set_cancellation_disabled(self.was_disabled);
    }
}

/// Makes the next call of a cycle head start over if this one unwinds, instead of continuing with the
/// last provisional value.
struct InterruptSolveIfPanicking<'a, C: Configuration> {
    ingredient: &'a IngredientImpl<C>,
    zalsa: &'a Zalsa,
    id: Id,
}

impl<C: Configuration> Drop for InterruptSolveIfPanicking<'_, C> {
    fn drop(&mut self) {
        if thread::panicking()
            && self
                .ingredient
                .get_memo(self.zalsa, self.id)
                .is_some_and(|memo| {
                    memo.header.may_be_provisional()
                        && memo.header.verified_at.load() == self.zalsa.current_revision()
                })
        {
            self.zalsa.runtime().add_interrupted_solve();
        }
    }
}

/// Returns the key of any potential outer cycle head or `None` if there is no outer cycle.
///
/// That is, any query that's currently blocked on the result computed by this query (claiming it results in a cycle).
fn outer_cycle(
    zalsas: Zalsas<'_>,
    cycle_heads: &CycleHeads,
    current_key: DatabaseKeyIndex,
) -> Option<DatabaseKeyIndex> {
    let (zalsa, zalsa_local) = zalsas.into_tuple();
    // First, look for the outer most cycle head on the same thread.
    // Using the outer most over the inner most should reduce the need
    // for transitive transfers.
    if let Some(same_thread) = zalsa_local.with_query_stack(|stack| {
        stack
            .iter()
            .find(|active_query| {
                active_query.database_key_index != current_key
                    && cycle_heads.contains(&active_query.database_key_index)
            })
            .map(|active_query| active_query.database_key_index)
    }) {
        return Some(same_thread);
    }

    // Check for an outer cycle head running on a different thread. Allow
    // reentrancy so a transferred inner head cannot become the transfer target.
    cycle_heads
        .iter_not_eq(current_key)
        .find(|head| {
            let function = zalsa
                .lookup_ingredient(head.database_key_index.ingredient_index())
                .as_function()
                .expect("cycle heads must be function ingredients");

            function.sync_table().would_detect_cycle(
                zalsa,
                head.database_key_index.key_index(),
                Reentrancy::Allow,
            )
        })
        .map(|head| head.database_key_index)
}

/// Ensure that we resolve the latest cycle heads from any provisional value this query depended on during execution.
///
/// ```txt
/// E -> C -> D -> B -> A -> B (cycle)
///                     -- A completes, heads = [B]
/// E -> C -> D -> B -> C (cycle)
///                  -> D (cycle)
///                -- B completes, heads = [B, C, D]
/// E -> C -> D -> E (cycle)
///           -- D completes, heads = [E, B, C, D]
/// E -> C
///      -- C completes, heads = [E, B, C, D]
/// E -> X -> A
///      -- X completes, heads = [B]
/// ```
///
/// Note how `X` only depends on `A`. It doesn't know that it's part of the outer cycle `X`.
/// An old implementation resolved the cycle heads 1-level deep but that's not enough, because
/// `X` then completes with `[B, C, D]` as it's heads. But `B`, `C`, and `D` are no longer on the stack
/// when `X` completes (which is the real outermost cycle). That's why we need to resolve all cycle heads
/// recursively, so that `X` completes with `[B, C, D, E]
fn collect_all_cycle_heads(
    zalsa: &Zalsa,
    cycle_heads: &mut CycleHeads,
    database_key_index: DatabaseKeyIndex,
    iteration: IterationStamp,
) -> (IterationStamp, bool) {
    let provisional_status = |head: DatabaseKeyIndex| {
        zalsa
            .lookup_ingredient(head.ingredient_index())
            .as_function()
            .expect("cycle heads must be function ingredients")
            .provisional_status(zalsa, head.key_index())
    };

    let mut missing_heads = FxIndexMap::default();
    let mut max_iteration = iteration;
    let mut depends_on_self = false;
    let mut pending: SmallVec<[DatabaseKeyIndex; 4]> = cycle_heads
        .iter()
        .map(|head| head.database_key_index)
        .collect();

    while let Some(head) = pending.pop() {
        if head == database_key_index {
            depends_on_self = true;
            continue;
        }

        // Another thread can have finished this head since its provisional value was read. The cycle
        // can't converge with that value, see `RunRef::has_converged`.
        let Some(ProvisionalStatus::Provisional {
            iteration,
            cycle_heads: nested_heads,
        }) = provisional_status(head)
        else {
            continue;
        };
        max_iteration = max_iteration.max(iteration);

        for nested in nested_heads {
            let nested = nested.database_key_index;
            if cycle_heads.contains(&nested) || missing_heads.contains_key(&nested) {
                continue;
            }
            // This query only read `head`, so use the current stamp of `nested`: the one in the list
            // is from when `head` read it. It can also belong to a cycle that is over by now.
            if let Some(ProvisionalStatus::Provisional { iteration, .. }) =
                provisional_status(nested)
                && is_running_cycle(zalsa, nested)
            {
                missing_heads.insert(nested, iteration);
                pending.push(nested);
            }
        }
    }

    cycle_heads.extend_missing(missing_heads);

    (max_iteration, depends_on_self)
}

/// Whether waiting for `head` would be a cycle, also if it transferred its lock.
fn is_running_cycle(zalsa: &Zalsa, head: DatabaseKeyIndex) -> bool {
    zalsa
        .lookup_ingredient(head.ingredient_index())
        .as_function()
        .expect("cycle heads must be function ingredients")
        .sync_table()
        .would_detect_cycle(zalsa, head.key_index(), Reentrancy::Deny)
}

/// Finish a participant whose lock will move to the outer cycle head.
fn complete_cycle_participant(
    active_query: ActiveQueryGuard,
    cycle_heads: CycleHeads,
    iteration: IterationStamp,
) -> CompletedQuery {
    let database_key_index = active_query.database_key_index;
    let iteration = next_iteration(database_key_index, iteration);

    let mut completed_query = active_query.pop_cycle(iteration);

    *completed_query.revisions.verified_final.get_mut() = false;
    completed_query
        .revisions
        .set_cycle_heads(cycle_heads, iteration);

    completed_query
}

/// Tries to complete the cycle head if it has converged.
///
/// Returns `Ok` if the cycle head has converged or if it is part of an outer cycle.
/// Returns `Err` if the cycle head needs to keep iterating.
#[allow(clippy::too_many_arguments)]
fn try_complete_cycle_head(
    active_query: ActiveQueryGuard,
    zalsa: &Zalsa,
    mut cycle_heads: CycleHeads,
    last_provisional_revisions: &QueryRevisions,
    outer_cycle: Option<DatabaseKeyIndex>,
    iteration: IterationStamp,
    max_iteration: IterationStamp,
    value_converged: bool,
) -> Result<CompletedQuery, (CompletedQuery, IterationStamp)> {
    let me = active_query.database_key_index;
    let mut completed_query = active_query.pop_cycle(iteration);

    if value_converged {
        confirm_value(&completed_query.revisions, last_provisional_revisions);
    }

    if let Some(outer_cycle) = outer_cycle {
        tracing::info!(
            "Detected nested cycle {me:?}, iterate it as part of the outer cycle {outer_cycle:?}"
        );

        completed_query
            .revisions
            .set_cycle_heads(cycle_heads, max_iteration);
        *completed_query.revisions.verified_final.get_mut() = false;

        return Ok(completed_query);
    }

    // This is the outermost cycle, drive the cycle forward:
    // ..test if all inner cycles have converged as well.
    let converged = value_converged
        && completed_query
            .revisions
            .cycle()
            .is_some_and(RunRef::has_converged);

    if converged {
        tracing::debug!(
            "{me:?}: execute: fixpoint iteration has a final value after {max_iteration:?} iterations",
            max_iteration = max_iteration.iteration()
        );

        *completed_query.revisions.verified_final.get_mut() = true;

        zalsa.event(&|| {
            Event::new(EventKind::DidFinalizeCycle {
                database_key: me,
                iteration: max_iteration.iteration(),
            })
        });

        return Ok(completed_query);
    }

    // The fixpoint iteration hasn't converged. Iterate again...
    let iteration = next_iteration(me, max_iteration);

    zalsa.event(&|| {
        Event::new(EventKind::WillIterateCycle {
            database_key: me,
            iteration: iteration.iteration(),
        })
    });

    tracing::info!(
        "{me:?}: execute: iterate again ({iteration:?})...",
        iteration = iteration.iteration()
    );

    // Update the iteration count of nested cycles.
    for head in cycle_heads.iter_not_eq(me) {
        let key = head.database_key_index;
        // Another thread can be running this head again. It sets its own stamps.
        if is_running_cycle(zalsa, key)
            && let Some(memo) = zalsa
                .lookup_ingredient(key.ingredient_index())
                .as_function()
                .and_then(|function| function.memo(zalsa, key.key_index()))
        {
            memo.header().set_cycle_iteration_count(key, iteration);
        }
    }

    debug_assert!(completed_query.revisions.cycle_heads().is_empty());

    cycle_heads.update_iteration_count_mut(me, iteration);
    completed_query
        .revisions
        .set_cycle_heads(cycle_heads, iteration);
    *completed_query.revisions.verified_final.get_mut() = false;

    Err((completed_query, iteration))
}

fn next_iteration(query: DatabaseKeyIndex, iteration: IterationStamp) -> IterationStamp {
    iteration.increment_iteration().unwrap_or_else(|| {
        tracing::warn!("{query:?}: execute: too many cycle iterations");
        panic!("{query:?}: execute: too many cycle iterations")
    })
}

/// Records that a new run computed an equal value again. The cycle still has to run again if the
/// metadata changed, so that the other members see the new durability and date.
fn confirm_value(new: &QueryRevisions, last: &QueryRevisions) {
    if let Some(run) = new.cycle()
        && let Some(last_run) = last.cycle()
    {
        let same_metadata = last.durability == new.durability
            && last.changed_at == new.changed_at
            && last.is_derived_untracked() == new.is_derived_untracked();
        run.confirm(last_run.get(), same_metadata);
    }
}

fn outer_repeated_value(zalsa: &Zalsa, outer: DatabaseKeyIndex) -> bool {
    zalsa
        .lookup_ingredient(outer.ingredient_index())
        .as_function()
        .expect("cycle heads must be function ingredients")
        .memo(zalsa, outer.key_index())
        .is_some_and(|memo| memo.header().revisions.repeated_value())
}

fn assert_no_new_cycle_heads(
    cycle_heads: &CycleHeads,
    new_cycle_heads: CycleHeads,
    me: DatabaseKeyIndex,
) {
    if let Some(head) = new_cycle_heads.difference(cycle_heads).next() {
        panic!(
            "Cycle recovery function for {me:?} introduced a cycle, depending on {:?}. This is not allowed.",
            head.database_key_index
        );
    }
}
