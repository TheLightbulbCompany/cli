#!/bin/sh
# release.sh OUT: the build people get (mode.blood says what differs). Never run it against a temporary
# home: like the Rust release, it keeps its key in the login keychain.
cd "$(dirname "$0")" && [ -n "$1" ] || exit 1
trap "sed -i '' 's/DEBUG: bool = false/DEBUG: bool = true/' mode.blood" EXIT
sed -i '' 's/DEBUG: bool = true/DEBUG: bool = false/' mode.blood
"${BLOOD:-$HOME/.blood/bin/blood}" build --release --opt z -o "$1"
[ "$(uname)" = Darwin ] && strip "$1" || true
