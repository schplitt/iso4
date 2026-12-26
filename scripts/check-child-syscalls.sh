#!/usr/bin/env bash
# Runs the TS test suite with every iso4-v8 child under strace, prints the
# syscalls each sandboxed child made after its sandbox line, and fails when
# the suite failed, a thread started before the file rules, the seccomp filter
# blocked one, a file open was refused, or a child opened /dev/urandom. Linux only; needs strace and a built binary.
set -euo pipefail

case "$(uname -m)" in
  x86_64) bin=packages/iso4-v8-linux-x64-gnu/bin/iso4-v8 ;;
  aarch64) bin=packages/iso4-v8-linux-arm64-gnu/bin/iso4-v8 ;;
  *) echo "unsupported machine $(uname -m)" >&2; exit 1 ;;
esac
strace=$(command -v strace)
setpriv=$(command -v setpriv)
mktemp=$(command -v mktemp)
traces=${ISO4_TRACE_DIR:-$(mktemp -d)}
mkdir -p "$traces"

# Refused opens that are known and harmless: glibc's pthread_getattr_np on
# the main thread reads it once per child.
accepted_denials='^/proc/self/maps$'

mv "$bin" "$bin.real"
trap 'mv "$bin.real" "$bin"' EXIT
# The child gets no PATH (fixed environment list), so every path is absolute.
# -I1 lets the host's SIGTERM end strace; pdeathsig then ends the child.
cat > "$bin" <<EOF
#!/bin/sh
exec $strace -f -qq -I1 -s 128 -o "\$($mktemp "$traces/child.XXXXXXXX")" $setpriv --pdeathsig TERM "$PWD/$bin.real" "\$@"
EOF
chmod +x "$bin"

# A failing suite fails the script, after the scans below have printed.
suite=0
# Tells the tests that strace stands before the child's own process.
ISO4_TRACED=1 pnpm -r --no-bail --filter="./packages/*" test:run || suite=$?

# Join each child's stderr writes, so a line split across writes still matches.
# No grep -q: an early exit would fail the pipe under pipefail.
sandboxed=0
failed=0
: > "$traces/after-lock.txt"
: > "$traces/after-landlock.txt"
for trace in "$traces"/child.*; do
  grep -oE '^[0-9]+ +write\(2, "[^"]*"' "$trace" | sed -E 's/^[0-9]+ +write\(2, "//; s/"$//' | tr -d '\n' \
    | grep -E '\[iso4-v8\] sandbox landlock=abi[0-9]+ seccomp=on\\n' > /dev/null || continue
  sandboxed=$((sandboxed + 1))
  # Without the lock call the scan below sees nothing and would pass.
  grep 'landlock_restrict_self(' "$trace" > /dev/null || {
    echo "$trace: sandboxed child with no landlock_restrict_self( line; strace too old or its format changed" >&2
    exit 1
  }
  # A thread made before the file rules is not covered by them (main.rs order).
  early=$(sed -n '1,/landlock_restrict_self(/p' "$trace" | grep -E ' (clone3?\(|<\.\.\. clone3? resumed>)' || true)
  if [ -n "$early" ]; then
    echo "$trace: a thread started before landlock_restrict_self:" >&2
    echo "$early" >&2
    failed=1
  fi
  sed -n '/write(2, "\[iso4-v8\] sandbox landlock=abi/,$p' "$trace" >> "$traces/after-lock.txt"
  # The file rules apply here, well before the sandbox line.
  sed -n '/landlock_restrict_self(/,$p' "$trace" >> "$traces/after-landlock.txt"
done
echo "children with the sandbox on: $sandboxed"
[ "$sandboxed" -gt 0 ] || { echo "no child turned its sandbox on" >&2; exit 1; }

echo "syscalls after the sandbox line:"
{ grep -oE '^[0-9]+ +([a-z0-9_]+)\(|<\.\.\. [a-z0-9_]+ resumed>' "$traces/after-lock.txt" || true; } \
  | sed -E 's/^[0-9]+ +//; s/\($//; s/^<\.\.\. //; s/ resumed>$//' | sort | uniq -c | sort -rn

if grep -h 'si_code=SYS_SECCOMP' "$traces"/child.*; then
  echo "the seccomp filter blocked the syscalls above (si_syscall); add them to crates/server/src/hardening.rs or fix the caller" >&2
  failed=1
fi

# An unlisted madvise advice gets EINVAL without a trap; shown, not failed.
einval=$(awk '
  match($0, /^[0-9]+ +madvise\([^,]*, *[^,]*, *[^ )<]+/) {
    n = split(substr($0, RSTART, RLENGTH), part, / *, */)
    if ($0 ~ /<unfinished \.\.\.>$/) { pending[$1] = part[n]; next }
    if ($0 ~ /= -1 EINVAL/) print part[n]
    next
  }
  $0 ~ /^[0-9]+ +<\.\.\. madvise resumed>/ {
    if ($0 ~ /= -1 EINVAL/ && ($1 in pending)) print pending[$1]
    delete pending[$1]
  }
' "$traces/after-lock.txt" | sort | uniq -c | sort -rn)
echo "madvise EINVAL after the sandbox line, by advice:"
echo "${einval:-      none}"

# Opens refused with EACCES after the file rules; strace splits a call
# another thread interrupts into "<unfinished ...>" and "resumed" lines.
denied=$(awk '
  match($0, /^[0-9]+ +(open|openat)\([^"]*"[^"]*"/) {
    split(substr($0, RSTART, RLENGTH), part, "\"")
    if ($0 ~ /<unfinished \.\.\.>$/) { pending[$1] = part[2]; next }
    if ($0 ~ /= -1 EACCES/) print part[2]
    next
  }
  $0 ~ /^[0-9]+ +<\.\.\. (open|openat) resumed>/ {
    if ($0 ~ /= -1 EACCES/ && ($1 in pending)) print pending[$1]
    delete pending[$1]
  }
' "$traces/after-landlock.txt" | sort | uniq -c)
if [ -n "$denied" ]; then
  echo "opens refused after the file rules:"
  echo "$denied"
  unexpected=$(echo "$denied" | awk '{ print $2 }' | grep -vE "$accepted_denials" || true)
  if [ -n "$unexpected" ]; then
    echo "the file rules refused these opens; allow them in crates/server/src/hardening.rs or fix the caller:" >&2
    echo "$unexpected" >&2
    failed=1
  fi
fi

if grep -l '"/dev/urandom"' "$traces"/child.*; then
  echo "the children above opened /dev/urandom; V8's entropy source must be getrandom" >&2
  failed=1
fi

if [ "$suite" -ne 0 ]; then
  echo "the test suite failed under strace (exit $suite)" >&2
  failed=1
fi

[ "$failed" -eq 0 ] || exit 1
echo "no blocked syscall, refused open, or /dev/urandom"
