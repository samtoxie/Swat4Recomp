#!/bin/bash
# Builds whatever is missing and starts the game. Arguments go to the game.
# SWAT4_WINDOWED=1 plays in a window.
set -e
cd "$(dirname "$0")"
SYS="SWAT 4/ContentExpansion/System"
[ -e build/dxvk/lib/libdxvk_d3d9.so.0 ] || ./build-dxvk.sh
cargo build --release --quiet
[ build/game/manifest.txt -nt target/release/recomp ] || target/release/recomp "$SYS" build/game modules.txt
export DXVK_LOG_PATH=none DXVK_LOG_LEVEL=${DXVK_LOG_LEVEL:-warn}
exec target/release/swat4 "$SYS" build/game "$@"
