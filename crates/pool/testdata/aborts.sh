#!/bin/sh
# Runs until SIGABRT, then leaves a line in the crash file next to the socket ($2).
trap 'echo aborted > "${2%/sock}/crash"; exit 5' ABRT
while :; do sleep 0.05; done
