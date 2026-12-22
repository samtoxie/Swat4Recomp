#!/bin/bash
# Prints the newest engine log of a run. Usage: [NAME=boot] tests/showlog.sh [lines]
cd "$(dirname "$0")/.."
f=$(find "build/user-${NAME:-boot}" -name '*.log' -printf '%T@ %p\n' | sort -n | tail -1 | cut -d' ' -f2-); echo "== $f"
if head -c2 "$f" | xxd -p | grep -q fffe; then iconv -f UTF-16 -t UTF-8 "$f"; else cat "$f"; fi | tr -d '\r\0' | tail -"${1:-40}" | cut -c1-250
