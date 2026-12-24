#!/bin/sh
# Install the packages in a fresh container of a distribution, capture and encode a test
# pattern there, and start the window as far as that goes without a screen.
# Usage: docker run --rm -v DIR:/packages:ro -v "$PWD/packaging/linux:/test:ro" IMAGE /test/test-install.sh
set -eu
. /etc/os-release
VERSION_ID=${VERSION_ID:-}
log=/tmp/install.log

# Usage: install NAME, for /packages/NAME-VERSION...
install() {
    if command -v apt-get >/dev/null; then
        apt-get update && DEBIAN_FRONTEND=noninteractive apt-get install -y /packages/"$1"_[0-9]*.deb
    elif command -v zypper >/dev/null; then
        zypper -n --no-gpg-checks install --allow-unsigned-rpm --recommends /packages/"$1"-[0-9]*.rpm
    else
        dnf -y --nogpgcheck install /packages/"$1"-[0-9]*.rpm
    fi >$log 2>&1 || { tail -30 $log; echo "FAIL $PRETTY_NAME: cannot install $1"; exit 1; }
}

install uxcast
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
if [ "$ID $VERSION_ID" = "debian 12" ]; then
    echo "   no window: libadwaita is too old"
else
    install uxcast-gui
    uxcast-gui --help >/dev/null || { echo "FAIL $PRETTY_NAME: the window does not start"; exit 1; }
    echo "   window installed"
fi
