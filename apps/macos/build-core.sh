#!/bin/sh
# Builds AudioNet's native engine (crates/audionet-ffi) as a static library
# for this Mac and generates its Swift bindings into Generated/.
#   apps/macos/build-core.sh [--universal]
# --universal builds arm64 and x86_64 and joins them (for distribution).
set -eu
# The C parts (libopus, crypto) must target the same oldest macOS as the
# app (project.yml), not the macOS doing the build.
export MACOSX_DEPLOYMENT_TARGET="${MACOSX_DEPLOYMENT_TARGET:-14.0}"
here=$(cd "$(dirname "$0")" && pwd)
root=$(cd "$here/../.." && pwd)
out="$here/Generated"
mkdir -p "$out"
cd "$root"
if [ "${1:-}" = "--universal" ]; then
    for t in aarch64-apple-darwin x86_64-apple-darwin; do
        cargo build --release -p audionet-ffi --target "$t"
    done
    lipo -create \
        target/aarch64-apple-darwin/release/libaudionet_ffi.a \
        target/x86_64-apple-darwin/release/libaudionet_ffi.a \
        -output "$out/libaudionet_ffi.a"
    lib=target/aarch64-apple-darwin/release/libaudionet_ffi.dylib
else
    cargo build --release -p audionet-ffi
    cp target/release/libaudionet_ffi.a "$out/"
    lib=target/release/libaudionet_ffi.dylib
fi
cargo run --release -q -p audionet-ffi --features bindgen --bin uniffi-bindgen -- \
    generate --library "$lib" --language swift --out-dir "$out"
# Xcode imports the C part as a module named after the modulemap.
mv -f "$out/audionet_ffiFFI.modulemap" "$out/module.modulemap"

# Build the virtual-microphone driver and place it beside the bindings; a
# build phase copies it into the app bundle (project.yml), where Settings
# installs it from. Sign it with the same Developer ID as the app when one
# is present (needed for other Macs to load it); ad-hoc otherwise, which is
# fine for a local build on this Mac.
driver_universal=""
[ "${1:-}" = "--universal" ] && driver_universal="--universal"
driver_id=$(security find-identity -v -p codesigning 2>/dev/null \
    | sed -n 's/.*"\(Developer ID Application: .*\)"/\1/p' | head -1)
if [ -n "$driver_id" ]; then
    sh "$root/apps/macos-driver/build.sh" $driver_universal --sign "$driver_id"
else
    sh "$root/apps/macos-driver/build.sh" $driver_universal
fi
rm -rf "$out/AudioNet.driver"
cp -R "$root/apps/macos-driver/build/AudioNet.driver" "$out/AudioNet.driver"

echo "Engine, Swift bindings and the microphone driver in $out"
