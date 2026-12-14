---- MODULE LogsTail ----
\* Formal model of `awl logs tail` (and `awl lambda logs`) sliding-window cursor,
\* deduplication, multi-stream late ingestion, and `--limit` handling.
\*
\* Source mapping:
\*   - `src/services/logs.rs`:
\*       * `TailCursor::query_start()` (lookback window start calculation)
\*       * `TailCursor::accept()`      (dedup, high_water update, window pruning, remaining decrement)
\*       * `tail()`                    (early exhaustion check and FilterLogEvents polling loop)
\*
\* Run:
\*   everystate tla/LogsTail.tla                                         \* current fixed code: PASS (exit 0)
\*   everystate -config tla/LogsTailBrokenNoLookback.cfg tla/LogsTail.tla \* mutation (Lookback = 0): FAIL (exit 12)
\*   everystate -config tla/LogsTailBrokenLimitZero.cfg tla/LogsTail.tla  \* mutation (GuardZeroLimit = FALSE): FAIL (exit 12)

EXTENDS Integers, FiniteSets

CONSTANTS
    Events,         \* Set of log events, e.g. {e1, e2, e3}
    MaxTime,        \* Maximum event timestamp, e.g. 3
    MaxSkew,        \* Maximum late-ingestion lag across log streams, e.g. 1
    InitialStart,   \* Initial `now - since` cursor, e.g. 1
    Lookback,       \* >= MaxSkew in fixed code (FOLLOW_LOOKBACK_MS); 0 = mutation
    Follow,         \* options.follow
    Limit,          \* options.limit (ignored when Follow = TRUE)
    GuardZeroLimit  \* TRUE in fixed code (`if cursor.is_exhausted()`); FALSE = mutation

VARIABLES
    ts,         \* [Events -> 0..MaxTime], 0 = not yet ingested
    ingested,   \* SUBSET Events currently visible in CloudWatch Logs
    high_water, \* Highest event timestamp seen so far
    seen,       \* Deduplication set over the active lookback window
    pending,    \* Events returned in the current FilterLogEvents poll, not yet processed
    emitted,    \* [Events -> 0..2] number of times each event has been emitted to stdout
    remaining,  \* Remaining limit counter (-1 detects usize underflow)
    polled,     \* Whether at least one poll has been started
    stopped     \* Whether tail() has returned

vars == <<ts, ingested, high_water, seen, pending, emitted, remaining, polled, stopped>>

QueryStart ==
    IF high_water > InitialStart + Lookback
    THEN high_water - Lookback
    ELSE InitialStart

TypeOK ==
    /\ ts \in [Events -> 0..MaxTime]
    /\ ingested \subseteq Events
    /\ high_water \in InitialStart..MaxTime
    /\ seen \subseteq ingested
    /\ pending \subseteq ingested
    /\ emitted \in [Events -> 0..2]
    /\ remaining \in -1..Limit
    /\ polled \in BOOLEAN
    /\ stopped \in BOOLEAN

Init ==
    /\ ts = [e \in Events |-> 0]
    /\ ingested = {}
    /\ high_water = InitialStart
    /\ seen = {}
    /\ pending = {}
    /\ emitted = [e \in Events |-> 0]
    /\ remaining = Limit
    /\ polled = FALSE
    /\ stopped = FALSE

Ingest(e, t) ==
    /\ e \notin ingested
    /\ t \in InitialStart..MaxTime
    /\ \A x \in ingested : t + MaxSkew >= ts[x]
    /\ ts' = [ts EXCEPT ![e] = t]
    /\ ingested' = ingested \cup {e}
    /\ UNCHANGED <<high_water, seen, pending, emitted, remaining, polled, stopped>>

StartPoll ==
    /\ ~stopped
    /\ pending = {}
    /\ (~GuardZeroLimit \/ Follow \/ remaining > 0)
    /\ (Follow \/ ~polled)
    /\ pending' = {e \in ingested : ts[e] >= QueryStart}
    /\ polled' = TRUE
    /\ UNCHANGED <<ts, ingested, high_water, seen, emitted, remaining, stopped>>

ProcessEvent(e) ==
    /\ ~stopped
    /\ e \in pending
    /\ \A x \in pending : ts[e] <= ts[x]
    /\ LET is_dup ==
               IF Lookback = 0
               THEN (ts[e] = high_water /\ e \in seen)
               ELSE (e \in seen)
       IN IF is_dup
          THEN
              /\ pending' = pending \ {e}
              /\ UNCHANGED <<ts, ingested, high_water, seen, emitted, remaining, polled, stopped>>
          ELSE
              /\ LET new_hw == IF ts[e] > high_water THEN ts[e] ELSE high_water
                     new_qs == IF new_hw > InitialStart + Lookback
                               THEN new_hw - Lookback
                               ELSE InitialStart
                     new_seen ==
                         IF Lookback = 0
                         THEN IF ts[e] > high_water THEN {e}
                              ELSE IF ts[e] = high_water THEN seen \cup {e}
                              ELSE seen
                         ELSE {x \in (seen \cup {e}) : ts[x] >= new_qs}
                     new_rem == IF Follow THEN remaining ELSE remaining - 1
                 IN
                 /\ high_water' = new_hw
                 /\ seen' = new_seen
                 /\ emitted' = [emitted EXCEPT ![e] = IF @ < 2 THEN @ + 1 ELSE 2]
                 /\ remaining' = new_rem
                 /\ stopped' = (~Follow /\ new_rem = 0)
                 /\ pending' = IF ~Follow /\ new_rem = 0 THEN {} ELSE pending \ {e}
                 /\ UNCHANGED <<ts, ingested, polled>>

FinishNonFollow ==
    /\ ~stopped
    /\ ~Follow
    /\ pending = {}
    /\ (polled \/ (GuardZeroLimit /\ remaining = 0))
    /\ stopped' = TRUE
    /\ UNCHANGED <<ts, ingested, high_water, seen, pending, emitted, remaining, polled>>

Stutter ==
    /\ UNCHANGED vars

Next ==
    \/ \E e \in Events, t \in InitialStart..MaxTime : Ingest(e, t)
    \/ StartPoll
    \/ \E e \in Events : ProcessEvent(e)
    \/ FinishNonFollow
    \/ Stutter

Spec ==
    Init /\ [][Next]_vars
    /\ WF_vars(StartPoll)
    /\ WF_vars(\E e \in Events : ProcessEvent(e))
    /\ WF_vars(FinishNonFollow)

\* ---- Properties ----

NoUnderflow == remaining >= 0

NoDuplicateEmit == \A e \in Events : emitted[e] <= 1

NoPermanentSkip ==
    Follow => \A e \in ingested :
        emitted[e] = 0 => (ts[e] >= QueryStart \/ e \in pending)

EventuallyEmitted ==
    \A e \in Events : (e \in ingested) ~> (emitted[e] = 1)
====
