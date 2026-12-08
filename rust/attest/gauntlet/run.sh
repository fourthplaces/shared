#!/bin/bash
# Builds the 8 gauntlet apps that held an answer the old crate never checked, runs each in a scratch directory and writes its
# output to $CARGO_TARGET_DIR/gauntlet-out/<app>.txt. gauntlet/after/<app>.txt is the kept baseline: the same app's output at the
# last sweep, before the rename of Input to Question, NotGiven to Declined and Origin to CrateName. `diff -u after/<app>.txt` against the
# new output is the change, and it is words only: an `in1:`, `at1:` or `an1:` that moved means a hashed word was renamed, which is wrong
# (the one exception is labelling, whose `Pre` answer now has a question of its own, so its ids differ on purpose).
T="$(cd "$(dirname "$0")" && pwd)"
export CARGO_TARGET_DIR="${CARGO_TARGET_DIR:-$HOME/rootsignal-lanes/target-v2-attest}/apps"
OUT="$CARGO_TARGET_DIR/gauntlet-out"
mkdir -p "$OUT"
for pair in "g1 labelling" "g1 fraud" "g2 moderation" "g2 quote" "g3 p1_ocr" "g3 p3_geo" "g7 recipe" "g8 p3_stencil"; do
  set -- $pair
  ( cd "$T/$1" && cargo build -q --offline --bin "$2" 2>/dev/null ) || { echo "$2: BUILD FAILED"; continue; }
  d=$(mktemp -d); ( cd "$d" && CARGO_TARGET_DIR="$d" "$CARGO_TARGET_DIR/debug/$2" > "$OUT/$2.txt" 2>&1; echo "$2 rc=$?" )
done
