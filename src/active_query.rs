use crate::cycle::run::{CycleRevisions, ReadKind, Reads};
use std::{fmt, ops};

use hashbrown::{HashTable, hash_table::Entry};

use crate::Revision;
#[cfg(feature = "accumulator")]
use crate::accumulator::{
    Accumulator,
    accumulated_map::{AccumulatedMap, AtomicInputAccumulatedValues, InputAccumulatedValues},
};
use crate::hash::hash;
use crate::key::DatabaseKeyIndex;
use crate::runtime::Stamp;
use crate::sync::atomic::AtomicBool;
use crate::tracked_struct::IdentityMap;
use crate::zalsa_local::{OriginAndExtra, QueryEdge, QueryRevisions, QueryRevisionsExtra};
use crate::{
    Id,
    cycle::{CycleHeads, IterationStamp, empty_cycle_heads},
};
use crate::{durability::Durability, tracked_struct::Identity};

#[derive(Debug)]
pub(crate) struct ActiveQuery {
    /// What query is executing
    pub(crate) database_key_index: DatabaseKeyIndex,

    /// Minimum durability of inputs observed so far.
    durability: Durability,

    /// Maximum revision of all inputs observed. If we observe an
    /// untracked read, this will be set to the most recent revision.
    changed_at: Revision,

    /// Inputs: Set of subqueries that were accessed thus far.
    /// Outputs: Tracks values written by this query. Could be...
    ///
    /// * invocations of `specify`
    /// * accumulators pushed to
    input_outputs: QueryEdgeSet,

    /// What a query needs while it takes part in a cycle. Ordinary queries don't have it.
    cycle: Option<Box<CycleFrame>>,

    /// True if there was an untracked read.
    untracked_read: bool,

    /// Map from tracked struct keys (which include the hash + disambiguator) to their
    /// final id.
    tracked_struct_ids: IdentityMap,

    /// Stores the values accumulated to the given ingredient.
    /// The type of accumulated value is erased but known to the ingredient.
    #[cfg(feature = "accumulator")]
    accumulated: AccumulatedMap,

    /// [`InputAccumulatedValues::Empty`] if any input read during the query's execution
    /// has any accumulated values.
    #[cfg(feature = "accumulator")]
    accumulated_inputs: InputAccumulatedValues,

    /// Provisional cycle results that this query depends on.
    cycle_heads: CycleHeads,
}

#[derive(Debug, Default)]
struct CycleFrame {
    /// Reads of provisional values, with their position in `input_outputs`.
    reads: Reads,
    /// See [`CycleRevisions::sees_provisional_structs`].
    sees_provisional_structs: bool,
    outputs: CycleOutputs,
}

/// How IDs from earlier cycle executions were seeded into this frame.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
enum CycleOutputs {
    #[default]
    None,
    /// Matching identities can reuse their IDs with updated fields.
    Reusable,
    /// Earlier rounds own these IDs. New structs get later disambiguators.
    Reserved,
}

impl ActiveQuery {
    pub(super) fn insert_cycle_head(&mut self, head: DatabaseKeyIndex, iteration: IterationStamp) {
        self.cycle_heads.insert(head, iteration);
    }

    pub(super) fn seed_tracked_struct_ids(&mut self, ids: &[(Identity, Id)], from_cycle: bool) {
        if from_cycle {
            self.cycle_mut().outputs = CycleOutputs::Reusable;
        }
        self.tracked_struct_ids.seed(ids);
    }

    pub(super) fn seed_iteration(
        &mut self,
        durability: Durability,
        changed_at: Revision,
        edges: crate::zalsa_local::QueryEdges<'_>,
        untracked_read: bool,
        active_tracked_ids: &[(Identity, Id)],
    ) {
        assert!(self.input_outputs.is_empty());

        // Copy over outputs for `diff_outputs`. Inputs are recorded when the previous
        // result is read, as a link to the run that produced it.
        self.input_outputs.extend(edges.iter_outputs());
        self.durability = self.durability.min(durability);
        self.changed_at = self.changed_at.max(changed_at);
        self.untracked_read |= untracked_read;

        // Mark all tracked structs from the previous iteration as active and reserve
        // their identities so that newly created structs receive later disambiguators.
        self.tracked_struct_ids.mark_all_active(active_tracked_ids);
        if !active_tracked_ids.is_empty() {
            self.cycle_mut().outputs = CycleOutputs::Reserved;
        }
    }

