#!/bin/sh
# Run the Linux tests that check-release.sh built and sent, in the folder they are in.
set -eu
chmod u+x syrinx examples/fake-tts-server test-*
export SYRINX_PROGRAM="$PWD/syrinx"
./test-lib
./test-server
