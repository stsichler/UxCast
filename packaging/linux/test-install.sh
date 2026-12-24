#!/bin/sh
# Install the packages in a fresh container of a distribution, capture and encode a test
# pattern there, and open the windows. Needs an X server that anyone may use: Xvfb :7 -ac
# Usage: docker run --rm -v DIR:/packages:ro -v "$PWD/packaging/linux:/test:ro" \
#            -v /tmp/.X11-unix:/tmp/.X11-unix -e DISPLAY=:7 IMAGE /test/test-install.sh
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

# Usage: window NAME: install that package, open the window for some seconds, remove it
window() {
    install "$1"
    status=0
    GSK_RENDERER=cairo timeout 5 uxcast-gui >/tmp/window.log 2>&1 || status=$?
    # Ended by timeout: it was open
    [ $status = 124 ] || { cat /tmp/window.log; echo "FAIL $PRETTY_NAME: $1 ends with $status"; exit 1; }
    if command -v apt-get >/dev/null; then
        apt-get remove -y "$1"
    elif command -v zypper >/dev/null; then
        zypper -n remove "$1"
    else
        dnf -y remove "$1"
    fi >$log 2>&1 || { tail -30 $log; echo "FAIL $PRETTY_NAME: cannot remove $1"; exit 1; }
    echo "   window: $1"
}

# The image has no font, unlike any desktop
! command -v zypper >/dev/null || zypper -n install dejavu-fonts >$log 2>&1
window uxcast-gui-slint
if [ "$ID $VERSION_ID" = "debian 12" ]; then
    echo "   not uxcast-gui-gtk: libadwaita is too old"
else
    window uxcast-gui-gtk
fi
