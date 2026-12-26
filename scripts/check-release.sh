#!/bin/sh
# Test and build a release for Windows and Linux, on Windows with Git Bash. The Linux tests run in Docker
# on a Linux machine; LINUX_TEST_SSH is the command that gets there:
#   LINUX_TEST_SSH='ssh me@testing' sh scripts/check-release.sh
set -eu
cd "$(dirname "$0")/.."
linux=x86_64-unknown-linux-musl
: "${LINUX_TEST_SSH:?set it to the ssh command for a Linux machine with Docker}"

cargo fmt --check
cargo clippy --release --all-targets -- -D warnings

echo "== Windows"
cargo test --release

echo "== Linux: built here, tested over there"
out=$(mktemp -d)
trap 'rm -rf "${out:?}"' EXIT
cargo test --release --no-run --target $linux 2>&1 | tee "$out/build.log"
mkdir -p "$out/ship/examples"
cp target/$linux/release/syrinx scripts/test-linux.sh "$out/ship/"
cp target/$linux/release/examples/fake-tts-server "$out/ship/examples/"
# Cargo says which programs hold the tests: "Executable tests\server.rs (target\...)".
for name in lib server; do
    test=$(tr '\\' '/' < "$out/build.log" | sed -n "s|.*Executable .*/$name\.rs (\(.*\))|\1|p")
    cp "$test" "$out/ship/test-$name"
done
$LINUX_TEST_SSH docker build -q -t syrinx-test - < scripts/test-linux.dockerfile
tar -C "$out/ship" -cf - . | $LINUX_TEST_SSH "docker run --rm -i syrinx-test sh -c 'tar xf - && sh test-linux.sh'"

mkdir -p dist
cp target/release/syrinx.exe dist/syrinx-windows-x86_64.exe
cp target/$linux/release/syrinx dist/syrinx-linux-x86_64
ls -l dist
dist/syrinx-windows-x86_64.exe --version
