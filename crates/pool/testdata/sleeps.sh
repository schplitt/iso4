#!/bin/sh
# Runs until killed, or until a file `exit` is next to the socket ($2); its
# text is the exit code, 4 if it is empty.
while [ ! -e "${2%/sock}/exit" ]; do sleep 0.05; done
read -r code < "${2%/sock}/exit"
exit "${code:-4}"
