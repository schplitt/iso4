#!/bin/sh
# The real binary, which sends its stats so often that it soon hangs up on a
# supervisor that reads nothing. The last --tick-ms counts.
exec "$ISO4_TEST_BINARY" "$@" --tick-ms 5
