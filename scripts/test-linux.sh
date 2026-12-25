#!/bin/sh
# Run the Linux tests that check-release.sh built, on a machine that needs no Rust.
# They run from a Linux folder: locks and permissions don't work the same on a Windows drive.
set -eu
cd "$(dirname "$0")/../target/x86_64-unknown-linux-musl/release"
out=$(mktemp -d)
trap 'rm -rf "${out:?}"' EXIT
mkdir "$out/examples"
cp syrinx "$out/"
cp examples/fake-tts-server "$out/examples/"
# The newest of each: older builds may still be there.
for name in syrinx server; do
    for t in $(ls -t build/syrinx/*/out/$name-* | grep -v '\.[a-z]*$'); do
        if "$t" --list 2>/dev/null | grep -q ': test$'; then
            cp "$t" "$out/test-$name"
            break
        fi
    done
done
cd "$out"
chmod u+x syrinx examples/fake-tts-server test-*
SYRINX_PROGRAM="$out/syrinx" ./test-syrinx
SYRINX_PROGRAM="$out/syrinx" ./test-server
