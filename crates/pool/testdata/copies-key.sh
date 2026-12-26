#!/bin/sh
# Copies the key file next to the socket ($2), then `--key` ($8), to the crash file.
{
  cat "${2%/sock}/key"
  printf %s "$8"
} >"${2%/sock}/crash"
exit 3
