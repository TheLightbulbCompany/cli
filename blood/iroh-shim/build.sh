#!/bin/sh
# Builds the transport's static library into ../vendor/lib, where package.blood looks for it.
set -e
cd "$(dirname "$0")"
MACOSX_DEPLOYMENT_TARGET=15.0 cargo build --release --locked -j "${JOBS:-4}"
mkdir -p ../vendor/lib
cp "${CARGO_TARGET_DIR:-target}/release/liblightbulb_iroh.a" ../vendor/lib/
