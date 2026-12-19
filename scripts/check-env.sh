#!/usr/bin/env bash
# Check the sender host (toolchain, GStreamer) and, optionally, the receiver.
# Usage: scripts/check-env.sh [RECEIVER_HOST]
# Exit code: 0 = all required items present, 1 = something required is missing.
set -u

missing=0
ok()   { printf '  ok      %s\n' "$*"; }
warn() { printf '  warn    %s\n' "$*"; }
fail() { printf '  MISSING %s\n' "$*"; missing=1; }

export PATH="$HOME/.cargo/bin:$PATH"

echo "Tools:"
for t in cargo rustc gst-inspect-1.0 gst-launch-1.0 avahi-browse pkg-config timeout; do
    command -v "$t" >/dev/null && ok "$t" || fail "$t"
done
for t in Xvfb ffprobe; do
    command -v "$t" >/dev/null && ok "$t" || warn "$t (optional, for headless tests)"
done

echo "Libraries (pkg-config):"
for p in gstreamer-1.0 gstreamer-app-1.0 gstreamer-allocators-1.0 gstreamer-video-1.0 gstreamer-audio-1.0; do
    v=$(pkg-config --modversion "$p" 2>/dev/null) && ok "$p $v" || fail "$p"
done

echo "GStreamer elements:"
for e in videotestsrc audiotestsrc ximagesrc pulsesrc videoconvert videoscale videocrop \
         audioconvert audioresample appsink appsrc x264enc avenc_aac; do
    gst-inspect-1.0 --exists "$e" && ok "$e" || fail "$e"
done
for e in pipewiresrc nvh264enc vah264enc vaapih264enc openh264enc avenc_alac fdkaacenc; do
    gst-inspect-1.0 --exists "$e" && ok "$e" || warn "$e (optional)"
done

if [ $# -ge 1 ]; then
    host=$1
    echo "Receiver $host:"
    ping -c1 -W2 "$host" >/dev/null 2>&1 && ok "ping" || fail "ping"
    # avahi-browse -p: fields separated by ';', field 8 = address, 9 = port
    for svc in _airplay._tcp _raop._tcp; do
        line=$(timeout 6 avahi-browse -rtp "$svc" 2>/dev/null \
               | awk -F';' -v h="$host" '$1=="=" && ($8==h || $7==h) {print $4" @ "$8":"$9; exit}')
        [ -n "$line" ] && ok "$svc: $line" || fail "$svc not announced (is uxplay running?)"
    done
fi

exit $missing
