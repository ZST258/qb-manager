#!/bin/sh
set -eu
# Build on the deployment host (or an identical CPU) for maximum performance.
RUSTFLAGS="${RUSTFLAGS:-} -C target-cpu=native" cargo build --release
