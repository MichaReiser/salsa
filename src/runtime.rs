use crossbeam_utils::CachePadded;

use self::dependency_graph::DependencyGraph;
use crate::durability::Durability;
use crate::function::{Claimant, SyncGuard, SyncOwner};
use crate::key::DatabaseKeyIndex;
use crate::sync::atomic::{AtomicBool, AtomicU16, Ordering};
use crate::sync::{Mutex, current_thread_id};
use crate::table::Table;
use crate::zalsa::Zalsas;
use crate::zalsa_local::ZalsaLocal;
use crate::{Cancelled, Event, EventKind, Revision};

mod dependency_graph;

#[cfg_attr(feature = "persistence", derive(serde::Serialize, serde::Deserialize))]
pub struct Runtime {
    /// Set to true when the current revision has been cancelled.
    /// This is done when we an input is being changed. The flag
    /// is set back to false once the input has been changed.
    #[cfg_attr(feature = "persistence", serde(skip))]
    revision_cancelled: AtomicBool,

    /// How often a panic or cancellation interrupted iterating a cycle in this revision, see
    /// [`IterationStamp`](crate::cycle::IterationStamp).
    #[cfg_attr(feature = "persistence", serde(skip))]
    interruption_count: AtomicU16,

    /// Stores the "last change" revision for values of each duration.
    /// This vector is always of length at least 1 (for Durability 0)
    /// but its total length depends on the number of durations. The
    /// element at index 0 is special as it represents the "current
    /// revision".  In general, we have the invariant that revisions
    /// in here are *declining* -- that is, `revisions[i] >=
    /// revisions[i + 1]`, for all `i`. This is because when you
    /// modify a value with durability D, that implies that values
    /// with durability less than D may have changed too.
    revisions: [Revision; Durability::LEN],

    /// Tracks which query each blocked thread needs and who owns its lock.
    ///
    /// Keep the mutex off the cache line that stores the current revision.
    /// Otherwise, locking the graph invalidates a line that every worker
    /// reads when fetching a memo.
    #[cfg_attr(feature = "persistence", serde(skip))]
    dependency_graph: CachePadded<Mutex<DependencyGraph>>,

    /// Data for instances
    #[cfg_attr(feature = "persistence", serde(skip))]
    table: Table,
}

#[derive(Copy, Clone, Debug)]
pub(super) enum WaitResult {
    Completed,
    Panicked,
    Cancelled,
    /// The thread has to stop verifying a cycle, see [`InterruptResult`].
    Interrupted,
}

/// See [`SyncTable::interrupt_verification`](crate::function::SyncTable::interrupt_verification).
pub(crate) enum InterruptResult {
    RealCycle,
    /// This thread has to stop its innermost verification.
    ThisThread,
    /// Another thread stops its innermost verification and doesn't wait for this thread anymore.
    OtherThread,
}

/// Whether a thread can wait for an occupied sync table entry.
pub(crate) enum BlockResult<'me> {
    /// Keep the graph locked until the caller registers the wait.
    Wait(WaitFor<'me>),

    /// We own the lock or its owner depends on us.
    Cycle,

    /// The owner already released the transferred lock.
    Released,
}

pub(crate) struct WaitFor<'me> {
    /// Keeps the dependency graph locked so the wait chain can't change
    /// before we register the wait.
    dg: crate::sync::MutexGuard<'me, DependencyGraph>,
    /// The thread holding the claim. If no thread holds the claim,
    /// this is the thread that owns the transferred lock.
    owner: Claimant,
}

/// Holds both locks from the cycle check until we register the wait.
pub(crate) struct Running<'me> {
    pub(crate) wait: WaitFor<'me>,
    pub(crate) query_mutex_guard: SyncGuard<'me>,
}