    #[cold]
    fn cycle_mut(&mut self) -> &mut CycleFrame {
        self.cycle.get_or_insert_default()
    }

    #[inline]
    pub(crate) fn tracked_output_stamp(&mut self, now: Revision) -> Stamp {
        let stamp = self.stamp();
        if self.cycle.is_none() && self.cycle_heads.is_empty() {
            return stamp;
        }
        self.provisional_output_stamp(stamp, now)
    }

    #[cold]
    fn provisional_output_stamp(&mut self, mut stamp: Stamp, now: Revision) -> Stamp {
        let has_heads = !self.cycle_heads.is_empty();
        let cycle = self.cycle_mut();
        if cycle.outputs == CycleOutputs::Reserved || has_heads {
            // A new solve may supply different provisional values or take
            // fewer rounds. With reserved identities, even an output created
            // before the back edge can be unique to this round. Replaying its
            // accessor could lock a slot its creator needs to update or discard.
            cycle.sees_provisional_structs = true;
            // The seed can omit reads that lower durability in later rounds.
            stamp.durability = Durability::MIN;
            stamp.changed_at = now;
        } else if cycle.outputs == CycleOutputs::Reusable {
            // A previous round can have stored a different field value for
            // this identity even when the new inputs were all backdated.
            // update_fields stamps only the fields that actually change.
            stamp.changed_at = now;
        }
        stamp
    }

    pub(super) fn take_cycle_heads(&mut self) -> CycleHeads {
        std::mem::take(&mut self.cycle_heads)
    }

    pub(crate) fn cycle_heads(&self) -> &CycleHeads {
        &self.cycle_heads
    }

    #[cold]
    pub(super) fn add_cycle_read(
        &mut self,
        input: DatabaseKeyIndex,
        revisions: &QueryRevisions,
        kind: ReadKind,
    ) {
        // Another thread can have finished the cycle in the meantime.
        let cycle_heads = if revisions.may_be_provisional() {
            revisions.cycle_heads()
        } else {
            empty_cycle_heads()
        };
        self.add_read(input, revisions, cycle_heads, kind);
    }

    pub(super) fn add_read(
        &mut self,
        input: DatabaseKeyIndex,
        revisions: &QueryRevisions,
        cycle_heads: &CycleHeads,
        kind: ReadKind,
    ) {
        let durability = revisions.durability;
        self.durability = self.durability.min(durability);
        self.changed_at = self.changed_at.max(revisions.changed_at);

        #[cfg(feature = "accumulator")]
        let accumulated_inputs = revisions.accumulated_including_inputs();

        #[cfg(feature = "persistence")]
        let record_input = true;
        #[cfg(not(feature = "persistence"))]
        let record_input = durability != Durability::NEVER_CHANGE;
        #[cfg(feature = "accumulator")]
        let record_input = record_input || accumulated_inputs.is_any();

        if !cycle_heads.is_empty() {
            self.add_run_read(revisions, kind);
        } else if record_input {
            self.input_outputs.insert(QueryEdge::input(input));
        }

        self.cycle_heads.extend(cycle_heads);
        #[cfg(feature = "accumulator")]
        {
            self.accumulated_inputs |= accumulated_inputs;
        }
    }

    #[inline]
    pub(super) fn add_read_simple(
        &mut self,
        input: DatabaseKeyIndex,
        durability: Durability,
        revision: Revision,
    ) {
        self.add_changed_at(revision);

        if cfg!(feature = "persistence") || durability != Durability::NEVER_CHANGE {
            self.durability = self.durability.min(durability);
            self.input_outputs.insert(QueryEdge::input(input));
        }
    }

