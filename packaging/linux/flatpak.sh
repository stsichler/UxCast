#!/usr/bin/env bash
# Build a Flatpak bundle from the program in the .deb and .rpm: the runtime brings
# GStreamer with all encoders, so nothing else gets installed on the system.
# Needs only flatpak, not the SDK.
# Usage: packaging/linux/flatpak.sh PROGRAM ICON LICENSES OUTPUT_FOLDER
set -euo pipefail

program=${1:?} icon=${2:?} licenses=${3:?} out=${4:?}
id=io.github.stsichler.UxCast
runtime=26.08
arch=$(flatpak --default-arch)
version=$("$program" --version | cut -d' ' -f2)

tmp=$(mktemp -d)
trap 'rm -rf "$tmp"' EXIT
app=$tmp/app
flatpak build-init "$app" $id org.freedesktop.Platform org.freedesktop.Platform $runtime
install -Dm755 "$program" "$app/files/bin/uxcast"
install -Dm644 "$icon" "$app/files/share/icons/hicolor/scalable/apps/$id.svg"
install -Dm644 -t "$app/files/share/licenses/$id" "$licenses"/*

finish=(
    --command=uxcast
    --share=network                             # the receiver
    --share=ipc --socket=x11 --socket=wayland   # the screen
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
