#!/bin/sh
# Compare the video uxcast sent with what the receiver got.
#
#   scripts/compare-video.sh SENT RECEIVED
#
# SENT: file from `uxcast cast --dump FILE`. RECEIVED: UxPlay's video dump
# (`uxplay -vdmp NAME` writes NAME.h264, also for H.265). Both are decoded
# with ffmpeg; the decoded frames are compared one by one. The last received
# frame is often cut off (UxPlay had not written it out yet) and is ignored.
set -eu
[ $# -eq 2 ] || { echo "usage: $0 SENT RECEIVED" >&2; exit 2; }

frames() {
    ffmpeg -v error -i "$1" -f framemd5 - | grep -v '^#' | awk -F, '{print $NF}'
}

tmp=$(mktemp -d)
trap 'rm -rf "$tmp"' EXIT
frames "$1" > "$tmp/sent"
frames "$2" > "$tmp/recv"
sent=$(wc -l < "$tmp/sent")
recv=$(wc -l < "$tmp/recv")
n=$((recv > 0 ? recv - 1 : 0))
echo "frames: sent $sent, received $recv"
if [ "$n" -eq 0 ]; then
    echo "FAIL: nothing received"
    exit 1
fi
head -n "$n" "$tmp/recv" > "$tmp/recv.head"
if head -n "$n" "$tmp/sent" | cmp -s - "$tmp/recv.head"; then
    echo "OK: first $n received frames decode identically"
else
    echo "FAIL: decoded frames differ"
    exit 1
fi