    #[inline]
    pub(super) fn add_changed_at(&mut self, revision: Revision) {
        self.changed_at = self.changed_at.max(revision);
    }

    pub(super) fn add_untracked_read(&mut self, changed_at: Revision) {
        self.untracked_read = true;
        self.durability = Durability::MIN;
        self.changed_at = changed_at;
    }

    pub(super) fn add_previous_result_read(&mut self, previous: &QueryRevisions) {
        self.add_run_read(previous, ReadKind::Feedback);
        self.durability = self.durability.min(previous.durability);
        self.changed_at = self.changed_at.max(previous.changed_at);
        self.untracked_read |= previous.is_derived_untracked();
    }

    fn add_run_read(&mut self, revisions: &QueryRevisions, kind: ReadKind) {
        if let Some(run) = revisions.cycle() {
            let before = self.input_outputs.len();
            let cycle = self.cycle_mut();
            cycle.sees_provisional_structs |= run.sees_provisional_structs;
            cycle.reads.push(before, run.share(), kind);
            self.untracked_read |= run.untracked();
        } else {
            // A provisional specified value carries the inputs of its
            // assigning query, which is still active. It has no completed
            // run to link here, so require fresh execution after an edit.
            self.untracked_read = true;
        }
    }

    #[cfg(feature = "accumulator")]
    pub(super) fn accumulate(&mut self, index: crate::IngredientIndex, value: impl Accumulator) {
        self.accumulated.accumulate(index, value);
    }

    /// Adds a key to our list of outputs, returning whether it was newly inserted.
    pub(super) fn add_output(&mut self, key: DatabaseKeyIndex) -> bool {
        self.input_outputs.insert(QueryEdge::output(key))
    }

    pub(super) fn stamp(&self) -> Stamp {
        Stamp {
            durability: self.durability,
            changed_at: self.changed_at,
        }
    }

    pub(crate) fn tracked_struct_ids(&self) -> &IdentityMap {
        &self.tracked_struct_ids
    }

    pub(crate) fn tracked_struct_ids_mut(&mut self) -> &mut IdentityMap {
        &mut self.tracked_struct_ids
    }
}

impl ActiveQuery {
    fn new(database_key_index: DatabaseKeyIndex) -> Self {
        ActiveQuery {
            database_key_index,
            durability: Durability::MAX,
            changed_at: Revision::start(),
            input_outputs: QueryEdgeSet::default(),
            cycle: None,
            untracked_read: false,
            tracked_struct_ids: Default::default(),
            cycle_heads: Default::default(),
            #[cfg(feature = "accumulator")]
            accumulated: Default::default(),
            #[cfg(feature = "accumulator")]
            accumulated_inputs: Default::default(),
        }
    }

    /// Build the completed query, leaving the frame and its edge set ready for reuse.
    #[inline(always)]
    pub(super) fn complete(
        &mut self,
        iteration: IterationStamp,
        cycle_query: bool,
    ) -> CompletedQuery {
        let &mut Self {
            database_key_index: _,
            durability,
            changed_at,
            ref mut input_outputs,
            ref mut cycle,
            untracked_read,
            ref mut tracked_struct_ids,
            ref mut cycle_heads,
            #[cfg(feature = "accumulator")]
            ref mut accumulated,
            #[cfg(feature = "accumulator")]
            accumulated_inputs,
        } = self;

        #[cfg(feature = "accumulator")]
        let accumulated_inputs = AtomicInputAccumulatedValues::new(accumulated_inputs);
        let verified_final = cycle_heads.is_empty();
        let (active_tracked_structs, stale_tracked_structs) = tracked_struct_ids.drain();

        let cycle = cycle.take();

        let extra = QueryRevisionsExtra::new(
            #[cfg(feature = "accumulator")]
            accumulated,
            active_tracked_structs,
            cycle_heads,
            iteration,
        );
        let origin_and_extra = if cycle_query || !verified_final || cycle.is_some() {
            complete_in_cycle(
                self.database_key_index,
                cycle,
                input_outputs,
                untracked_read,
                durability,
                extra,
                cycle_query,
                verified_final,
            )
        } else {
            OriginAndExtra::new(input_outputs.drain(), untracked_read, extra)
        };
        CompletedQuery {
            revisions: QueryRevisions {
                changed_at,
                durability,
                origin_and_extra,
                #[cfg(feature = "accumulator")]
                accumulated_inputs,
                verified_final: AtomicBool::new(verified_final),
            },
            stale_tracked_structs,
        }
    }

