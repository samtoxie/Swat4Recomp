#!/bin/bash
# Starts the recompiled dedicated server offline, queries it, measures CPU use, stops it.
cd "$(dirname "$0")/.."
export SWAT4_DATA=build/user-server; mkdir -p $SWAT4_DATA
unshare -rn bash -c '
ip link set lo up
target/release/swat4 "SWAT 4/ContentExpansion/System" build/server > build/server.out 2> build/server.err & P=$!
python3 tests/query.py 12; R=$?
a=$(awk "{print \$14+\$15}" /proc/$P/stat); sleep 3; b=$(awk "{print \$14+\$15}" /proc/$P/stat)
echo "CPU while idle in match: $(( (b-a)/3 ))% of one core, RSS $(awk "/VmRSS/{print \$2/1024}" /proc/$P/status) MiB"
ss -lunp | grep -o "0.0.0.0:[0-9]*" | sort -u | tr "\n" " "; echo
kill -TERM $P; wait $P; exit $R'
