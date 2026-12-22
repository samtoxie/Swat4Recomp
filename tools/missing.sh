#!/bin/bash
# Lists Windows functions the game imports that the runtime lacks. Usage: tools/missing.sh [module...]
cd "$(dirname "$0")/.."
SYS="SWAT 4/ContentExpansion/System"
[ $# = 0 ] && set -- $(cat modules.txt)
ls "$SYS" | tr A-Z a-z > build/ours.txt
for m in "$@"; do
  objdump -p "$SYS/$m" 2>/dev/null | awk -v m="$m" '/DLL Name:/{d=tolower($3)} NF==4 && $2=="<none>" && $4!="<none>" {print d, $4, m}'
done | sort -u | while read -r d f m; do
  grep -qx "$d" build/ours.txt && continue
  grep -rq "\"$f\"" crates/runtime/src || echo "$d $f $m"
done | awk '{k=$1" "$2; a[k]=a[k]" "$3} END{for(k in a) print k" <-"a[k]}' | sort