    pub(crate) fn clear(&mut self, #[cfg(feature = "accumulator")] discarded: &mut AccumulatedMap) {
        let Self {
            database_key_index: _,
            durability: _,
            changed_at: _,
            input_outputs,
            cycle,
            untracked_read: _,
            tracked_struct_ids,
            cycle_heads,
            #[cfg(feature = "accumulator")]
            accumulated,
            #[cfg(feature = "accumulator")]
                accumulated_inputs: _,
        } = self;
        input_outputs.clear();
        *cycle = None;
        tracked_struct_ids.clear();
        *cycle_heads = Default::default();
        #[cfg(feature = "accumulator")]
        std::mem::swap(accumulated, discarded);
    }

    fn reset_for(&mut self, new_database_key_index: DatabaseKeyIndex) {
        let Self {
            database_key_index,
            durability,
            changed_at,
            input_outputs,
            cycle,
            untracked_read,
            tracked_struct_ids,
            cycle_heads,
            #[cfg(feature = "accumulator")]
            accumulated,
            #[cfg(feature = "accumulator")]
            accumulated_inputs,
        } = self;
        *database_key_index = new_database_key_index;
        *durability = Durability::MAX;
        *changed_at = Revision::start();
        *untracked_read = false;
        *cycle = None;
        debug_assert!(
            input_outputs.is_empty(),
            "`ActiveQuery::clear` or `ActiveQuery::into_revisions` should've been called"
        );
        debug_assert!(
            tracked_struct_ids.is_empty(),
            "`ActiveQuery::clear` or `ActiveQuery::into_revisions` should've been called"
        );
        debug_assert!(
            cycle_heads.is_empty(),
            "`ActiveQuery::clear` or `ActiveQuery::into_revisions` should've been called"
        );
        #[cfg(feature = "accumulator")]
        {
            *accumulated_inputs = Default::default();
            debug_assert!(
                accumulated.is_empty(),
                "`ActiveQuery::clear` or `ActiveQuery::into_revisions` should've been called"
            );
        }
    }
}

/// Ordered, deduplicated edges for one reusable query frame.
///
/// Many queries record only a few distinct edges. Scan those directly to
/// avoid hashing on every read. For larger queries, index the same vector
/// without caching a hash alongside each edge. This keeps the edges compact
/// when copying them into the memo in first-occurrence order.
#[derive(Debug, Default)]
struct QueryEdgeSet {
    edges: Vec<QueryEdge>,
    /// Empty up to `LINEAR_LIMIT`. Above it, contains every position in `edges`.
    index: HashTable<usize>,
}

impl QueryEdgeSet {
    const LINEAR_LIMIT: usize = 8;

    fn len(&self) -> usize {
        self.edges.len()
    }

    fn is_empty(&self) -> bool {
        self.edges.is_empty()
    }

    fn insert(&mut self, edge: QueryEdge) -> bool {
        if self.edges.len() <= Self::LINEAR_LIMIT {
            if self.edges.contains(&edge) {
                return false;
            }
            self.edges.push(edge);
            if self.edges.len() > Self::LINEAR_LIMIT {
                self.build_index();
            }
            return true;
        }

        let Self { edges, index } = self;
        match index.entry(hash(&edge), |&i| edges[i] == edge, |&i| hash(&edges[i])) {
            Entry::Occupied(_) => false,
            Entry::Vacant(entry) => {
                let i = edges.len();
                edges.push(edge);
                entry.insert(i);
                true
            }
        }
    }

