#!/bin/bash
# Builds every misuse case on its own. A case file says what it EXPECTS on its first line:
#   // EXPECT: COMPILER E0xxx      the compiler refuses it with that error code
#   // EXPECT: COMPILER msg        refused with a message that has no error code (a derive's, or rustc's)
#   // EXPECT: RUNTIME             it builds and the library refuses or behaves at run time
#   // EXPECT: SILENT <severity>   it builds, runs and is silently allowed (accepted, with the reason in the file)
# A COMPILER case also says, on its second line, a fragment the compiler's error must contain (`// ERR: fragment`),
# so a case cannot "pass" by failing to build for an unrelated reason (a missing import, a typo).
# The runner records what ACTUALLY happened and whether it matches. NOTE: rustdoc's `compile_fail,E0xxx` does not
# check the code on stable Rust, which is why this runner exists: it reads the real error code from the build.
cd "$(dirname "$0")"
export CARGO_TARGET_DIR="${CARGO_TARGET_DIR:-$(cd .. && pwd)/../target-misuse}"
# The results are printed, not committed: they are this run's output, and a committed copy only goes stale.
res="$CARGO_TARGET_DIR/misuse-results"; mkdir -p "$res"
out=$res/results.tsv; : > $out; : > $res/results.log
# CASES narrows the run to a glob (the mutation sweep runs only the q cases against a mutation that names them); unset, every case runs.
for f in ${CASES:-examples/*.rs}; do
  n=$(basename $f .rs)
  want=$(head -1 $f | sed -n 's#^// EXPECT: ##p')
  want_err=$(sed -n 's#^// ERR: ##p' $f | head -1)
  if cargo build --offline --example $n >build.$$ 2>&1; then
    run=$(cargo run --offline -q --example $n 2>run.err); rc=$?
    verdict=$(echo "$run" | grep '^VERDICT=' | head -1)
    [ -z "$verdict" ] && verdict="VERDICT=NONE rc=$rc"
    case "$verdict" in
      VERDICT=RUNTIME*) got="RUNTIME" ;;
      VERDICT=SILENT\ SEV=*) got="SILENT $(echo "$verdict" | sed -E 's/VERDICT=SILENT SEV=([a-z-]+).*/\1/')" ;;
      *) got="NONE" ;;
    esac
    detail=$(echo "$verdict" | cut -d'|' -f2- | cut -c1-200)
    { echo "=== $n (rc=$rc)"; echo "$run"; head -3 run.err; } >> $res/results.log
  else
    code=$(grep -oE '^error\[E[0-9]+\]' build.$$ | head -1 | grep -oE 'E[0-9]+')
    if [ -n "$code" ]; then got="COMPILER $code"; else got="COMPILER msg"; fi
    detail=$(grep -E '^error' build.$$ | head -1 | cut -c1-200)
    { echo "=== $n (compile error)"; grep -E '^error' build.$$ | head -3; } >> $res/results.log
  fi
  if [ "$got" = "$want" ]; then ok=ok; else ok="MISMATCH(expected: $want)"; fi
  if [ "$ok" = ok ] && [ -n "$want_err" ] && ! grep -qF -- "$want_err" build.$$; then ok="MISMATCH(error lacks: $want_err)"; fi
  if [ "$ok" = ok ] && [ "${want%% *}" = COMPILER ] && [ -z "$want_err" ]; then ok="MISMATCH(a COMPILER case needs an // ERR: line)"; fi
  printf "%s\t%s\t%s\t%s\n" "$n" "$got" "$ok" "$detail" >> $out
done
# A build-graph pair: the same example run without and with a feature some OTHER crate could turn on (cargo unifies features), which must print the same
# lines. A divergence is a MISMATCH row of pairs.tsv, counted below; it is not a log line to be missed.
pairs=$res/pairs.tsv; : > $pairs
in_run() { case " ${CASES:-$(echo examples/*.rs)} " in *" examples/$1.rs "*) return 0;; esac; return 1; }
pair() {
  name=$1; feature=$2; prefix=$3
  in_run $name || return 0
  without=$(cargo run --offline -q --example $name 2>/dev/null | grep "^$prefix")
  with=$(cargo run --offline -q --features $feature --example $name 2>/dev/null | grep "^$prefix")
  if [ -n "$without" ] && [ "$without" = "$with" ]; then ok=ok; else ok="MISMATCH(lines differ or are missing)"; fi
  printf "%s\t%s\t%s\t%s\n" "$name" "+$feature" "$ok" "$(echo "$without" | wc -l | tr -d ' ') lines compared" >> $pairs
}
pair c58_digest_preserve_order preserve_order DIGEST=
pair q10_a_json_number_digests_the_same_with_and_without_arbitrary_precision arbitrary_precision NUMBER
pair r12_an_enum_can_be_a_field_of_a_question medium_variant HIGH=
# c56: same answerer, three processes: one digest
d=1; in_run c56_digest_hashmap_nondeterminism && d=$(for i in 1 2 3; do cargo run --offline -q --example c56_digest_hashmap_nondeterminism 2>/dev/null | grep -o 'digest a: .*' ; done | sort -u | wc -l | tr -d ' ')
if [ "$d" = 1 ]; then ok=ok; else ok="MISMATCH($d digests)"; fi
in_run c56_digest_hashmap_nondeterminism && printf "c56_digest_hashmap_nondeterminism\t3 processes\t%s\t%s distinct digests\n" "$ok" "$d" >> $pairs
rm -f build.$$ run.err
sort $out -o $out
cat $out | awk -F'\t' '{print $1"\t"$2"\t"$3}'
cat $pairs | awk -F'\t' '{print $1"\t"$2"\t"$3}'
echo; n=$(cat $out $pairs | grep -c MISMATCH); echo "mismatches: $n"; [ "$n" -eq 0 ]
