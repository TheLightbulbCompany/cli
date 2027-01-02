#!/bin/sh
# keychain-test.sh: the Keychain path of identity.blood, against a keychain file made here and deleted
# after. Its own HOME, so that this account's keychain list stays as it is; that is checked too.
cd "$(dirname "$0")" || exit 1
T=$PWD/vendor/test-keychain
before=$(security list-keychains; security default-keychain)
mkdir -p "$T/home/Library/Preferences" "$T/home/Library/Keychains"
end() { HOME=$T/home security delete-keychain "$T/test.keychain" 2>/dev/null; rm -r "$PWD/vendor/test-keychain"; }
trap end EXIT
HOME=$T/home security create-keychain -p "" "$T/test.keychain" || exit 1
touch "$T/on"
B=${BLOOD:-$HOME/.blood/bin/blood}
"$B" test 2>&1 | tail -6
[ "$before" = "$(security list-keychains; security default-keychain)" ] && echo "the account's keychain list is unchanged"
