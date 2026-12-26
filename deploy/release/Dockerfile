# Tests Syrinx and builds the programs of a release, for Linux and Windows. Used by
# .gitea/workflows/release.yaml. By hand, in a clean checkout of the tag:
#   docker buildx build -f deploy/release/Dockerfile --output type=local,dest=dist .
#
# The Windows program is built here but can't be tested here: scripts/check-release.sh does that.
FROM rust:1.100-slim-trixie AS build
RUN apt-get update \
 && apt-get install -y --no-install-recommends ffmpeg gcc-mingw-w64-x86-64 git \
 && rm -rf /var/lib/apt/lists/* \
 && rustup target add x86_64-unknown-linux-musl x86_64-pc-windows-gnu \
 && useradd --create-home builder \
 && install -d -o builder /src
# Not as root, because root may read and write everything, which some tests check.
USER builder
WORKDIR /src
COPY --chown=builder . .
RUN cargo test --release --locked --target x86_64-unknown-linux-musl
# Without a time in the Windows program, building a tag again gives the same files.
ENV CARGO_TARGET_X86_64_PC_WINDOWS_GNU_RUSTFLAGS="-C link-arg=-Wl,--no-insert-timestamp"
RUN cargo build --release --locked --target x86_64-unknown-linux-musl \
 && cargo build --release --locked --target x86_64-pc-windows-gnu
# build.rs adds the commit to the version of anything but a clean build of the tagged commit.
RUN set -eu; \
    want="syrinx $(sed -n 's/^version = "\(.*\)"$/\1/p' Cargo.toml | head -n 1)"; \
    got="$(target/x86_64-unknown-linux-musl/release/syrinx --version)"; \
    if [ "$got" != "$want" ]; then echo "This build calls itself '$got', not '$want'" >&2; exit 1; fi

FROM scratch
COPY --from=build /src/target/x86_64-unknown-linux-musl/release/syrinx /syrinx-linux-x86_64
COPY --from=build /src/target/x86_64-pc-windows-gnu/release/syrinx.exe /syrinx-windows-x86_64.exe
