#!/usr/bin/env bash
# Builds bin/golemdb-soak-arm64 on an x86-64 machine with Docker.
set -euo pipefail
cd "$(dirname "$0")"
docker build -q -t soak-cross-arm64 - < Dockerfile.arm64
mkdir -p target/arm64/cargo bin
docker run --rm -u "$(id -u):$(id -g)" -v "$PWD:/src:ro" -v "$PWD/target/arm64:/target" \
  -e CARGO_HOME=/target/cargo -e CARGO_TARGET_DIR=/target -e HOME=/tmp -w /src soak-cross-arm64 \
  sh -c 'RUSTUP_TOOLCHAIN=$(rustup toolchain list | head -1 | cut -d" " -f1) \
         cargo build --release --locked --target aarch64-unknown-linux-gnu'
cp target/arm64/aarch64-unknown-linux-gnu/release/golemdb-soak bin/golemdb-soak-arm64
echo "built bin/golemdb-soak-arm64"
