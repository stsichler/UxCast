#!/usr/bin/env bash
# Run test-install.sh for all supported distributions, several at the same time.
# Usage: packaging/linux/test-all.sh PACKAGES    (needs docker and Xvfb)
set -euo pipefail

export packages=${1:?usage: $0 PACKAGES}
packages=$(realpath "$packages")
images=(debian:12 debian:13 ubuntu:24.04 ubuntu:26.04 fedora:latest almalinux:10
    opensuse/leap:16.0 opensuse/tumbleweed)

cd "$(dirname "$0")"
logs=$(mktemp -d)
export logs
Xvfb :7 -ac -screen 0 1024x768x24 &
xvfb=$!
trap 'kill $xvfb; rm -rf "$logs"' EXIT

run() {
    log=$logs/${1//[:\/]/-}
    docker run --rm -v "$packages:/packages:ro" -v "$PWD:/test:ro" \
        -v /tmp/.X11-unix:/tmp/.X11-unix -e DISPLAY=:7 "$1" /test/test-install.sh >"$log" 2>&1 ||
        echo "$1" >>"$logs/failed"
    # In one go, so that the outputs do not mix
    printf '::group::%s\n%s\n::endgroup::\n' "$1" "$(cat "$log")"
}
export -f run
printf '%s\0' "${images[@]}" | xargs -0 -P 4 -I{} bash -c 'run "$1"' _ {}

[ ! -e "$logs/failed" ] || { echo "::error::failed: $(paste -sd ' ' "$logs/failed")"; exit 1; }
