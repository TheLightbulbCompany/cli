#!/bin/sh
# package.sh SYSTEM PROGRAM VERSION: the release files of one Mac or Linux build, written to the current folder.
#   package.sh macos-arm64 blood/out-release/bloodline 0.12.0
# PROGRAM is what release.sh made. It goes out twice, the same bytes: as `bloodline` in bloodline-SYSTEM.tar.gz and
# as `lightbulb` in lightbulb-SYSTEM.tar.gz, which is the file an installed Rust `lightbulb` (0.11.3 and before),
# install.sh, npm and Homebrew ask for. Each has its `.sha256`. Stops unless both names say VERSION.
set -eu
[ $# = 3 ] || { echo "usage: package.sh SYSTEM PROGRAM VERSION" >&2; exit 2; }
system=$1 program=$2 version=$3
if command -v shasum >/dev/null; then sum="shasum -a 256"; else sum=sha256sum; fi
tmp=$(mktemp -d)
trap 'rm -rf "$tmp"' EXIT
for name in bloodline lightbulb; do
  cp "$program" "$tmp/$name"
  said=$("$tmp/$name" --version 2>&1) || true
  [ "$said" = "$name $version" ] || { echo "package.sh: as $name it says '$said', not '$name $version'" >&2; exit 1; }
  asset=$name-$system.tar.gz
  # COPYFILE_DISABLE: a Mac's tar adds no `._` files.
  COPYFILE_DISABLE=1 tar -czf "$asset" -C "$tmp" "$name"
  [ "$(tar -tzf "$asset")" = "$name" ] || { echo "package.sh: $asset holds more than $name" >&2; exit 1; }
  $sum "$asset" > "$asset.sha256"
  echo "$asset: $said"
done
