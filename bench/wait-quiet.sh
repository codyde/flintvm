#!/bin/bash
# Wait for a publishable benchmark window on the shared M1 then run the suite.
#
#   bench/wait-quiet.sh            # on the Mac; detached use: nohup ... &
#
# A window is: 1-min load average < MAX_LOAD and zero flintvm-vmm processes this
# script did not start (checked before each run; bench.py re-checks per section).
# Writes to LOG and exits 2 if no window appears within MAX_WAIT_H hours.
set -uo pipefail
MAX_LOAD=${MAX_LOAD:-8}
MAX_WAIT_H=${MAX_WAIT_H:-6}
LOG=${LOG:-$HOME/flint/work/bench/quiet-run.log}
cd "$(dirname "$0")/.."
end=$((SECONDS + MAX_WAIT_H * 3600))
while [ "$SECONDS" -lt "$end" ]; do
  l=$(sysctl -n vm.loadavg | awk '{print $2}')
  f=$(pgrep -f "flint(vm)?-vmm" | wc -l | tr -d ' ')
  if awk -v l="$l" -v m="$MAX_LOAD" 'BEGIN{exit !(l < m)}' && [ "$f" -eq 0 ]; then
    echo "[$(date '+%F %T')] gate open: load=$l foreign=$f; starting suite" >>"$LOG"
    python3 bench/bench.py all \
      --n-cold 50 --cpus 1,2 --n-restore 50 --fork 1,2,4,8,16,32 \
      --max-clones 64 --n-soak 500 \
      --n-soak4 200 --soak4-rounds 4 --soak4-concurrent 16 \
      >>"$LOG" 2>&1
    rc=$?
    echo "[$(date '+%F %T')] suite finished rc=$rc" >>"$LOG"
    python3 bench/report.py "bench/results/$(date +%F).json" >>"$LOG" 2>&1
    exit "$rc"
  fi
  sleep 20
done
echo "[$(date '+%F %T')] gave up after ${MAX_WAIT_H}h: load=$l foreign=$f" >>"$LOG"
exit 2
