#!/bin/sh
# Builds bloodline on Linux, for this computer's processor: out/bloodline, the test build, or with `release`
# out-release/bloodline, what people get. Static (musl) and for any x86-64 or ARM64, as the Rust releases are.
# Needs Blood, clang with lld, Rust, and musl-tools.
set -eu
cd "$(dirname "$0")"
export BLOOD="${BLOOD:-$HOME/.blood/bin/blood}"
arch=$(uname -m)
export TARGET="$arch-unknown-linux-musl" BLOOD_CPU=generic
rustup target add "$TARGET"
(cd iroh-shim && cargo build --release --locked --target "$TARGET")
mkdir -p vendor/lib out out-release
cp "${CARGO_TARGET_DIR:-iroh-shim/target}/$TARGET/release/liblightbulb_iroh.a" vendor/lib/
# What Rust's panics need; Rust's own copy, made for musl.
cp "$(rustc --print sysroot)/lib/rustlib/$TARGET/lib/self-contained/libunwind.a" vendor/lib/
"$BLOOD" pkg fetch
if [ "${1:-}" = release ]; then out=out-release/bloodline; ./release.sh "$out"
else out=out/bloodline; "$BLOOD" build --release --opt z --target "$TARGET" -o "$out"; fi
if readelf -l "$out" | grep -q INTERP; then echo "build-linux.sh: $out is not static" >&2; exit 1; fi
ls -l "$out"
