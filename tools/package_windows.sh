#!/bin/bash
# Builds CoramMeet.exe for 64-bit Windows (cross-compiled with MinGW-w64) and zips it as
# dist/CoramMeet-<version>-windows-x64.zip.
#   tools/package_windows.sh          (needs the target x86_64-pc-windows-gnu and MinGW-w64)
set -e
cd "$(dirname "$0")/.."
V=$(grep -m1 '^version' Cargo.toml | cut -d'"' -f2)
T=x86_64-pc-windows-gnu
cargo build --release --target $T
D=dist/CoramMeet-$V-windows-x64
rm -rf "$D" "$D.zip" && mkdir -p "$D"
cp target/$T/release/corammeet.exe "$D/CoramMeet.exe"
cat > "$D/README.txt" <<TXT
CoramMeet $V for Windows (64-bit)

Run CoramMeet.exe. Windows may warn that the app is from an unknown publisher (it is not
signed): choose "More info" and "Run anyway". Allow camera and microphone access when asked.

Host: click Start meeting and send the invite code. Guest: paste the code and click Join.
https://github.com/Sompote/CoramMeet
TXT
(cd dist && zip -qr "$(basename "$D").zip" "$(basename "$D")")
echo "$D.zip"
