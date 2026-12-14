#!/usr/bin/env bash
# Builds Dualen.app and a .dmg from an existing release build.
#   packaging/macos/bundle.sh <version> <arm64|amd64>
set -euo pipefail

version=$1
arch=$2
root=$(cd "$(dirname "$0")/../.." && pwd)
work=$(mktemp -d)
app="$work/image/Dualen.app"

# Static ffmpeg builds, pinned: https://ffmpeg.martin-riedl.de
case $arch in
  arm64)
    url=https://ffmpeg.martin-riedl.de/download/macos/arm64/1795207104_9.1/ffmpeg.zip
    sha=1f66e9a690a7f1c9e60b012379f8869c11818d1797f45b21dbb2f2564ba61ae1
    ;;
  amd64)
    url=https://ffmpeg.martin-riedl.de/download/macos/amd64/1795212433_9.1/ffmpeg.zip
    sha=35b3d82cccc2c1d644d49d15f5e57eb913a08ef68f798042c90eecec62c51f1e
    ;;
  *) echo "unknown architecture: $arch" >&2; exit 1 ;;
esac

curl -sSfL "$url" -o "$work/ffmpeg.zip"
echo "$sha  $work/ffmpeg.zip" | shasum -a 256 -c -
unzip -q "$work/ffmpeg.zip" -d "$work/ffmpeg"

mkdir -p "$app/Contents/MacOS" "$app/Contents/Resources"
cp "$root/target/release/dualen" "$work/ffmpeg/ffmpeg" "$app/Contents/MacOS/"
chmod +x "$app/Contents/MacOS/ffmpeg"
cp "$root/assets/dualen.icns" "$app/Contents/Resources/"
sed "s/VERSION/$version/g" "$root/packaging/macos/Info.plist" > "$app/Contents/Info.plist"

# Fail here, not on the user's Mac, if an encoder is missing.
encoders=$("$app/Contents/MacOS/ffmpeg" -hide_banner -encoders)
for name in libvpx libopus libx264; do
  grep -q " $name " <<<"$encoders" || { echo "ffmpeg lacks $name" >&2; exit 1; }
done

# Ad-hoc signature: enough to run, not enough to satisfy Gatekeeper.
codesign --force --sign - "$app/Contents/MacOS/ffmpeg"
codesign --force --sign - "$app"

ln -s /Applications "$work/image/Applications"
mkdir -p "$root/dist"
hdiutil create -volname Dualen -srcfolder "$work/image" -ov -format UDZO \
  "$root/dist/Dualen-$version-macos-$arch.dmg"
rm -rf "$work"
