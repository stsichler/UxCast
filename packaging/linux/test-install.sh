#!/bin/sh
# Install the package in a fresh container of a distribution, and capture and encode
# a test pattern there.
# Usage: docker run --rm -v DIR:/packages:ro -v "$PWD/packaging/linux:/test:ro" IMAGE /test/test-install.sh
set -eu
. /etc/os-release
log=/tmp/install.log
{
    if command -v apt-get; then
        apt-get update && DEBIAN_FRONTEND=noninteractive apt-get install -y /packages/*.deb
    elif command -v zypper; then
        zypper -n --no-gpg-checks install --allow-unsigned-rpm --recommends /packages/*.rpm
    else
        dnf -y --nogpgcheck install /packages/*.rpm
    fi
} >$log 2>&1 || { tail -30 $log; echo "FAIL $PRETTY_NAME: cannot install"; exit 1; }
uxcast --version
if uxcast capture -t 2 --video test --audio test >/tmp/capture.log 2>&1; then
    grep -E '^(video|audio):' /tmp/capture.log
    echo "ok: $PRETTY_NAME"
elif [ "$ID" = almalinux ] && grep -q 'encoder' /tmp/capture.log; then
    # No encoder in software there, only those of graphics cards
    echo "ok: $PRETTY_NAME, without encoder"
else
    cat /tmp/capture.log
    echo "FAIL $PRETTY_NAME: cannot capture"
    exit 1
fi
