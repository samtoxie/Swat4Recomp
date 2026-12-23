#!/bin/bash
# Tests the Windows build under Wine: the differential test, then the dedicated server, offline, with a Linux client joining it.
# Needs mingw-w64, Wine, `rustup target add x86_64-pc-windows-gnu`, and the results of tests/diff/run.sh and tests/multiplayer.sh.
# Output: build/win-*.{out,err}, frames of the client in build/shots-winjoin.
cd "$(dirname "$0")/.."
export CARGO_TARGET_X86_64_PC_WINDOWS_GNU_LINKER=x86_64-w64-mingw32-gcc
cargo build --release --quiet && cargo build --release --quiet --target x86_64-pc-windows-gnu -p runtime -p recomp || exit 1
export WINEDEBUG=-all WINEDLLOVERRIDES="mscoree,mshtml,winedbg.exe=" EXE=target/x86_64-pc-windows-gnu/release/swat4.exe
( export WINEPREFIX=$PWD/build/wineprefix; mkdir -p build/user-windiff
  SWAT4_DATA=build/user-windiff timeout 60 wine $EXE build/difftest/img build/difftest/out > build/win-diff.out 2> build/win-diff.err
  cmp <(tr -d '\r' < build/difftest/wine.txt) <(tr -d '\r' < build/win-diff.out) && echo "diff test: PASS" || echo "diff test: FAIL" ) & D=$!
# Its own prefix: inside the private network Wine cannot share a running server.
unshare -rn bash -c '
ip link set lo up
export WINEPREFIX=$PWD/build/wineprefix-server; mkdir -p build/user-winserver build/user-mp1 build/shots-winjoin
find build/shots-winjoin -name "*.ppm" -delete
timeout 60 wineboot -i > /dev/null 2>&1
# script gives it a console, so that Ctrl+C can stop it.
( sleep 50; printf "\003"; sleep 5 ) | SWAT4_DATA=build/user-winserver timeout -k 5 70 script -qec "wine $EXE \"SWAT 4/ContentExpansion/System\" build/server 2> build/win-server.err" /dev/null > build/win-server.out & P=$!
python3 tests/query.py 25
export SDL_VIDEO_DRIVER=offscreen ALSOFT_DRIVERS=null SWAT4_WINDOWED=1 DXVK_LOG_LEVEL=warn DXVK_LOG_PATH=none
SWAT4_DATA=build/user-mp1 SWAT4_SHOT=build/shots-winjoin timeout -k 5 30 target/release/swat4 "SWAT 4/ContentExpansion/System" build/game 127.0.0.1:10480 > build/win-join.out 2> build/win-join.err & C=$!
sleep 24; python3 tests/query.py 5
wait $C; wait $P; echo "server exit $?"; wineserver -k'
wait $D
grep -a -A12 "^fatal\|^stopped" build/win-server.err | cut -c1-170
