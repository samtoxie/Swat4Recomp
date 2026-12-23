#!/bin/bash
# Boots the game full screen in a private headless KWin session: the real window path, without
# touching the desktop. Usage: tests/wayland.sh [seconds] [game args]; takes the same settings as boot.sh.
# SCREEN=2560x1080 picks the size of the display (default 1920x1080).
cd "$(dirname "$0")/.."
R=$(mktemp -d); trap 'rm -rf "$R"' EXIT; chmod 700 "$R"
export XDG_RUNTIME_DIR=$R SDL_VIDEO_DRIVER=wayland SWAT4_WINDOWED=${SWAT4_WINDOWED-0} NAME=${NAME:-wayland} WAYLAND_DEBUG=
SCREEN=${SCREEN:-1920x1080}
unset DISPLAY WAYLAND_DISPLAY
timeout -k 5 $((${1:-20} + 15)) dbus-run-session kwin_wayland --virtual --width ${SCREEN%x*} --height ${SCREEN#*x} --no-lockscreen --socket swat4-test-$NAME \
    --exit-with-session "$PWD/tests/boot.sh ${*:-20}" 2> "build/$NAME.kwin"
