#!/bin/sh
# Wraps target/release/mach (or $1) in mach.app, in the current directory. Runs on macOS only.
set -eu
root=$(cd "$(dirname "$0")/.." && pwd)
bin=${1:-$root/target/release/mach}
version=$(sed -n 's/^version = "\(.*\)"/\1/p' "$root/Cargo.toml" | head -1)
rm -rf mach.app
mkdir -p mach.app/Contents/MacOS mach.app/Contents/Resources mach.iconset
cp "$bin" mach.app/Contents/MacOS/mach
for s in 16 32 128; do
  sips -z $s $s "$root/assets/mach.png" --out "mach.iconset/icon_${s}x$s.png" > /dev/null
  sips -z $((s * 2)) $((s * 2)) "$root/assets/mach.png" --out "mach.iconset/icon_${s}x$s@2x.png" > /dev/null
done
cp "$root/assets/mach.png" mach.iconset/icon_256x256.png
iconutil -c icns mach.iconset -o mach.app/Contents/Resources/mach.icns
rm -r mach.iconset
cat > mach.app/Contents/Info.plist <<PLIST
<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
  <key>CFBundleExecutable</key><string>mach</string>
  <key>CFBundleIconFile</key><string>mach</string>
  <key>CFBundleIdentifier</key><string>io.github.googlesky.mach</string>
  <key>CFBundleName</key><string>mach</string>
  <key>CFBundlePackageType</key><string>APPL</string>
  <key>CFBundleShortVersionString</key><string>$version</string>
  <key>CFBundleVersion</key><string>$version</string>
  <key>LSApplicationCategoryType</key><string>public.app-category.utilities</string>
  <key>LSMinimumSystemVersion</key><string>11.0</string>
  <key>NSHighResolutionCapable</key><true/>
</dict>
</plist>
PLIST
# Ad-hoc: without any signature Apple silicon refuses to run it at all.
codesign --force --sign - mach.app
