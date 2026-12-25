#!/bin/sh
# Test and build a release for Windows and Linux, on Windows with Git Bash and WSL.
#   sh scripts/check-release.sh
set -eu
cd "$(dirname "$0")/.."
linux=x86_64-unknown-linux-musl

cargo fmt --check
cargo clippy --release --all-targets -- -D warnings

echo "== Windows"
cargo test --release

echo "== Linux: built here, tested in WSL"
cargo test --release --no-run --target $linux
MSYS_NO_PATHCONV=1 wsl.exe -d "${WSL_DISTRO:-Ubuntu}" --cd "$(pwd -W)" --exec sh scripts/test-linux.sh

mkdir -p dist
cp target/release/syrinx.exe dist/syrinx-windows-x86_64.exe
cp target/$linux/release/syrinx dist/syrinx-linux-x86_64
ls -l dist
dist/syrinx-windows-x86_64.exe --version
