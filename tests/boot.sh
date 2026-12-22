#!/bin/bash
# Boots the game off-screen, silent and offline, and shows where it stopped.
# Usage: [BUILD=build/server] tests/boot.sh [seconds] [game args]
# NAME=x keeps parallel runs apart (build/x.err, build/user-x, build/shots-x; default "boot").
# Back buffer dumps go to build/shots-$N. SWAT4_TRACE=1 logs every host call to build/boot.err (slow).
cd "$(dirname "$0")/.."
T=${1:-20}; shift; N=${NAME:-boot}
cargo build --release --quiet || exit 1
export SDL_VIDEO_DRIVER=${SDL_VIDEO_DRIVER-offscreen} ALSOFT_DRIVERS=${ALSOFT_DRIVERS-null}
export SWAT4_WINDOWED=${SWAT4_WINDOWED-1} DXVK_LOG_LEVEL=warn DXVK_LOG_PATH=none SWAT4_DATA=build/user-$N SWAT4_SHOT=build/shots-$N
rm -rf "build/shots-$N"; mkdir -p "build/shots-$N" $SWAT4_DATA
unshare -rn timeout -k 5 "$T" target/release/swat4 "SWAT 4/ContentExpansion/System" "${BUILD:-build/game}" "$@" > "build/$N.out" 2> "build/$N.err"
echo "exit $?"
# The reason it stopped, then the crash report without the noise
grep -a -A${CONTEXT:-30} -m1 '^fatal\|^stopped' "build/$N.err" | cut -c1-170
grep -a '^\[' "build/$N.err" | tail -${LINES_SHOWN:-12} | cut -c1-200
ls build/shots-$N | tail -1
