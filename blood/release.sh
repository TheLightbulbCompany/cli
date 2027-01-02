#!/bin/sh
# release.sh OUT: the Mac or Linux (`build-linux.sh`) build people get (mode.blood says what differs). It leaves no OUT unless the finished program
# is one. Never run it against a temporary home: like the Rust release, it keeps its key in the login keychain.
set -eu
[ $# = 1 ] || { echo "usage: release.sh OUT" >&2; exit 2; }
case $1 in /*) out=$1 ;; *) out=$PWD/$1 ;; esac
cd "$(dirname "$0")"
rm -f "$out"
mkdir -p "$(dirname "$out")"
# Built from a copy: a test run beside it never sees the release's mode.blood.
copy=$(mktemp -d)
trap 'rm -rf "$copy"' EXIT
rsync -a --exclude iroh-shim --exclude out --exclude out-release ./ "$copy/"
sed 's/DEBUG: bool = true/DEBUG: bool = false/' mode.blood > "$copy/mode.blood"
if cmp -s mode.blood "$copy/mode.blood"; then echo 'release.sh: mode.blood does not say "DEBUG: bool = true"' >&2; exit 1; fi
(cd "$copy" && "${BLOOD:-$HOME/.blood/bin/blood}" build --release --opt z ${TARGET:+--target "$TARGET"} -o "$copy/bloodline")
strip "$copy/bloodline"
said=$("$copy/bloodline" --version 2>&1)
case $said in
  *"TEST BUILD"*) echo "release.sh: this is a test build: $said" >&2; exit 1 ;;
  "bloodline "[0-9]*) mv "$copy/bloodline" "$out"; echo "RELEASE build: $said" ;;
  *) echo "release.sh: the program does not run: $said" >&2; exit 1 ;;
esac
