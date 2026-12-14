#!/usr/bin/env bash
set -euo pipefail

EVERYSTATE="${EVERYSTATE:-everystate}"
if ! command -v "${EVERYSTATE}" >/dev/null 2>&1; then
  EVERYSTATE="npx --yes everystate"
fi

run_pass() {
  local spec="$1"
  local cfg="${2:-}"
  echo "==> PASS check: ${spec} ${cfg}"
  if [[ -n ${cfg} ]]; then
    ${EVERYSTATE} -workers auto -config "${cfg}" "${spec}"
  else
    ${EVERYSTATE} -workers auto "${spec}"
  fi
}

run_expect_fail() {
  local expected_exit="$1"
  local cfg="$2"
  local spec="$3"
  echo "==> MUTATION-KILL check (expect exit ${expected_exit}): ${cfg} (${spec})"
  set +e
  ${EVERYSTATE} -config "${cfg}" "${spec}"
  local rc=$?
  set -e
  if [[ ${rc} -ne ${expected_exit} ]]; then
    echo "error: expected exit ${expected_exit} for ${cfg}, got ${rc}" >&2
    exit 1
  fi
}

# 1. S3 sync transfer pool, fail-fast draining, and delete guard
run_pass tla/S3Sync.tla
run_expect_fail 12 tla/S3SyncBrokenFailFast.cfg tla/S3Sync.tla
run_expect_fail 12 tla/S3SyncBrokenNoDeleteGuard.cfg tla/S3Sync.tla

# 2. CloudWatch Logs tail sliding lookback cursor and --limit guard
run_pass tla/LogsTail.tla
run_expect_fail 12 tla/LogsTailBrokenNoLookback.cfg tla/LogsTail.tla
run_expect_fail 12 tla/LogsTailBrokenLimitZero.cfg tla/LogsTail.tla

# 3. SQS receive --delete delivery semantics
run_pass tla/SqsReceive.tla
run_expect_fail 12 tla/SqsReceiveBrokenOrder.cfg tla/SqsReceive.tla
run_expect_fail 12 tla/SqsReceiveBrokenPipeHead1.cfg tla/SqsReceive.tla

echo "All TLA+ formal verification checks passed."
