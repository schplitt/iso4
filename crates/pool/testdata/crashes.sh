#!/bin/sh
# $2 is the socket path. The line is longer than the pool reads.
{
  printf 'fatal cause=test\n\377'
  printf 'x%.0s' 1 2 3 4 5 6 7 8 9 10 11 12 13 14 15 16 17 18 19 20 21 22 23 24 25 26 27 28 29 30 31 32
  printf '%2000s' ''
} >"${2%/sock}/crash"
exit 3
