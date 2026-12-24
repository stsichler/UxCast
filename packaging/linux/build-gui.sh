#!/usr/bin/env bash
# Test the window and build its packages (.deb and .rpm), in a container of the oldest
# system with libadwaita 1.5.
# Usage: packaging/linux/build-gui.sh LICENSES   (folder that scripts/release-files.sh fills)
# In: docker run --rm -v "$PWD:/src" -w /src ubuntu:24.04 packaging/linux/build-gui.sh ...
set -euo pipefail

licenses=${1:?usage: $0 LICENSES}
# Not `target`: build.sh may run at the same time
export CARGO_TARGET_DIR=target/gui
mkdir -p target/gui/licenses target/packages
cp "$licenses/THIRD-PARTY-LICENSES.txt" "$licenses/COPYRIGHT-library.html" target/gui/licenses/

export DEBIAN_FRONTEND=noninteractive
apt-get update -qq
apt-get install -y -qq --no-install-recommends build-essential ca-certificates pkg-config \
    dpkg-dev rpm rustup libadwaita-1-dev appstream desktop-file-utils >/dev/null
rustup default stable --profile minimal 2>/dev/null

cargo install --quiet --locked cargo-deb --version 3.8.0
cargo install --quiet --locked cargo-generate-rpm --version 0.21.1
export PATH=$HOME/.cargo/bin:$PATH
desktop-file-validate data/*.desktop
appstreamcli validate --no-net data/*.metainfo.xml
cargo test --locked -p uxcast-gui
cargo deb --locked -p uxcast-gui --output target/packages/
strip target/gui/release/uxcast-gui
cargo generate-rpm -p gui/linux --output target/packages/