impl Running<'_> {
    /// Wait for the query passed to `try_claim`. The caller already has its
    /// key, so we can keep both guards inline without storing a second copy.
    /// Retry the read after a normal wakeup or local cancellation. A lock
    /// transfer can wake us before the query finishes.
    ///
    /// # Panics
    ///
    /// Propagates a panic reported by the thread releasing the lock.
    pub(crate) fn block_on(self, zalsas: Zalsas<'_>, database_key: DatabaseKeyIndex) {
        if !self.try_block_on(zalsas, database_key) {
            zalsas.local().unwind_verification();
        }
    }

    /// Like [`Self::block_on`], but returns `false` instead of unwinding if this thread has to stop
    /// its innermost verification.
    pub(crate) fn try_block_on(self, zalsas: Zalsas<'_>, database_key: DatabaseKeyIndex) -> bool {
        let me = Claimant::current(zalsas.local());
        let WaitFor { dg, owner } = self.wait;
        let (thread_id, other_id) = (me.thread, owner.thread);

        zalsas.zalsa().event(&|| {
            Event::new(EventKind::WillBlockOn {
                other_thread_id: other_id,
                database_key,
            })
        });

        crate::tracing::debug!(
            "block_on: thread {thread_id:?} is blocking on {database_key:?} in thread {other_id:?}",
        );

        let result = DependencyGraph::block_on(
            dg,
            me,
            database_key,
            owner,
            self.query_mutex_guard,
            zalsas.local(),
        );

        match result {
            WaitResult::Panicked => {
                // If the other thread panicked, then we consider this thread
                // cancelled. The assumption is that the panic will be detected
                // by the other thread and responded to appropriately.
                Cancelled::PropagatedPanic.throw()
            }
            WaitResult::Interrupted => false,
            WaitResult::Cancelled | WaitResult::Completed => true,
        }
    }
}

#[derive(Copy, Clone, Debug)]
pub struct Stamp {
    pub durability: Durability,
    pub changed_at: Revision,
}

pub fn stamp(revision: Revision, durability: Durability) -> Stamp {
    Stamp {
        durability,
        changed_at: revision,
    }
}

impl Default for Runtime {
    fn default() -> Self {
        Runtime {
            revisions: [Revision::start(); Durability::LEN],
            revision_cancelled: Default::default(),
            interruption_count: Default::default(),
            dependency_graph: Default::default(),
            table: Default::default(),
        }
    }
}

impl std::fmt::Debug for Runtime {
    fn fmt(&self, fmt: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        fmt.debug_struct("Runtime")
            .field("revisions", &self.revisions)
            .field("revision_cancelled", &self.revision_cancelled)
            .field("dependency_graph", &self.dependency_graph)
            .finish()
    }
}

impl Runtime {
    #[inline]
    pub(crate) fn current_revision(&self) -> Revision {
        self.revisions[0]
    }

    /// Reports that an input with durability `durability` changed.
    /// This will update the 'last changed at' values for every durability
    /// less than or equal to `durability` to the current revision.
    ///
    /// # Panics
    ///
    /// Panics if `durability` is [`Durability::NEVER_CHANGE`].
    pub(crate) fn report_tracked_write(&mut self, durability: Durability) {
        assert_ne!(
            durability,
            Durability::NEVER_CHANGE,
            "never-changing inputs cannot be mutated"
        );
        let new_revision = self.current_revision();
        self.revisions[1..=durability.index()].fill(new_revision);
    }

    /// The revision in which values with durability `d` may have last
    /// changed.  For D0, this is just the current revision. But for
    /// higher levels of durability, this value may lag behind the
    /// current revision. If we encounter a value of durability Di,
    /// then, we can check this function to get a "bound" on when the
    /// value may have changed, which allows us to skip walking its
    /// dependencies.
    #[inline]
    pub(crate) fn last_changed_revision(&self, d: Durability) -> Revision {
        match self.revisions.get(d.index()) {
            Some(&revision) => revision,
            None => never_changed_revision(),
        }
    }

    #[inline]
    pub(crate) fn load_cancellation_flag(&self) -> bool {
        self.revision_cancelled.load(Ordering::Acquire)
    }

    pub(crate) fn interruption_count(&self) -> u16 {
        self.interruption_count.load(Ordering::Acquire)
    }

    pub(crate) fn record_interruption(&self) {
        // Once the count stops, a cycle can start with provisional results of an interrupted one. It
        // still only converges if the last iteration computed the values that it used.
        if self.interruption_count() < u16::MAX / 2 {
            self.interruption_count.fetch_add(1, Ordering::AcqRel);
        }
    }

    pub(crate) fn set_cancellation_flag(&self) {
        crate::tracing::trace!("set_cancellation_flag");
        self.revision_cancelled.store(true, Ordering::Release);
    }

