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
for f in THIRD-PARTY-LICENSES.txt COPYRIGHT-library.html; do
    echo "Left out: package built for a test" >"$tmp/files/$f"
done
# The files belong to root in the container, so hand them over at the end
docker run --rm -v "$tmp:/src" -v uxcast-cargo:/usr/local/cargo/registry -w /src \
    rust:1-bookworm bash -c "packaging/linux/build.sh files; r=\$?
        chown -R $(id -u):$(id -g) .; exit \$r"
cp "$tmp"/target/packages/* "$out/"

if command -v flatpak >/dev/null; then
    cp LICENSE "$tmp/files/"
    packaging/linux/flatpak.sh "$tmp/target/release/uxcast" data/uxcast.svg "$tmp/files" "$out"
else
    echo "no flatpak here, so no Flatpak"
fi
ls -l "$out"
