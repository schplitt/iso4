#!/bin/sh
# Runs until killed, or until a file `exit` is next to the socket ($2).
while [ ! -e "${2%/sock}/exit" ]; do sleep 0.05; done
exit 4
