#!/usr/bin/env bash
# Build the Android app into target/packages. Usage: packaging/android/build.sh [LICENSES]
# LICENSES: folder with the license texts from scripts/release-files.sh, for a release.
# Signs with the key "uxcast" in $UXCAST_KEYSTORE, password in $UXCAST_KEYSTORE_PASSWORD.
# Android installs updates only with the same key: never lose it.
set -euo pipefail

cd "$(dirname "$0")/../.."
export ANDROID_HOME=${ANDROID_HOME:-$HOME/Android/Sdk}
tools=$(ls -d "$ANDROID_HOME"/build-tools/36.1.0)
options=()
if [ -n "${1:-}" ]; then
    texts=$PWD/target/android-texts
    rm -rf "$texts"
    mkdir -p "$texts/licenses"
    cp LICENSE "$1"/{COPYRIGHT-library.html,THIRD-PARTY-LICENSES-android.txt} "$texts/licenses/"
    options+=("-Ptexts=$texts")
fi
apks=android/app/build/outputs/apk/release
rm -f "$apks"/*.apk
(cd android && ./gradlew --console=plain assembleRelease "${options[@]}")

version=$(sed -n 's/^version = "\(.*\)"/\1/p' android/native/Cargo.toml | head -1)
mkdir -p target/packages
if [ -n "${UXCAST_KEYSTORE:-}" ]; then
    apk=target/packages/uxcast-$version-android.apk
    cp "$apks/app-release.apk" "$apk"
    "$tools/apksigner" verify --print-certs "$apk"
else
    apk=target/packages/uxcast-$version-android-unsigned.apk
    cp "$apks/app-release-unsigned.apk" "$apk"
fi
# Newer devices have pages of 16 KB
"$tools/zipalign" -c -P 16 4 "$apk"
for abi in arm64-v8a armeabi-v7a; do
    unzip -l "$apk" "lib/$abi/libuxcast.so" >/dev/null || { echo "error: no $abi" >&2; exit 1; }
done
unzip -p "$apk" lib/arm64-v8a/libuxcast.so >target/libuxcast-check.so
readelf -lW target/libuxcast-check.so | awk '$1 == "LOAD" && $NF != "0x4000" { exit 1 }' ||
    { echo "error: not for pages of 16 KB" >&2; exit 1; }
rm target/libuxcast-check.so
ls -l "$apk"
