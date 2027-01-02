# Cycles

## Cross-thread blocking

When thread `T1` requests a query `Q` that thread `T2` is executing,
`T1` calls `Runtime::prepare_to_block`. If `T2` is already waiting for `T1`,
directly or indirectly, waiting for `T2` would create a cycle. In that case,
the method returns `BlockResult::Cycle`. Otherwise, it returns
`BlockResult::Wait` and `T1` calls `Running::block_on` to wait for `Q`.

When `T1` wakes up, it retries the read. Usually it can now read the
cached value of `Q`. It can also wake up before `Q` completes if a lock
transfer would create a cycle.

## Cycle detection

When a thread `T1` attempts to execute a query `Q`, it will try to load the value for `Q` from the memoization tables. If it finds that `Q` is currently being computed, this indicates a potential cycle. `T1` will then try to block on the query `Q`:

* If `Q` is also being computed by `T1`, then there is a cycle.
* Otherwise, if `Q` is being computed by some other thread `T2`, we have to check whether `T2` is (transitively) blocked on `T1`. If so, there is a cycle.

For example, if `T2` is waiting for a query on `T3` and `T3` is waiting for a
query on `T1`, then `T1` cannot wait for `T2`.
If Salsa detects a cycle, it uses the tracked function's cycle strategy.

## Why a query can stay locked after it returns

Suppose `H` calls `Q` and `Q` calls `H` again. We call `H` the *cycle head*.
With fixed-point iteration, the first recursive call returns the value from
`H`'s `cycle_initial` function. On later iterations, it returns `H`'s result
from the previous iteration. Since `Q` depends on that value, its result
is *provisional* until `H`'s value stabilizes.

While `T2` computes `Q`, it holds a lock that prevents `T1` from running
`Q` at the same time. When `Q` returns to `H`, it transfers its lock to `H`.
Now `H` can keep `Q` locked across iterations. The dependency graph records
that `T1` needs `Q`. If `H` transfers its own lock, Salsa can still find the
thread that `T1` depends on by looking up who owns each lock in turn.

Suppose `H` calls `Q` again in the next iteration. Waiting for `H` would
make `T2` wait for itself. Instead, `T2` *claims* `Q` in the sync table.
This gives `T2` exclusive permission to check the provisional result and
run `Q` again if needed. The claim itself leaves `Q`'s lock with `H`.

If `T2` can reuse the result, it releases the claim. Otherwise it keeps
the same claim and detaches `Q`'s lock from `H` before running `Q`.
`H` keeps its own lock, but releasing it can no longer release `Q`.

## When is a provisional result final?

Each execution of a query in a cycle records what it read. If it read a
provisional value, it links to the execution that computed that value. An
execution always completes before another one can read its value, and
`cycle_initial` counts as an execution too. So the executions form a graph
without cycles, even though the queries form one:

```text
H (initial) <-- Q (iteration 0) <-- H (iteration 0) <-- Q (iteration 1) <-- H (iteration 1)
```

Suppose `H` returns the same value in both iterations. The cycle has converged.
Salsa follows the links from the last execution of `H` and finalizes the
executions of the same iteration. It stops at values from the previous
iteration, like the one that `Q` read in iteration 1. They stay provisional.

## Verifying a cycle in a new revision

The queries of a converged cycle are valid together or not at all. To verify
one of them, Salsa claims the outermost cycle head and verifies everything that
the linked executions read from outside of the cycle, in the same order. This
includes earlier iterations, because they led to the final values. If nothing
changed, all queries of the cycle are verified. Otherwise, the cycle is executed
again.

A query outside of the cycle can execute during the verification. If its value
is equal to the old one, it is backdated, and the cycle is still valid.

Such a query can also call back into the cycle, even if it didn't depend on it
before. Then the old cycle no longer exists. Salsa unwinds to the verification,
which ends, and executes the cycle again. Now the query is part of it.
