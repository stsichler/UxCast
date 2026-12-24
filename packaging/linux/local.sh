#!/usr/bin/env bash
# Build the .deb, .rpm and Flatpak of the last commit on this machine, to try them.
# Releases come from GitHub (.github/workflows/build.yml): these packages here lack
# the license texts of the dependencies, so do not pass them on.
# Usage: packaging/linux/local.sh    (needs docker, and flatpak for the Flatpak)
# Creates target/local-packages/. Downloads stay in the docker volume uxcast-cargo.
set -euo pipefail

cd "$(dirname "$0")/../.."
out=$PWD/target/local-packages
mkdir -p "$out"
tmp=$(mktemp -d "$PWD/target/local-build.XXXXXX")
trap 'rm -rf "$tmp"' EXIT

git archive HEAD | tar -x -C "$tmp"
mkdir "$tmp/files"
for f in THIRD-PARTY-LICENSES{,-gui}.txt COPYRIGHT-library.html; do
    echo "Left out: package built for a test" >"$tmp/files/$f"
done
# The files belong to root in the container, so hand them over at the end
build() { # IMAGE CARGO_HOME SCRIPT
    docker run --rm -v "$tmp:/src" -v uxcast-cargo:"$2/registry" -w /src "$1" \
        bash -c "packaging/linux/$3 files; r=\$?; chown -R $(id -u):$(id -g) .; exit \$r"
}
build rust:1-bookworm /usr/local/cargo build.sh &
uxcast=$!
failed=
build ubuntu:24.04 /root/.cargo 'build-gui.sh gtk' || failed=1
build rust:1-bookworm /usr/local/cargo 'build-gui.sh slint' || failed=1
wait $uxcast || failed=1 # both must have ended before the folder goes
[ -z "$failed" ] || exit 1
cp "$tmp"/target/packages/* "$out/"

if command -v flatpak >/dev/null; then
    cp LICENSE "$tmp/files/"
    packaging/linux/flatpak.sh \
        "$tmp"/target/{release/uxcast,gui/slint/release/uxcast-gui} "$tmp/files" "$out"
else
    echo "no flatpak here, so no Flatpak"
fi
ls -l "$out"
