#!/usr/bin/env bash
# Build a Flatpak bundle from the programs in the .deb and .rpm: the runtime brings
# GStreamer with all encoders, so nothing else gets installed on the system. The window
# is the one made with Slint: GTK would need the much larger runtime of GNOME.
# Needs only flatpak, not the SDK.
# Usage: packaging/linux/flatpak.sh UXCAST UXCAST_GUI LICENSES OUTPUT_FOLDER
set -euo pipefail

uxcast=${1:?} gui=${2:?} licenses=${3:?} out=${4:?}
data=$(dirname "$0")/../../data
id=io.github.stsichler.UxCast
runtime=26.08
arch=$(flatpak --default-arch)
version=$(sed -n 's/^version = "\(.*\)"/\1/p' "$data/../Cargo.toml" | head -1)

tmp=$(mktemp -d)
trap 'rm -rf "$tmp"' EXIT
app=$tmp/app share=$tmp/app/files/share
flatpak build-init "$app" $id org.freedesktop.Platform org.freedesktop.Platform $runtime
install -Dm755 -t "$app/files/bin" "$uxcast" "$gui"
install -Dm644 -t "$share/applications" "$data/$id.desktop"
install -Dm644 -t "$share/metainfo" "$data/$id.metainfo.xml"
install -Dm644 "$data/uxcast.svg" "$share/icons/hicolor/scalable/apps/$id.svg"
install -Dm644 -t "$share/licenses/$id" "$licenses"/*

finish=(
    --command=uxcast-gui
    --share=network                             # the receiver
    --share=ipc --socket=x11 --socket=wayland   # the screen, and the window
    --socket=pulseaudio                         # the sound
    --device=all                                # encoders; dri lacks /dev/udmabuf
    --system-talk-name=org.freedesktop.Avahi    # find receivers
    --talk-name=org.kde.StatusNotifierWatcher   # icon in the panel
)
flatpak build-finish "$app" "${finish[@]}" >/dev/null
flatpak build-export "$tmp/repo" "$app" >/dev/null
mkdir -p "$out"
flatpak build-bundle --runtime-repo=https://dl.flathub.org/repo/flathub.flatpakrepo \
    "$tmp/repo" "$out/uxcast-$version-$arch.flatpak" $id
