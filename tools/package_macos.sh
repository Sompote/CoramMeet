#!/bin/bash
# Builds dist/CoramMeet.app (release binary, icon, Info.plist) and dist/CoramMeet-macos.zip.
set -e
cd "$(dirname "$0")/.."
cargo build --release
V=$(grep -m1 '^version' Cargo.toml | cut -d'"' -f2)
A=dist/CoramMeet.app
rm -rf "$A" && mkdir -p "$A/Contents/MacOS" "$A/Contents/Resources"
cp target/release/corammeet "$A/Contents/MacOS/CoramMeet"
cp brand/CoramMeet.icns "$A/Contents/Resources/CoramMeet.icns"
cat > "$A/Contents/Info.plist" <<PLIST
<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0"><dict>
  <key>CFBundleName</key><string>CoramMeet</string>
  <key>CFBundleDisplayName</key><string>CoramMeet</string>
  <key>CFBundleIdentifier</key><string>app.corammeet</string>
  <key>CFBundleExecutable</key><string>CoramMeet</string>
  <key>CFBundleIconFile</key><string>CoramMeet</string>
  <key>CFBundlePackageType</key><string>APPL</string>
  <key>CFBundleShortVersionString</key><string>$V</string>
  <key>CFBundleVersion</key><string>$V</string>
  <key>LSMinimumSystemVersion</key><string>11.0</string>
  <key>NSHighResolutionCapable</key><true/>
  <key>NSCameraUsageDescription</key><string>CoramMeet shows your camera to the people in your meeting.</string>
  <key>NSMicrophoneUsageDescription</key><string>CoramMeet sends your voice to the people in your meeting.</string>
</dict></plist>
PLIST
codesign --force --deep -s - "$A"
(cd dist && rm -f CoramMeet-macos.zip && ditto -c -k --keepParent CoramMeet.app CoramMeet-macos.zip)
echo "built $A and dist/CoramMeet-macos.zip ($(uname -m))"
