---- MODULE SqsReceive ----
\* Formal model of `awl sqs receive --delete` delivery semantics under crashes,
\* visibility timeout expiry, durable file redirection, and piped consumers
\* (such as `awl sqs receive q --follow --delete | head -n 1`).
\*
\* Source mapping:
\*   - `src/services/sqs.rs`:
\*       * `receive()`      (receive -> StreamEmitter::push_many -> delete_batch)
\*       * `delete_batch()` (DeleteMessageBatch / DeleteMessage)
\*   - `README.md`:
\*       * Queues recipe (file-drain safety vs piped early-exit caveat)
\*
\* Run:
\*   everystate tla/SqsReceive.tla                                         \* file drain: PASS (exit 0)
\*   everystate -config tla/SqsReceiveBrokenOrder.cfg tla/SqsReceive.tla   \* mutation (delete before emit): FAIL (exit 12)
\*   everystate -config tla/SqsReceiveBrokenPipeHead1.cfg tla/SqsReceive.tla \* boundary (pipe | head -n 1): FAIL (exit 12)

EXTENDS Integers, FiniteSets

CONSTANTS
    Msgs,             \* Messages initially in SQS queue, e.g. {m1, m2}
    BatchMax,         \* --max (1..10), e.g. 2
    DeleteBeforeEmit, \* FALSE = actual code; TRUE = mutation test
    ConsumerMode      \* "file" (flush = durable) | "pipe_head1" (reader exits after 1 msg)

VARIABLES
    qstate,    \* [Msgs -> "available" | "inflight" | "deleted"]
    batch,     \* Current batch received by awl
    to_delete, \* Remaining receipt handles to delete
    phase,     \* "idle" | "received" | "emitted" | "deleting" | "crashed"
    written,   \* Messages written and flushed to stdout
    consumed   \* Messages actually read by downstream consumer

vars == <<qstate, batch, to_delete, phase, written, consumed>>

TypeOK ==
    /\ qstate \in [Msgs -> {"available", "inflight", "deleted"}]
    /\ batch \subseteq Msgs
    /\ to_delete \subseteq Msgs
    /\ phase \in {"idle", "received", "emitted", "deleting", "crashed"}
    /\ written \subseteq Msgs
    /\ consumed \subseteq written

Init ==
    /\ qstate = [m \in Msgs |-> "available"]
    /\ batch = {}
    /\ to_delete = {}
    /\ phase = "idle"
    /\ written = {}
    /\ consumed = {}

ReceiveBatch(S) ==
    /\ phase = "idle"
    /\ S # {}
    /\ S \subseteq {m \in Msgs : qstate[m] = "available"}
    /\ Cardinality(S) <= BatchMax
    /\ qstate' = [m \in Msgs |-> IF m \in S THEN "inflight" ELSE qstate[m]]
    /\ batch' = S
    /\ to_delete' = S
    /\ phase' = "received"
    /\ UNCHANGED <<written, consumed>>

EmitBatch ==
    /\ phase = "received"
    /\ ~DeleteBeforeEmit
    /\ written' = written \cup batch
    /\ consumed' =
           IF ConsumerMode = "file"
           THEN consumed \cup batch
           ELSE IF consumed = {}
                THEN {CHOOSE m \in batch : TRUE}
                ELSE consumed
    /\ phase' = "deleting"
    /\ UNCHANGED <<qstate, batch, to_delete>>

StartDeleteEarly ==
    /\ phase = "received"
    /\ DeleteBeforeEmit
    /\ phase' = "deleting"
    /\ UNCHANGED <<qstate, batch, to_delete, written, consumed>>

DeleteOne(m) ==
    /\ phase = "deleting"
    /\ m \in to_delete
    /\ qstate' = [qstate EXCEPT ![m] = "deleted"]
    /\ to_delete' = to_delete \ {m}
    /\ IF to_delete \ {m} = {}
       THEN IF DeleteBeforeEmit
            THEN /\ written' = written \cup batch
                 /\ consumed' = IF ConsumerMode = "file" THEN consumed \cup batch ELSE consumed
                 /\ batch' = {}
                 /\ phase' = "idle"
            ELSE /\ batch' = {}
                 /\ phase' = "idle"
                 /\ UNCHANGED <<written, consumed>>
       ELSE UNCHANGED <<batch, phase, written, consumed>>

VisibilityExpire(m) ==
    /\ qstate[m] = "inflight"
    /\ qstate' = [qstate EXCEPT ![m] = "available"]
    /\ UNCHANGED <<batch, to_delete, phase, written, consumed>>

Crash ==
    /\ phase \in {"received", "deleting"}
    /\ phase' = "crashed"
    /\ batch' = {}
    /\ to_delete' = {}
    /\ UNCHANGED <<qstate, written, consumed>>

Stutter ==
    /\ UNCHANGED vars

Next ==
    \/ \E S \in SUBSET Msgs : ReceiveBatch(S)
    \/ EmitBatch
    \/ StartDeleteEarly
    \/ \E m \in Msgs : DeleteOne(m)
    \/ \E m \in Msgs : VisibilityExpire(m)
    \/ Crash
    \/ Stutter

Spec == Init /\ [][Next]_vars

\* ---- Properties ----

DeletedWasFlushed ==
    \A m \in Msgs : qstate[m] = "deleted" => m \in written

DeletedWasConsumed ==
    \A m \in Msgs : qstate[m] = "deleted" => m \in consumed
====
