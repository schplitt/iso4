#!/bin/sh
# Notes its arguments next to the pool directory's children, then ends.
echo "$@" > "${2%/*/sock}/arguments"
exit 4
