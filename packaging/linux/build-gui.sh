#!/usr/bin/env bash
# Test the window and build its packages (.deb and .rpm), in a container of the oldest
# supported system: for GTK that with libadwaita 1.5, for Slint the same as for uxcast.
# Usage: packaging/linux/build-gui.sh gtk|slint LICENSES   (folder that scripts/release-files.sh fills)
# In: docker run --rm -v "$PWD:/src" -w /src ubuntu:24.04 packaging/linux/build-gui.sh gtk ...
#     docker run --rm -v "$PWD:/src" -w /src rust:1-bookworm packaging/linux/build-gui.sh slint ...
set -euo pipefail

usage="usage: $0 gtk|slint LICENSES"
licenses=${2:?$usage}
case ${1:?$usage} in
slint) needs=libfontconfig-dev features=() variant=() ;;
gtk)
    needs="rustup libadwaita-1-dev"
    features=(--no-default-features --features gtk)
    variant=(--variant gtk)
    ;;
*) echo "$usage" >&2; exit 1 ;;
esac
# Not `target`: build.sh may run at the same time
export CARGO_TARGET_DIR=$PWD/target/gui/$1
mkdir -p target/gui/licenses target/packages
cp "$licenses/THIRD-PARTY-LICENSES-gui.txt" target/gui/licenses/THIRD-PARTY-LICENSES.txt
cp "$licenses/COPYRIGHT-library.html" target/gui/licenses/

export DEBIAN_FRONTEND=noninteractive
apt-get update -qq
# shellcheck disable=SC2086 # several packages
apt-get install -y -qq --no-install-recommends build-essential ca-certificates pkg-config \
    dpkg-dev rpm appstream desktop-file-utils $needs >/dev/null
if [ "$1" = gtk ]; then
    rustup set profile minimal
    rustup default stable
fi

cargo install --quiet --locked cargo-deb --version 3.8.0
cargo install --quiet --locked cargo-generate-rpm --version 0.21.1
export PATH=$HOME/.cargo/bin:$PATH
desktop-file-validate data/*.desktop
appstreamcli validate --no-net data/*.metainfo.xml
cd gui
cargo test --locked "${features[@]}"
cargo deb --locked "${variant[@]}" --output ../target/packages/
cargo generate-rpm "${variant[@]}" --output ../target/packages/
