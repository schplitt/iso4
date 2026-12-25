#!/bin/sh
# Runs until SIGKILL; notes a SIGABRT next to the socket ($2).
trap ': > "${2%/sock}/aborted"' ABRT
while :; do sleep 0.05; done