    pub(crate) fn reset_cancellation_flag(&self) {
        self.revision_cancelled.store(false, Ordering::Release);
    }

    /// Returns the [`Table`] used to store the value of salsa structs
    #[inline]
    pub(crate) fn table(&self) -> &Table {
        &self.table
    }

    pub(crate) fn table_mut(&mut self) -> &mut Table {
        &mut self.table
    }

    /// Increments the "current revision" counter and clears
    /// the cancellation flag.
    ///
    /// This should only be done by the storage when the state is "quiescent".
    pub(crate) fn new_revision(&mut self) -> Revision {
        let r_old = self.current_revision();
        let r_new = r_old.next();
        self.revisions[0] = r_new;
        *self.interruption_count.get_mut() = 0;
        crate::tracing::info!("new_revision: {r_old:?} -> {r_new:?}");
        r_new
    }

    /// Return a handle for waiting on `query`, or explain why we can't wait.
    /// The caller holds the sync shard. The handle keeps the graph locked
    /// so the owner can't change before we register the wait.
    pub(crate) fn prepare_to_block(
        &self,
        query: DatabaseKeyIndex,
        owner: SyncOwner,
    ) -> BlockResult<'_> {
        let thread_id = current_thread_id();
        if matches!(owner, SyncOwner::Thread(owner) if owner.thread == thread_id) {
            return BlockResult::Cycle;
        }

        let dg = self.dependency_graph.lock();
        let owner = match owner {
            SyncOwner::Thread(owner) => owner,
            SyncOwner::Transferred => {
                let Some(owner) = dg.owner(query) else {
                    return BlockResult::Released;
                };
                owner
            }
        };
        if dg.depends_on(owner.thread, thread_id) {
            return BlockResult::Cycle;
        }

        BlockResult::Wait(WaitFor { dg, owner })
    }

    #[cold]
    pub(crate) fn interrupt_verification(
        &self,
        query: DatabaseKeyIndex,
        owner: SyncOwner,
        me: Claimant,
        can_recover: bool,
    ) -> InterruptResult {
        let mut dg = self.dependency_graph.lock();
        let owner = match owner {
            SyncOwner::Thread(owner) => owner,
            SyncOwner::Transferred => match dg.owner(query) {
                Some(owner) => owner,
                None => return InterruptResult::OtherThread,
            },
        };
        dg.interrupt_verification(owner, me, can_recover)
    }

    /// Release a query and its transferred locks in one graph critical section.
    #[cold]
    pub(super) fn release_query(&self, query: DatabaseKeyIndex, result: WaitResult) {
        self.dependency_graph.lock().release(query, result);
    }

    #[cold]
    pub(super) fn detach_for_execution(&self, query: DatabaseKeyIndex, local: &ZalsaLocal) {
        self.dependency_graph
            .lock()
            .detach_for_execution(query, Claimant::current(local));
    }

    /// Transfers ownership of the lock for `query` to `new_owner_key`.
    ///
    /// The transfer may block waiting for `new_owner_key` on another thread.
    /// If it blocks, returns `Some` containing the [`WaitResult`]; otherwise, returns `None`.
    /// After waiting, previously computed memos may need to be refetched.
    ///
    /// Keep the sync shard for `query` locked until the transfer is registered.
    /// The new owner must be on this thread or depend on it. Otherwise it could
    /// finish before the transfer, leaving `query` locked forever.
    pub(super) fn transfer_lock(
        &self,
        query: DatabaseKeyIndex,
        new_owner_key: DatabaseKeyIndex,
        new_owner_id: SyncOwner,
        guard: SyncGuard,
        local: &ZalsaLocal,
    ) -> Option<WaitResult> {
        let dg = self.dependency_graph.lock();
        DependencyGraph::transfer_lock(
            dg,
            query,
            Claimant::current(local),
            new_owner_key,
            new_owner_id,
            guard,
            local,
        )
    }

    #[cfg(feature = "persistence")]
    pub(crate) fn deserialize_from(&mut self, other: &mut Runtime) {
        // The only field that is serialized is `revisions`.
        self.revisions = other.revisions;
    }
}

#[cold]
#[inline(never)]
fn never_changed_revision() -> Revision {
    Revision::start()
}