    fn build_index(&mut self) {
        debug_assert!(self.index.is_empty());
        let hash_at = |&i: &usize| hash(&self.edges[i]);
        self.index.reserve(self.edges.len(), hash_at);
        for (i, edge) in self.edges.iter().enumerate() {
            self.index.insert_unique(hash(edge), i, hash_at);
        }
    }

    fn drain(&mut self) -> std::vec::Drain<'_, QueryEdge> {
        // Only the hash table costs O(capacity) to clear. Keep the vector for reuse.
        if should_discard_table(self.edges.len(), self.index.capacity()) {
            self.index = HashTable::new();
        } else {
            self.index.clear();
        }
        self.edges.drain(..)
    }

    fn clear(&mut self) {
        drop(self.drain());
    }
}

impl Extend<QueryEdge> for QueryEdgeSet {
    fn extend<T: IntoIterator<Item = QueryEdge>>(&mut self, edges: T) {
        let edges = edges.into_iter();
        let (lower, _) = edges.size_hint();
        if lower != 0 {
            // Like IndexSet, allow for overlap with edges already in the set.
            let additional = if self.is_empty() {
                lower
            } else {
                lower.div_ceil(2)
            };
            self.edges.reserve(additional);
            // The hint counts duplicates too, so only reserve an existing index.
            if !self.index.is_empty() {
                self.index.reserve(additional, |&i| hash(&self.edges[i]));
            }
        }

        for edge in edges {
            self.insert(edge);
        }
    }
}

#[derive(Default)]
pub(crate) struct QueryStack {
    stack: Vec<ActiveQuery>,
    len: usize,
}

impl std::fmt::Debug for QueryStack {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        if f.alternate() {
            f.debug_list()
                .entries(self.stack.iter().map(|q| q.database_key_index))
                .finish()
        } else {
            f.debug_struct("QueryStack")
                .field("stack", &self.stack)
                .field("len", &self.len)
                .finish()
        }
    }
}

impl ops::Deref for QueryStack {
    type Target = [ActiveQuery];

    #[inline(always)]
    fn deref(&self) -> &Self::Target {
        &self.stack[..self.len]
    }
}

impl QueryStack {
    #[inline]
    fn last_index(&self) -> usize {
        debug_assert!(self.len <= self.stack.len());
        // When len is zero, the index wraps to usize::MAX and the lookup
        // returns None even if the stack retains frames from earlier queries.
        self.len.wrapping_sub(1)
    }

    #[inline]
    pub(crate) fn last(&self) -> Option<&ActiveQuery> {
        self.stack.get(self.last_index())
    }

    #[inline]
    pub(crate) fn last_mut(&mut self) -> Option<&mut ActiveQuery> {
        let index = self.last_index();
        self.stack.get_mut(index)
    }

    pub(crate) fn push_new_query(&mut self, database_key_index: DatabaseKeyIndex) {
        if self.len < self.stack.len() {
            self.stack[self.len].reset_for(database_key_index);
        } else {
            self.grow(database_key_index);
        }
        self.len += 1;
    }

    // Only a new maximum query depth needs a fresh frame. Keep its initialization
    // out of the code generated for each tracked function.
    #[cold]
    fn grow(&mut self, database_key_index: DatabaseKeyIndex) {
        self.stack.push(ActiveQuery::new(database_key_index));
    }

    #[cfg(debug_assertions)]
    pub(crate) fn len(&self) -> usize {
        self.len
    }

    pub(crate) fn pop_active_query(
        &mut self,
        key: DatabaseKeyIndex,
        #[cfg(debug_assertions)] push_len: usize,
    ) -> &mut ActiveQuery {
        #[cfg(debug_assertions)]
        assert_eq!(push_len, self.len(), "unbalanced push/pop");
        debug_assert_ne!(self.len, 0, "too many pops");
        self.len -= 1;
        let active_query = &mut self.stack[self.len];
        debug_assert_eq!(active_query.database_key_index, key, "unbalanced push/pop");
        active_query
    }
}

