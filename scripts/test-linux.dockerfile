# Where check-release.sh runs the Linux tests.
FROM debian:trixie-slim
RUN apt-get update \
 && apt-get install -y --no-install-recommends ffmpeg \
 && rm -rf /var/lib/apt/lists/* \
 && useradd --create-home tester
# Not as root, because root may read and write everything, which some tests check.
USER tester
WORKDIR /home/tester
