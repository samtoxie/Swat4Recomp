#!/bin/bash
# Differential test: the same Windows program under Wine and recompiled. Usage: tests/diff/run.sh
set -e
cd "$(dirname "$0")/../.."
SYS="$PWD/SWAT 4/ContentExpansion/System"
T=build/difftest; rm -rf "$T/data"; mkdir -p "$T/img" "$T/out"
printf 'LIBRARY msvcr71.dll\nEXPORTS\n_setjmp3\n_CxxThrowException@8==_CxxThrowException\n__CxxFrameHandler\n' > "$T/crt.def"
i686-w64-mingw32-dlltool -d "$T/crt.def" -l "$T/libcrt71.a"
i686-w64-mingw32-gcc -O2 -march=pentium -mfpmath=387 -fno-builtin -fno-stack-protector -mno-stack-arg-probe -nostdlib \
    -Wl,--entry,_start -o "$T/img/difftest.exe" tests/diff/difftest.c "$T/libcrt71.a" -lkernel32 -lgcc
MODS="msvcr71.dll msvcp71.dll ogg.dll vorbis.dll vorbisfile.dll Core.dll"
for f in $MODS; do ln -sf "$SYS/$f" "$T/img/$f"; done
printf '%s\n' difftest.exe $MODS > "$T/modules.txt"
cargo build --release --quiet
( export WINEPREFIX="${WINEPREFIX_TEST:-$PWD/build/wineprefix}" WINEDEBUG=-all WINEDLLOVERRIDES="msvcr71,msvcp71=n;mscoree,mshtml,winedbg.exe="
  cd "$T/img" && timeout 30 wine difftest.exe > ../wine.txt 2> ../wine.err ) &
W=$!
target/release/recomp "$T/img" "$T/out" "$T/modules.txt"
SWAT4_DATA="$T/data" timeout 30 target/release/swat4 "$T/img" "$T/out" > "$T/recomp.txt" || echo "recompiled run exited with $?"
wait $W || echo "wine run failed: $(tail -3 "$T/wine.err")"
wc -l "$T/wine.txt" "$T/recomp.txt"
if diff <(tr -d '\r' < "$T/wine.txt") <(tr -d '\r' < "$T/recomp.txt") > "$T/diff.txt"; then echo PASS; else echo "FAIL: $(grep -c '^<' "$T/diff.txt") lines differ"; head -20 "$T/diff.txt"; exit 1; fi
