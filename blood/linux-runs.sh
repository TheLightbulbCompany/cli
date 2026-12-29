#!/bin/sh
# Where bloodline must run, for `blood-linux.yml`: distributions old and without glibc, the oldest processor of each
# kind, and a computer whose only way out is an HTTP proxy. Needs Docker, qemu-user, iptables and `build-linux.sh`'s
# two programs.
set -eu
cd "$(dirname "$0")/.."
free=$PWD/blood/out-release/bloodline
for image in alpine:3 centos:7 debian:9; do
  echo "$image: $(docker run --rm -v "$free:/b:ro" "$image" /b --version)"
done

case $(uname -m) in x86_64) cpu='qemu-x86_64 -cpu qemu64' ;; *) cpu='qemu-aarch64 -cpu cortex-a53' ;; esac
home=$(mktemp -d)
export HOME="$home" LIGHTBULB_CONNECT_HOME="$home/state" LIGHTBULB_CONNECT_DEBUG_NO_DEFAULT_RELAYS=1
mkdir "$home/state"
echo 'lan = false' > "$home/state/config.toml"
$cpu blood/out/bloodline daemon > "$home/log" 2>&1 &
i=0
until said=$($cpu blood/out/bloodline sessions 2>&1) && [ -S "$home/state/sock" ]; do
  i=$((i + 1))
  [ $i -lt 60 ] || { echo "no service on '$cpu': $said"; cat "$home/log"; exit 1; }
  sleep 1
done
kill $!
echo "$cpu: $said"
