#!/usr/bin/env bash
# Every named test 20 times; the last lines say how often each passed.
ROUNDS=${ROUNDS:-20}
root=$PWD
out=$(mktemp -d)
bad=0
repeat() { # name, line that proves the test ran, command...
  local name=$1 proof=$2 ok=0
  shift 2
  for i in $(seq "$ROUNDS"); do
    if "$@" > "$out/log" 2>&1 && grep -qE "$proof" "$out/log"; then
      ok=$((ok + 1))
    else
      echo "--- $name, round $i failed"
      grep -vE '^\[iso4' "$out/log" | tail -n 40
    fi
  done
  echo "RESULT $name: $ok of $ROUNDS" | tee -a "$out/results"
}
rust() { cargo test --manifest-path "$root/crates/Cargo.toml" -p "$1" "${@:3}" -- "$2"; }
ts() { (cd "$root/packages/iso4-sandbox" && NO_COLOR=1 pnpm exec vitest run "$1" -t "$2"); }

repeat 'outbox: full socket' '1 passed' rust iso4-server outbox::tests::a_started_never_waits_for_a_full_socket --bin iso4-v8
repeat 'outbox: draining socket' '1 passed' rust iso4-server outbox::tests::a_draining_socket_takes_a_whole_started_without_a_wait --bin iso4-v8
repeat 'pool: too many standstills' '1 passed' rust iso4-pool slot::tests::after_too_many_standstills_a_child_counts_as_one_that_never_answers --lib
repeat 'started: never sent (teardown, desync)' 'Tests +2 passed' ts tests/started.test.ts 'a run never sent before'
repeat 'large-values: dispose()' 'Tests +1 passed' ts tests/large-values.test.ts 'with half-sent values settles every run'
repeat 'large-values: memory, cache off' 'Tests +1 passed' ts tests/large-values.test.ts 'aborted arguments leave no memory behind'
grep -v ': '"$ROUNDS of $ROUNDS"'$' "$out/results" && bad=1

# For comparison, with Apple's cache on as before; it decides nothing here.
sed -i.bak 's/MallocLargeCache=0 exec/exec/' packages/iso4-sandbox/tests/large-values.test.ts
repeat 'comparison: memory, cache on' 'Tests +1 passed' ts tests/large-values.test.ts 'aborted arguments leave no memory behind'
mv packages/iso4-sandbox/tests/large-values.test.ts.bak packages/iso4-sandbox/tests/large-values.test.ts

echo; cat "$out/results"
exit $bad
