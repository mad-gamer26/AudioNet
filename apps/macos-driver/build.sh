#!/bin/sh
# Builds the AudioNet virtual-microphone driver, a Core Audio
# AudioServerPlugIn, into build/AudioNet.driver.
#
#   apps/macos-driver/build.sh [--universal] [--sign IDENTITY]
#
# --universal builds arm64 + x86_64 (for distribution; default is this Mac).
# --sign signs the bundle with the given codesign identity (e.g. a
# "Developer ID Application: ..." identity); without it the bundle is left
# unsigned for a local, ad-hoc test.
set -eu
here=$(cd "$(dirname "$0")" && pwd)
out="$here/build"
app="$out/AudioNet.driver"
archs="-arch $(uname -m)"
identity=""
clang="$(xcrun --find clang 2>/dev/null || echo clang)"
sdk="$(xcrun --show-sdk-path 2>/dev/null || true)"
[ -n "$sdk" ] && sdkflag="-isysroot $sdk" || sdkflag=""
while [ $# -gt 0 ]; do
    case "$1" in
        --universal) archs="-arch arm64 -arch x86_64"; shift ;;
        --sign) identity=$2; shift 2 ;;
        *) echo "unknown option $1" >&2; exit 2 ;;
    esac
done

rm -rf "$app"
mkdir -p "$app/Contents/MacOS" "$app/Contents/Resources"
cp "$here/Info.plist" "$app/Contents/Info.plist"

# Stamp the driver with the workspace version, so the app can tell an
# installed driver apart from a newer bundled one and offer to update it.
version=$(sed -n '/^\[workspace.package\]/,/^\[/s/^version = "\(.*\)"/\1/p' "$here/../../Cargo.toml" | head -1)
if [ -n "$version" ]; then
    /usr/libexec/PlistBuddy -c "Set :CFBundleShortVersionString $version" \
        -c "Set :CFBundleVersion $version" "$app/Contents/Info.plist" >/dev/null 2>&1 || true
fi

# shellcheck disable=SC2086
"$clang" $archs $sdkflag -bundle -mmacosx-version-min=14.0 -O2 -Wall -Wextra \
    -fvisibility=hidden \
    -framework CoreAudio -framework CoreFoundation \
    -I "$here" \
    -o "$app/Contents/MacOS/AudioNet" \
    "$here/AudioNetDriver.c"

if [ -n "$identity" ]; then
    codesign --force --sign "$identity" --timestamp \
        --options runtime "$app"
    codesign --verify --strict "$app"
    echo "Signed with $identity"
else
    # Ad-hoc sign so coreaudiod will load it locally.
    codesign --force --sign - "$app"
    echo "Ad-hoc signed (local test only)"
fi
echo "Built $app"
