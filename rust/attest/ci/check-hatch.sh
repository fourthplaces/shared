#!/bin/bash
# Fails the build when hand-written source reaches through the one escape hatch.
#
# What `attest` cannot stop in Rust is a determined caller naming another crate or hand-implementing a sealed trait.
# Both go through one doc-hidden module, `__private`. This is a TEXT scan, best effort: it catches the literal forms and
# the accident, not a source file a build script assembles at build time. A build script that writes `.rs` is read by a
# person, like `unsafe`: that is a review rule, not a scan.
#   1. `__private` in any .rs file outside this crate's own `src/` and `derive/src/` (the derives' generated code and
#      the `crate_name!` macro are expanded, never written, so they do not appear in source).
#   2. a `pub` const, static or function that hands out a `CrateName` (`pub const CRATE: CrateName = crate_name!();`):
#      `CrateName` is `Copy`, so every dependent crate could then speak as this one. Write it private; a kit takes a
#      `CrateName` parameter instead. (A text scan: a `pub use` of a private const through a wrapper type is not seen.)
#
# A kind (the name a question derives) is written once, starting with its owner's name. Two kinds in one module do not
# compile; across modules and crates nothing can see a clash, so a reviewer reads a new kind against the tree.
#
# usage:  ci/check-hatch.sh <dir>...          (default: the repo's `modules/` next to this crate)
set -u
home="$(cd "$(dirname "$0")/.." && pwd)"
roots=()
for r in "$@"; do roots+=("$(cd "$r" && pwd)"); done
[ ${#roots[@]} -eq 0 ] && roots=("$(cd "$home/.." && pwd)")
status=0

# every .rs under the roots, minus the hatch's own home and build output
files=$(find "${roots[@]}" -name '*.rs' -not -path '*/target*/*' -not -path "$home/src/*" -not -path "$home/derive/src/*" 2>/dev/null)

hits=$(echo "$files" | xargs grep -Hn '__private' 2>/dev/null)
if [ -n "$hits" ]; then
  echo "FAIL: the escape hatch (__private) is written in source. It exists for the derives; a person using it can forge provenance:"
  echo "$hits" | sed 's/^/  /'
  status=1
fi

# a pub item of type `CrateName`, or a pub function returning one; a parameter of that type is the safe way to share it
pubs=$(echo "$files" | xargs grep -HnE 'pub(\([a-z]+\))?[[:space:]]+(const|static)[[:space:]]+[A-Za-z_0-9]+[[:space:]]*:[[:space:]]*([A-Za-z_:]*::)?CrateName\b|pub(\([a-z]+\))?[[:space:]]+(const[[:space:]]+)?fn[[:space:]].*->[[:space:]]*([A-Za-z_:]*::)?CrateName\b' 2>/dev/null)
if [ -n "$pubs" ]; then
  echo "FAIL: a public item hands out a CrateName, so any crate that depends on this one can speak as it (CrateName is Copy). Keep it private and pass a CrateName as a parameter instead:"
  echo "$pubs" | sed 's/^/  /'
  status=1
fi

[ $status -eq 0 ] && echo "ok: no hand-written use of the escape hatch under: ${roots[*]} (a text scan)"
exit $status
