#!/bin/bash
# Starts the dedicated server and clients that join it, all offline in one private network.
# Usage: tests/multiplayer.sh [seconds] [clients]. Clients are off-screen and silent.
# Output: build/mp-server.err, build/mp-client$N.err, frames in build/shots-mp$N.
# SERVER="NumRounds=2 RoundTimeLimit=20" changes server settings (that is the default, with short waits).
# SWAT4_INPUT, SWAT4_SHOT_MS as in boot.sh.
cd "$(dirname "$0")/.."
export T=${1:-45} N=${2:-1}
cargo build --release --quiet || exit 1
export SDL_VIDEO_DRIVER=offscreen ALSOFT_DRIVERS=null SWAT4_WINDOWED=1 DXVK_LOG_LEVEL=warn DXVK_LOG_PATH=none
INI=ContentExpansion/System/SwatGUIState.ini
settings() { # <user dir> <key=value>...: the game's own settings with changes
    mkdir -p "$1/${INI%/*}"; local out="$1/$INI"; shift
    local e=(); for kv; do e+=(-e "s/^${kv%%=*}=[^\r]*/$kv/"); done
    sed "${e[@]}" "SWAT 4/$INI" > "$out"
}
settings build/user-mps Password= NumRounds=2 RoundTimeLimit=20 MPMissionReadyTime=20 PostGameTimeLimit=6 $SERVER
for k in $(seq $N); do
    settings build/user-mp$k MPName=Player$k
    sed "s/^Name=[^\r]*/Name=Player$k/" "SWAT 4/${INI%/*}/User.ini" > "build/user-mp$k/${INI%/*}/User.ini"
done
unshare -rn bash -c '
ip link set lo up
SYS="SWAT 4/ContentExpansion/System"; pids=
mkdir -p build/user-mps
SWAT4_INPUT= SWAT4_DATA=build/user-mps timeout -k 5 $((T+10)) target/release/swat4 "$SYS" build/server > build/mp-server.out 2> build/mp-server.err & server=$!
python3 tests/query.py 12
for k in $(seq $N); do
    mkdir -p build/user-mp$k build/shots-mp$k; find build/shots-mp$k -name "*.ppm" -delete
    SWAT4_DATA=build/user-mp$k SWAT4_SHOT=build/shots-mp$k timeout -k 5 $T target/release/swat4 "$SYS" build/game 127.0.0.1:10480 > build/mp-client$k.out 2> build/mp-client$k.err & pids="$pids $!"
done
sleep $((T-5)); python3 tests/query.py 3
for p in $pids; do wait $p; echo "client exit $?"; done
kill $server; wait $server; echo "server exit $?"'
grep -a -A12 "^fatal" build/mp-*.err | cut -c1-190