#[cold]
#[expect(clippy::too_many_arguments)]
fn complete_in_cycle(
    key: DatabaseKeyIndex,
    cycle: Option<Box<CycleFrame>>,
    input_outputs: &mut QueryEdgeSet,
    untracked_read: bool,
    durability: Durability,
    extra: QueryRevisionsExtra,
    cycle_query: bool,
    verified_final: bool,
) -> OriginAndExtra {
    let CycleFrame {
        reads,
        sees_provisional_structs,
        ..
    } = cycle.map_or_else(CycleFrame::default, |cycle| *cycle);
    if !cycle_query && verified_final && reads.is_empty() && !sees_provisional_structs {
        return OriginAndExtra::new(input_outputs.drain(), untracked_read, extra);
    }
    let direct = OriginAndExtra::new(input_outputs.drain(), untracked_read, Default::default());
    let run = CycleRevisions::new(
        key,
        direct,
        reads,
        durability,
        sees_provisional_structs,
        // Keep extra storage even when completion has taken the heads out.
        // They can be restored in place after the cycle callback returns.
        extra
            .0
            .unwrap_or_else(crate::zalsa_local::QueryRevisionsExtraInner::empty),
    );
    OriginAndExtra::in_cycle(run)
}

fn should_discard_table(len: usize, capacity: usize) -> bool {
    // Clearing a nonempty hash table resets its control bytes in O(capacity). One large
    // query can leave thousands of small queries paying for the same oversized table.
    // The 16K floor avoids reallocating ordinary sets as query sizes fluctuate.
    const MIN_DISCARD_CAPACITY: usize = 16_384;

    // Consecutive cycle participants often have similarly large dependency sets.
    // Keep the allocation until a query uses less than half of it, allowing for
    // the spare capacity left when the table doubles in size.
    capacity >= MIN_DISCARD_CAPACITY && len < capacity.div_ceil(2)
}

/// The state of a completed query.
pub(crate) struct CompletedQuery {
    /// Inputs and outputs accumulated during query execution.
    pub(crate) revisions: QueryRevisions,

    /// The keys of any tracked structs that were created in a previous execution of the
    /// query but not the current one, and should be marked as stale.
    pub(crate) stale_tracked_structs: Vec<(Identity, Id)>,
}

struct CapturedQuery {
    database_key_index: DatabaseKeyIndex,
    durability: Durability,
    changed_at: Revision,
    cycle_heads: CycleHeads,
}

impl fmt::Debug for CapturedQuery {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let mut debug_struct = f.debug_struct("CapturedQuery");
        debug_struct
            .field("database_key_index", &self.database_key_index)
            .field("durability", &self.durability)
            .field("changed_at", &self.changed_at);
        if !self.cycle_heads.is_empty() {
            debug_struct.field("cycle_heads", &self.cycle_heads);
        }
        debug_struct.finish()
    }
}

pub struct Backtrace(Box<[CapturedQuery]>);

impl Backtrace {
    pub fn capture() -> Option<Self> {
        crate::with_attached_database(|db| {
            db.zalsa_local().try_with_query_stack(|stack| {
                Backtrace(
                    stack
                        .iter()
                        .rev()
                        .map(|query| CapturedQuery {
                            database_key_index: query.database_key_index,
                            durability: query.durability,
                            changed_at: query.changed_at,
                            cycle_heads: query.cycle_heads.clone(),
                        })
                        .collect(),
                )
            })
        })?
    }
}

impl fmt::Debug for Backtrace {
    fn fmt(&self, fmt: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(fmt, "Backtrace ")?;

        let mut dbg = fmt.debug_list();

        for frame in &self.0 {
            dbg.entry(&frame);
        }

        dbg.finish()
    }
}

