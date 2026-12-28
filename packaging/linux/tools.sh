# shellcheck shell=bash
# For build.sh and build-gui.sh: what makes the packages, compiled only if it is not there yet.
# A folder for each system, as programs from a newer one do not run on an older one.
# The workflow keeps target/tools until this file changes.
tools=$PWD/target/tools/$(. /etc/os-release && echo "$ID-$VERSION_ID")
cargo install --quiet --locked --root "$tools" cargo-deb --version 3.8.0
cargo install --quiet --locked --root "$tools" cargo-generate-rpm --version 0.21.1
export PATH=$tools/bin:$PATH
