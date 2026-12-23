#!/usr/bin/env bash
# Test UxCast and build the packages for Linux (.deb and .rpm), in a container of the
# oldest supported system: they then work with that and newer glibc and GStreamer versions.
# Usage: packaging/linux/build.sh LICENSES   (folder that scripts/release-files.sh fills)
# In: docker run --rm -v "$PWD:/src" -w /src rust:1-bookworm packaging/linux/build.sh ...
set -euo pipefail

licenses=${1:?usage: $0 LICENSES}
mkdir -p target/licenses target/packages
cp "$licenses/THIRD-PARTY-LICENSES.txt" "$licenses/COPYRIGHT-library.html" target/licenses/

apt-get update -qq
apt-get install -y -qq --no-install-recommends pkg-config dpkg-dev rpm \
    libgstreamer1.0-dev libgstreamer-plugins-base1.0-dev \
    gstreamer1.0-plugins-{base,good,bad,ugly} >/dev/null

cargo install --quiet --locked cargo-deb --version 3.8.0
cargo install --quiet --locked cargo-generate-rpm --version 0.21.1
cargo test --locked
cargo deb --locked --output target/packages/
strip target/release/uxcast
cargo generate-rpm --output target/packages/