impl fmt::Display for Backtrace {
    fn fmt(&self, fmt: &mut fmt::Formatter<'_>) -> fmt::Result {
        writeln!(fmt, "query stacktrace:")?;
        let full = fmt.alternate();
        let indent = "             ";
        for (
            idx,
            &CapturedQuery {
                database_key_index,
                durability,
                changed_at,
                ref cycle_heads,
            },
        ) in self.0.iter().enumerate()
        {
            write!(fmt, "{idx:>4}: {database_key_index:?}")?;
            if full {
                write!(fmt, " -> ({changed_at:?}, {durability:#?}")?;
                write!(fmt, ")")?;
            }
            writeln!(fmt)?;
            crate::attach::with_attached_database(|db| {
                let ingredient = db
                    .zalsa()
                    .lookup_ingredient(database_key_index.ingredient_index());
                let loc = ingredient.location();
                writeln!(fmt, "{indent}at {}:{}", loc.file, loc.line)?;
                if !cycle_heads.is_empty() {
                    write!(fmt, "{indent}cycle heads: ")?;
                    for (idx, head) in cycle_heads.iter().enumerate() {
                        if idx != 0 {
                            write!(fmt, ", ")?;
                        }
                        write!(
                            fmt,
                            "{:?} -> iteration = {}",
                            head.database_key_index,
                            head.iteration.load().iteration()
                        )?;
                    }
                    writeln!(fmt)?;
                }
                Ok::<(), std::fmt::Error>(())
            })
            .transpose()?;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::{QueryEdgeSet, should_discard_table};
    use crate::zalsa_local::QueryEdge;
    use crate::{DatabaseKeyIndex, Id, IngredientIndex};

    #[test]
    fn edge_order_and_uniqueness_survive_indexing_and_reuse() {
        let key = |id| DatabaseKeyIndex::new(IngredientIndex::new(0), id);
        let first = Id::from_bits(1);
        let mut edges: Vec<_> = (1..=64)
            .map(|i| QueryEdge::input(key(Id::from_bits(i))))
            .collect();
        edges.insert(QueryEdgeSet::LINEAR_LIMIT, QueryEdge::output(key(first)));
        // Generations compare differently but have the same hash.
        edges.push(QueryEdge::input(key(first.with_generation(1))));

        let mut set = QueryEdgeSet::default();
        for (i, &edge) in edges.iter().enumerate() {
            assert!(set.insert(edge));
            assert!(!set.insert(edge));
            assert!(!set.insert(edges[0]));
            assert_eq!(set.index.is_empty(), i < QueryEdgeSet::LINEAR_LIMIT);
        }
        assert_eq!(set.edges, edges);

        let mut drain = set.drain();
        assert_eq!(drain.next(), Some(edges[0]));
        assert_eq!(drain.len(), edges.len() - 1);
        drop(drain);
        assert!(set.is_empty());

        edges.reverse();
        set.extend(edges.iter().copied());
        set.extend(edges.iter().copied());
        assert!(set.drain().eq(edges));
    }

    #[test]
    fn a_small_query_after_a_large_one_discards_only_the_index() {
        const LARGE_QUERY_LEN: usize = 16_384;

        // Start with the buffers a large query leaves after draining. Inserting
        // all 16K edges just to grow the index takes several minutes under Miri.
        let mut set = QueryEdgeSet {
            edges: Vec::with_capacity(LARGE_QUERY_LEN),
            index: hashbrown::HashTable::with_capacity(LARGE_QUERY_LEN),
        };
        assert!(!should_discard_table(LARGE_QUERY_LEN, set.index.capacity()));
        let capacity = set.edges.capacity();

        let key = DatabaseKeyIndex::new(IngredientIndex::new(0), Id::from_index(0));
        set.insert(QueryEdge::input(key));
        set.clear();
        assert_eq!(set.index.capacity(), 0);
        assert_eq!(set.edges.capacity(), capacity);
    }
}
