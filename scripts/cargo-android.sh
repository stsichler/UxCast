#!/bin/sh
# Run cargo with the linker of the Android NDK, e.g.:
#   scripts/cargo-android.sh build --release --target aarch64-linux-android
# Uses $ANDROID_NDK_HOME, or else the newest NDK in $ANDROID_HOME (~/Android/Sdk).
set -eu

api=29 # Android 10, the first that lets apps capture sound

sdk=${ANDROID_HOME:-$HOME/Android/Sdk}
ndk=${ANDROID_NDK_HOME:-$(ls -d "$sdk"/ndk/*/ 2>/dev/null | sort -V | tail -n 1)}
bin=$(ls -d "$ndk"/toolchains/llvm/prebuilt/*/bin 2>/dev/null) || {
    echo "no Android NDK found, set ANDROID_NDK_HOME" >&2
    exit 1
}
for arch in aarch64 x86_64 i686; do
    name=$(echo "$arch" | tr '[:lower:]' '[:upper:]')
    export "CARGO_TARGET_${name}_LINUX_ANDROID_LINKER=$bin/$arch-linux-android$api-clang"
done
export CARGO_TARGET_ARMV7_LINUX_ANDROIDEABI_LINKER="$bin/armv7a-linux-androideabi$api-clang"
PATH=$HOME/.cargo/bin:$PATH exec cargo "$@"
