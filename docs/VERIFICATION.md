# Formal Verification Ledger

`awl` models its highest-risk stateful and concurrent protocols in TLA+ and exhaustively model-checks them with [`everystate`](https://github.com/jpetrucciani/everystate) (locally via `./scripts/verify-tla.sh` and in CI via `.github/workflows/ci.yml`).

## Audited State Machines

| #   | Protocol                                                   | Source                                            | Risk   | Outcome                                                                                                                                                                                                                                        |
| --- | ---------------------------------------------------------- | ------------------------------------------------- | ------ | ---------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| 1   | `s3 sync` transfer pool, `--fail-fast`, & `--delete` guard | [`src/services/s3.rs`](../src/services/s3.rs)     | High   | Caught resource leak when `buffer_unordered` early-`break` dropped in-flight multipart/download futures without cleanup; replaced with `FuturesUnordered` drain loop in `execute_transfers`. Spec: [`tla/S3Sync.tla`](../tla/S3Sync.tla)       |
| 2   | `logs tail` sliding cursor, dedup, & `--limit`             | [`src/services/logs.rs`](../src/services/logs.rs) | High   | Caught permanent silent event loss under multi-stream late ingestion and `remaining -= 1` underflow on `--limit 0`; replaced with `TailCursor` (10s lookback window + early exhaustion check). Spec: [`tla/LogsTail.tla`](../tla/LogsTail.tla) |
| 3   | `sqs receive --delete` batch delivery                      | [`src/services/sqs.rs`](../src/services/sqs.rs)   | Medium | Verified durable file-drain safety under crashes and visibility timeouts; proved OS pipe-buffer loss boundary under `\| head -n 1` and documented `--max 1` caveat. Spec: [`tla/SqsReceive.tla`](../tla/SqsReceive.tla)                        |

---

## 1. `S3Sync` ([`tla/S3Sync.tla`](../tla/S3Sync.tla))

### Code mapping

- `StartTransfer(f)` → `execute_transfers` pushing a queued transfer into `FuturesUnordered`
- `OpenResource(f)` → `create_multipart_upload` (`upload`/`copy`) or `File::create(&temp)` (`download`)
- `SucceedTransfer(f)` → `put_object`, `complete_multipart`, or `rename(&temp, path)`
- `FailTransfer(f)` → transfer error + `abort_on_error` / `remove_file(&temp)` + fail-fast `stop_spawning = true`
- `FinishTransferPhase` → `in_flight.next().await` returning `None`
- `RunDeleteAndFinish` → `if failed == 0 { delete_relative(...).await?; }`

### Properties

- `TypeOK`, `ConcurrencyBound`, `NoDeleteAfterFailure`, `NoLeakedResourcesOnDone`, `SuccessMeansComplete` (safety)
- `EventuallyDone` (liveness)

### Model-checking & mutation-kill results

| Config                                                                      | Bounds & Flags                                                                               | Exit | Generated | Distinct | Depth | Verdict                                     |
| --------------------------------------------------------------------------- | -------------------------------------------------------------------------------------------- | ---: | --------: | -------: | ----: | ------------------------------------------- |
| [`tla/S3Sync.cfg`](../tla/S3Sync.cfg)                                       | 3 files, conc=2, `FailFast=TRUE`, `DropInFlightOnFailFast=FALSE`, `SkipDeleteOnFailure=TRUE` |  `0` |       340 |      136 |     9 | PASS                                        |
| [`tla/S3SyncBrokenFailFast.cfg`](../tla/S3SyncBrokenFailFast.cfg)           | `DropInFlightOnFailFast=TRUE`                                                                | `12` |       129 |       72 |     6 | Mutation killed (`NoLeakedResourcesOnDone`) |
| [`tla/S3SyncBrokenNoDeleteGuard.cfg`](../tla/S3SyncBrokenNoDeleteGuard.cfg) | `SkipDeleteOnFailure=FALSE`                                                                  | `12` |       389 |      127 |     9 | Mutation killed (`NoDeleteAfterFailure`)    |

---

## 2. `LogsTail` ([`tla/LogsTail.tla`](../tla/LogsTail.tla))

### Code mapping

- `Ingest(e, t)` → CloudWatch Logs indexing an event from any log stream with lag `<= MaxSkew`
- `StartPoll` → `filter_log_events().start_time(cursor.query_start())`
- `ProcessEvent(e)` → `TailCursor::accept(...)` (dedup, `high_water` update, lookback pruning, `remaining` decrement)
- `FinishNonFollow` → early return when `cursor.is_exhausted()` or poll ends without `--follow`

### Properties

- `TypeOK`, `NoUnderflow`, `NoDuplicateEmit`, `NoPermanentSkip` (safety)
- `EventuallyEmitted` (liveness)

### Model-checking & mutation-kill results

| Config                                                                    | Bounds & Flags                                                          | Exit | Generated | Distinct | Depth | Verdict                             |
| ------------------------------------------------------------------------- | ----------------------------------------------------------------------- | ---: | --------: | -------: | ----: | ----------------------------------- |
| [`tla/LogsTail.cfg`](../tla/LogsTail.cfg)                                 | 3 events, `MaxTime=3`, `MaxSkew=1`, `Lookback=1`, `GuardZeroLimit=TRUE` |  `0` |     5,262 |    1,607 |     9 | PASS                                |
| [`tla/LogsTailBrokenNoLookback.cfg`](../tla/LogsTailBrokenNoLookback.cfg) | `Lookback=0`                                                            | `12` |       256 |       87 |     5 | Mutation killed (`NoPermanentSkip`) |
| [`tla/LogsTailBrokenLimitZero.cfg`](../tla/LogsTailBrokenLimitZero.cfg)   | `Follow=FALSE`, `Limit=0`, `GuardZeroLimit=FALSE`                       | `12` |        34 |       24 |     4 | Mutation killed (`NoUnderflow`)     |

---

## 3. `SqsReceive` ([`tla/SqsReceive.tla`](../tla/SqsReceive.tla))

### Code mapping

- `ReceiveBatch(S)` → `sqs.receive(&queue_url, args)`
- `EmitBatch` → `StreamEmitter::push_many(...)` + `stdout.flush()`
- `DeleteOne(m)` → `sqs.delete_batch(&queue_url, &handles)` deleting each receipt handle
- `VisibilityExpire(m)` → SQS visibility timeout returning an un-deleted message to available
- `Crash` → SIGINT/SIGKILL/network failure between receive, emit, and delete

### Properties

- `TypeOK`, `DeletedWasFlushed`, `DeletedWasConsumed` (safety)

### Model-checking & mutation-kill results

| Config                                                                      | Bounds & Flags                                                        | Exit | Generated | Distinct | Depth | Verdict                                   |
| --------------------------------------------------------------------------- | --------------------------------------------------------------------- | ---: | --------: | -------: | ----: | ----------------------------------------- |
| [`tla/SqsReceive.cfg`](../tla/SqsReceive.cfg)                               | 2 msgs, `BatchMax=2`, `DeleteBeforeEmit=FALSE`, `ConsumerMode="file"` |  `0` |       150 |       52 |     7 | PASS                                      |
| [`tla/SqsReceiveBrokenOrder.cfg`](../tla/SqsReceiveBrokenOrder.cfg)         | `DeleteBeforeEmit=TRUE`                                               | `12` |        37 |       20 |     4 | Mutation killed (`DeletedWasFlushed`)     |
| [`tla/SqsReceiveBrokenPipeHead1.cfg`](../tla/SqsReceiveBrokenPipeHead1.cfg) | `ConsumerMode="pipe_head1"`                                           | `12` |        38 |       23 |     4 | Boundary confirmed (`DeletedWasConsumed`) |

---

## Scope, Assumptions, & Rerunning

- Exhaustive checks cover the finite bounds listed above, not unbounded executions or OS/hardware failures (such as `SIGKILL` or power loss without `fsync`).
- `LogsTail` guarantees zero silent loss for cross-stream ingestion lag `<= Lookback` (`10s` in `src/services/logs.rs`).
- Rerun every passing and broken-mutation check locally with:

```sh
./scripts/verify-tla.sh
```
