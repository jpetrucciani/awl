---- MODULE S3Sync ----
\* Formal model of `awl s3 sync` transfer pool, multipart/temp-file cleanup,
\* `--fail-fast` drain behavior, and `--delete` guard.
\*
\* Source mapping:
\*   - `src/services/s3.rs`:
\*       * `sync()`                  (transfer pool orchestration, `if failed == 0` delete guard)
\*       * `execute_transfers()`     (FuturesUnordered concurrency & fail-fast drain loop)
\*       * `upload()` / `copy()`     (create_multipart_upload -> parts -> complete / abort_on_error)
\*       * `download()`              (File::create(temp) -> write -> drop -> rename / remove_file)
\*       * `abort_on_error()`        (multipart abort cleanup)
\*
\* Run:
\*   everystate tla/S3Sync.tla                                           \* current fixed code: PASS (exit 0)
\*   everystate -config tla/S3SyncBrokenFailFast.cfg tla/S3Sync.tla      \* mutation (drop in-flight on fail_fast): FAIL (exit 12)
\*   everystate -config tla/S3SyncBrokenNoDeleteGuard.cfg tla/S3Sync.tla \* mutation (omit failed==0 guard): FAIL (exit 12)

EXTENDS Integers, FiniteSets

CONSTANTS
    Files,                  \* Planned transfers, e.g. {f1, f2, f3}
    Concurrency,            \* In-flight concurrency bound, e.g. 2
    FailFast,               \* args.fail_fast
    DeleteFlag,             \* args.delete
    DropInFlightOnFailFast, \* FALSE = fixed code (`execute_transfers` drains in-flight); TRUE = mutation
    SkipDeleteOnFailure     \* TRUE = actual code (`if failed == 0`); FALSE = mutation

VARIABLES
    phase,         \* "transferring" | "deleting" | "done"
    fstate,        \* [Files -> "queued" | "started" | "resource_open" | "ok" | "err" | "cancelled_clean" | "cancelled_leaked"]
    failed,        \* Count of failed transfers observed by the consumer loop
    stop_spawning, \* TRUE once fail-fast stops starting queued transfers
    deleted,       \* TRUE if delete_relative executed
    exit_ok        \* TRUE if sync returned Ok(())

vars == <<phase, fstate, failed, stop_spawning, deleted, exit_ok>>

InFlight == {f \in Files : fstate[f] \in {"started", "resource_open"}}
Queued == {f \in Files : fstate[f] = "queued"}

TypeOK ==
    /\ phase \in {"transferring", "deleting", "done"}
    /\ fstate \in [Files -> {"queued", "started", "resource_open", "ok", "err", "cancelled_clean", "cancelled_leaked"}]
    /\ failed \in 0..Cardinality(Files)
    /\ stop_spawning \in BOOLEAN
    /\ deleted \in BOOLEAN
    /\ exit_ok \in BOOLEAN

Init ==
    /\ phase = "transferring"
    /\ fstate = [f \in Files |-> "queued"]
    /\ failed = 0
    /\ stop_spawning = FALSE
    /\ deleted = FALSE
    /\ exit_ok = FALSE

\* `execute_transfers` pushes the next queued transfer into `FuturesUnordered`.
StartTransfer(f) ==
    /\ phase = "transferring"
    /\ ~stop_spawning
    /\ fstate[f] = "queued"
    /\ Cardinality(InFlight) < Concurrency
    /\ fstate' = [fstate EXCEPT ![f] = "started"]
    /\ UNCHANGED <<phase, failed, stop_spawning, deleted, exit_ok>>

\* Transfer allocates an external resource (`create_multipart_upload` or `File::create(&temp)`).
OpenResource(f) ==
    /\ phase = "transferring"
    /\ fstate[f] = "started"
    /\ fstate' = [fstate EXCEPT ![f] = "resource_open"]
    /\ UNCHANGED <<phase, failed, stop_spawning, deleted, exit_ok>>

\* Transfer completes (`put_object`, `complete_multipart`, or `rename(&temp, path)`).
SucceedTransfer(f) ==
    /\ phase = "transferring"
    /\ fstate[f] \in {"started", "resource_open"}
    /\ fstate' = [fstate EXCEPT ![f] = "ok"]
    /\ UNCHANGED <<phase, failed, stop_spawning, deleted, exit_ok>>

\* Transfer fails, runs cleanup (`abort_on_error` / `remove_file(&temp)`),
\* and yields `ActionRow { error: Some(_) }` to `execute_transfers`.
FailTransfer(f) ==
    /\ phase = "transferring"
    /\ fstate[f] \in {"started", "resource_open"}
    /\ failed' = failed + 1
    /\ IF FailFast /\ DropInFlightOnFailFast
       THEN \* Broken mutation: early break drops FuturesUnordered / BufferUnordered,
            \* cancelling other in-flight futures without running cleanup.
            /\ fstate' = [x \in Files |->
                    IF x = f THEN "err"
                    ELSE IF fstate[x] = "resource_open" THEN "cancelled_leaked"
                    ELSE IF fstate[x] = "started" THEN "cancelled_clean"
                    ELSE fstate[x]]
            /\ phase' = "deleting"
            /\ stop_spawning' = TRUE
       ELSE \* Fixed code: stop starting queued transfers, drain in-flight tasks cleanly.
            /\ fstate' = [fstate EXCEPT ![f] = "err"]
            /\ phase' = "transferring"
            /\ stop_spawning' = (stop_spawning \/ FailFast)
    /\ UNCHANGED <<deleted, exit_ok>>

\* Transfer loop ends once all in-flight tasks have finished/cleaned up.
FinishTransferPhase ==
    /\ phase = "transferring"
    /\ InFlight = {}
    /\ (Queued = {} \/ stop_spawning)
    /\ phase' = "deleting"
    /\ UNCHANGED <<fstate, failed, stop_spawning, deleted, exit_ok>>

\* Delete phase: `if failed == 0 { delete_relative(...).await?; }`
RunDeleteAndFinish ==
    /\ phase = "deleting"
    /\ deleted' = (DeleteFlag /\ (~SkipDeleteOnFailure \/ failed = 0))
    /\ exit_ok' = (failed = 0)
    /\ phase' = "done"
    /\ UNCHANGED <<fstate, failed, stop_spawning>>

DoneStutter ==
    /\ phase = "done"
    /\ UNCHANGED vars

Next ==
    \/ \E f \in Files : StartTransfer(f)
    \/ \E f \in Files : OpenResource(f)
    \/ \E f \in Files : SucceedTransfer(f)
    \/ \E f \in Files : FailTransfer(f)
    \/ FinishTransferPhase
    \/ RunDeleteAndFinish
    \/ DoneStutter

Spec ==
    Init /\ [][Next]_vars /\ WF_vars(
        (\E f \in Files : StartTransfer(f) \/ OpenResource(f) \/ SucceedTransfer(f) \/ FailTransfer(f))
        \/ FinishTransferPhase
        \/ RunDeleteAndFinish
    )

\* ---- Properties ----

ConcurrencyBound ==
    Cardinality(InFlight) <= Concurrency

NoDeleteAfterFailure ==
    deleted => (failed = 0 /\ \A f \in Files : fstate[f] # "err")

NoLeakedResourcesOnDone ==
    phase = "done" =>
        \A f \in Files : fstate[f] \notin {"resource_open", "cancelled_leaked"}

SuccessMeansComplete ==
    (phase = "done" /\ exit_ok) =>
        (/\ \A f \in Files : fstate[f] = "ok"
         /\ (DeleteFlag => deleted))

EventuallyDone == <>(phase = "done")
====
