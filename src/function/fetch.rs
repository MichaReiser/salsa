use crate::attach::QueryDb;
use crate::cycle::revisions::{Caller, ReadKind};
use crate::cycle::{CycleRecoveryStrategy, IterationStamp};
use crate::function::eviction::EvictionPolicy;
use crate::function::memo::Memo;
use crate::function::sync::ClaimResult;
use crate::function::{Configuration, IngredientImpl, Reentrancy};
use crate::table::memo::MemoSlot;
use crate::zalsa::Zalsa;
use crate::zalsa_local::{ActiveQueryGuard, QueryRevisions};
use crate::{DatabaseKeyIndex, Id};

/// Fetch the memo for `id` in the database that supplied the query view.
#[inline]
pub fn fetch<'db, C: Configuration>(db: &QueryDb<'db, C::DbView>, id: Id) -> &'db C::Output<'db> {
    IngredientImpl::<C>::from_db(db).fetch(db, id)
}

impl<C> IngredientImpl<C>
where
    C: Configuration,
{
    #[inline]
    pub(super) fn fetch<'db>(
        &'db self,
        db: &QueryDb<'db, C::DbView>,
        id: Id,
    ) -> &'db C::Output<'db> {
        let zalsas = db.zalsas();
        zalsas.unwind_if_revision_cancelled();

        #[cfg(feature = "detailed-trace")]
        let _span =
            crate::tracing::debug_span!("fetch", query = ?self.database_key_index(id)).entered();

        let (memo, memo_value) = self.refresh_memo(db, id);

        self.eviction.record_use(id);

        zalsas
            .local()
            .report_tracked_read(self.database_key_index(id), &memo.header.revisions);

        memo_value
    }

    #[inline(always)]
    pub(super) fn refresh_memo<'db>(
        &'db self,
        db: &QueryDb<'db, C::DbView>,
        id: Id,
    ) -> (&'db Memo<C>, &'db C::Output<'db>) {
        let zalsa = db.zalsa();
        // Resolve the table once, but reload the pointer after acquiring the claim.
        // Keep retries out of the first probe so a hit can return directly.
        let slot = self.memo_slot(zalsa, id);

        if let Some((memo, value)) = self.fetch_hot(zalsa, id, &slot) {
            return (memo, value);
        }
        // Pass a copy so the compiler can defer spilling the `QueryDb`
        // to the stack until we know the cache missed.
        let memo = self.refresh_memo_cold(db.copy(), id, &slot);
        (
            memo,
            memo.value().expect("a refreshed memo must have a value"),
        )
    }

    #[cold]
    fn refresh_memo_cold<'db>(
        &'db self,
        db: QueryDb<'db, C::DbView>,
        id: Id,
        slot: &MemoSlot<'db>,
    ) -> &'db Memo<C> {
        loop {
            if let Some((memo, kind)) = self.fetch_cold(&db, id, slot) {
                if memo.header.may_be_provisional()
                    && db
                        .zalsas()
                        .local()
                        .with_query_stack(|stack| stack.is_empty())
                {
                    self.wait_for_cycle(&db, memo);
                    continue;
                }
                db.zalsas().local().set_read_kind(kind);
                return memo;
            }

            // A different thread may have finished the query while we waited.
            if let Some((memo, _)) = self.fetch_hot(db.zalsa(), id, slot) {
                return memo;
            }
        }
    }

    /// A query without cycle handling can be in a cycle whose head another thread is iterating. Its
    /// callers can read the provisional value, because they are in the same cycle then. But if the
    /// user called the query directly, wait for the final value.
    #[cold]
    fn wait_for_cycle(&self, db: &QueryDb<'_, C::DbView>, memo: &Memo<C>) {
        for head in memo.header.cycle_heads() {
            let key = head.database_key_index;
            let table = db
                .zalsa()
                .lookup_ingredient(key.ingredient_index())
                .as_function()
                .expect("cycle heads must be function ingredients")
                .sync_table();
            if let ClaimResult::Running(running) =
                table.try_claim(db.zalsas(), key.key_index(), Reentrancy::Deny)
            {
                running.block_on(db.zalsas(), key);
                return;
            }
        }
    }

    #[inline(always)]
    fn fetch_hot<'db>(
        &'db self,
        zalsa: &'db Zalsa,
        id: Id,
        slot: &MemoSlot<'db>,
    ) -> Option<(&'db Memo<C>, &'db C::Output<'db>)> {
        let memo = slot.get::<Memo<C>>()?;
        let value = memo.value()?;

        self.shallow_verify_final_memo(
            zalsa,
            id,
            &memo.header,
            #[cfg(feature = "detailed-trace")]
            true,
        )
        .then_some((memo, value))
    }

    fn fetch_cold<'db>(
        &'db self,
        db: &QueryDb<'db, C::DbView>,
        id: Id,
        slot: &MemoSlot<'db>,
    ) -> Option<(&'db Memo<C>, ReadKind)> {
        let zalsas = db.zalsas();
        let database_key_index = self.database_key_index(id);
        if let Some(memo) = slot.get::<Memo<C>>()
            && memo.header.revisions.is_cyclic()
        {
            memo.header
                .verify_cycle(&db.as_dyn_database(), Caller::Fetch);
        }

        // If waiting for a transferred lock would deadlock, claim the query
        // so we can reuse its memo or run it again.
        let claim_guard = match self.sync_table.try_claim(zalsas, id, Reentrancy::Allow) {
            ClaimResult::Claimed(guard) => guard,
            ClaimResult::Running(blocked_on) => {
                blocked_on.block_on(zalsas, database_key_index);
                return None;
            }
            ClaimResult::Cycle => {
                let can_recover = C::CYCLE_STRATEGY != CycleRecoveryStrategy::Panic;
                if self
                    .sync_table
                    .interrupt_verification(zalsas, id, can_recover)
                {
                    return None;
                }
                return Some((
                    self.fetch_cold_cycle(db, id, database_key_index, slot),
                    ReadKind::PreviousIteration,
                ));
            }
        };

        // Now that we've claimed the item, check again to see if there's a "hot" value.
        let opt_old_memo = slot.get::<Memo<C>>();

        if let Some(old_memo) = opt_old_memo
            && old_memo.value.is_some()
            && old_memo
                .header
                .verify_memo(
                    &db.as_dyn_database(),
                    &claim_guard,
                    #[cfg(feature = "detailed-trace")]
                    true,
                )
                .is_unchanged()
        {
            claim_guard.complete_without_execution();
            return Some((old_memo, ReadKind::CurrentIteration));
        }

        self.execute(db, claim_guard, opt_old_memo)
            .map(|memo| (memo, ReadKind::CurrentIteration))
    }

    #[cold]
    #[inline(never)]
    fn fetch_cold_cycle<'db>(
        &'db self,
        db: &QueryDb<'db, C::DbView>,
        id: Id,
        database_key_index: DatabaseKeyIndex,
        slot: &MemoSlot<'db>,
    ) -> &'db Memo<C> {
        let (zalsa, zalsa_local) = db.zalsas().into_tuple();
        // no provisional value; create/insert/return initial provisional value
        match C::CYCLE_STRATEGY {
            CycleRecoveryStrategy::Panic => {
                let stack = zalsa_local.query_stack_keys();
                panic!(
                    "dependency graph cycle when querying {database_key_index:#?}, \
                set cycle_fn/cycle_initial to fixpoint iterate.\n\
                Query stack:\n{stack:#?}",
                );
            }
            CycleRecoveryStrategy::Fixpoint | CycleRecoveryStrategy::FallbackImmediate => {
                // check if there's a provisional value for this query
                // Note we don't `validate_may_be_provisional` the memo here as we want to reuse an
                // existing provisional memo if it exists
                let last_provisional_memo = slot.get::<Memo<C>>().filter(|memo| {
                    memo.header.verified_at.load() == zalsa.current_revision()
                        && memo.header.may_be_provisional()
                });
                if let Some(memo) = last_provisional_memo {
                    let revisions = &memo.header.revisions;

                    // An existing cycle head can reuse its memo directly. Otherwise, call
                    // `cycle_initial` below so the callback can introduce a cycle marker or
                    // choose to preserve the previous participant value.
                    if revisions.cycle_heads().contains(&database_key_index) {
                        revisions
                            .cycle_heads()
                            .remove_all_except(database_key_index);

                        crate::tracing::debug!(
                            "hit cycle at {database_key_index:#?}, \
                                returning last provisional value: {:#?}",
                            revisions
                        );

                        return memo;
                    }
                }

                crate::tracing::debug!(
                    "hit cycle at {database_key_index:#?}, \
                    inserting and returning fixpoint initial value"
                );

                let iteration = last_provisional_memo
                    .map(|memo| memo.header.revisions.iteration())
                    .unwrap_or_else(|| {
                        IterationStamp::initial(zalsa.runtime().interruption_count())
                    });
                // Record reads on the initial memo so every query using the provisional value
                // can link to that exact execution.
                let active_query = zalsa_local.push_query(database_key_index);
                // This memo replaces the last result, which the query compares its next one with.
                // If the query unwinds, only this memo can still tell when it changed.
                if let Some(replaced) = slot.get_erased() {
                    replaced.header().seed_changed_at(zalsa, &active_query);
                }
                if C::CYCLE_STRATEGY == CycleRecoveryStrategy::Fixpoint
                    && let Some(previous) = last_provisional_memo
                {
                    active_query.report_previous_result_read(&previous.header.revisions);
                }
                let initial_value = C::cycle_initial(
                    db.view(),
                    id,
                    last_provisional_memo.and_then(Memo::value),
                    C::id_to_input(zalsa, id),
                );

                let revisions = complete_initial(active_query, database_key_index, iteration);
                self.insert_memo(
                    zalsa,
                    id,
                    Memo::new(Some(initial_value), zalsa.current_revision(), revisions),
                )
            }
        }
    }
}

fn complete_initial(
    active_query: ActiveQueryGuard<'_>,
    database_key_index: DatabaseKeyIndex,
    iteration: IterationStamp,
) -> QueryRevisions {
    let revisions = active_query
        .pop_cycle(iteration)
        .revisions
        .into_fixpoint_initial(database_key_index, iteration);
    // The initial memo is replaced without transferring ownership of tracked structs.
    assert!(
        revisions.tracked_struct_ids().is_empty(),
        "cycle initializers cannot directly create tracked structs; call another tracked query instead"
    );
    revisions
}
