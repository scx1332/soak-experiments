#!/usr/bin/env bash
# Builds the loader against another golemdb commit, without touching this
# checkout, so that the same generator can be run on several versions.
#   ./build-against.sh <full commit hash> [golemdb git url]
# LIBMDBX=0.6.6 is needed for commits before af81d0e: the loader must pin the
# same libmdbx as golemdb.
# The binary is written to bin/golemdb-soak-<first 12 of the hash>.
set -euo pipefail
cd "$(dirname "$0")"
rev=${1:?usage: build-against.sh <full commit hash> [golemdb git url]}
url=${2:-https://github.com/scx1332/golemdb}
[[ $rev =~ ^[0-9a-f]{40}$ ]] || { echo "give the full 40-digit commit hash" >&2; exit 1; }
work=$(mktemp -d)
trap 'rm -rf "$work"' EXIT
cp -r Cargo.toml Cargo.lock build.rs rust-toolchain.toml soak-small.toml src "$work"
sed -i -E "s#^(golemdb-[a-z-]+ = ).*#\1{ git = \"$url\", rev = \"$rev\" }#" "$work/Cargo.toml"
if [[ -n ${LIBMDBX:-} ]]; then sed -i -E "s/^libmdbx = .*/libmdbx = \"=$LIBMDBX\"/" "$work/Cargo.toml"; fi
# A shared target directory: dependencies are compiled once.
CARGO_TARGET_DIR=$PWD/target/against cargo build --release --manifest-path "$work/Cargo.toml"
mkdir -p bin
out=bin/golemdb-soak-${rev:0:12}
cp target/against/release/golemdb-soak "$out"
echo "built $out"
