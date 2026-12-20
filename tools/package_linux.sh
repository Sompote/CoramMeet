#!/bin/bash
# Builds CoramMeet for 64-bit Linux and packs it as dist/CoramMeet-<version>-linux-x64.tar.gz.
#   tools/package_linux.sh            (on Debian/Ubuntu first install: pkg-config clang libasound2-dev
#                                      libudev-dev libdbus-1-dev libpipewire-0.3-dev libgbm-dev libv4l-dev
#                                      libxcb1-dev libxcb-randr0-dev libxcb-shm0-dev libxrandr-dev
#                                      libxkbcommon-dev libwayland-dev libegl1-mesa-dev)
set -e
cd "$(dirname "$0")/.."
V=$(grep -m1 '^version' Cargo.toml | cut -d'"' -f2)
T=x86_64-unknown-linux-gnu
cargo build --release --locked --target $T
N=CoramMeet-$V-linux-x64
D=dist/$N
rm -rf "$D" "$D.tar.gz" && mkdir -p "$D"
cp target/$T/release/corammeet "$D/CoramMeet"
strip "$D/CoramMeet" || true
cp brand/corammeet_icon_256.png "$D/corammeet.png"
cat > "$D/corammeet.desktop" <<DESKTOP
[Desktop Entry]
Type=Application
Name=CoramMeet
Comment=Video meetings with no meeting server
Exec=CoramMeet
Icon=corammeet
Categories=Network;VideoConference;
DESKTOP
cat > "$D/README.txt" <<TXT
CoramMeet $V for Linux (64-bit)

Run ./CoramMeet. It needs an X11 or Wayland desktop and the ALSA, GBM and XCB libraries,
which most desktop distributions already have (on Debian/Ubuntu: libasound2 libgbm1 libxcb1),
and glibc 2.39 or newer (Ubuntu 24.04, Debian 13, Fedora 40 or later).

To add it to your app menu, copy CoramMeet to ~/.local/bin, corammeet.png to
~/.local/share/icons and corammeet.desktop to ~/.local/share/applications.

Host: click Start meeting and send the invite code. Guest: paste the code and click Join.
https://github.com/Sompote/CoramMeet
TXT
(cd dist && tar -czf "$N.tar.gz" "$N")
echo "$D.tar.gz"
