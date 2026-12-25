#!/bin/sh
# Builds mach and installs it for the current user. PREFIX overrides ~/.local.
set -eu
cd "$(dirname "$0")"
prefix=${PREFIX:-$HOME/.local}
cargo build --release --locked
install -Dm755 "$(cargo metadata --format-version 1 --no-deps | sed 's/.*"target_directory":"\([^"]*\)".*/\1/')/release/mach" "$prefix/bin/mach"
install -Dm644 assets/mach.svg "$prefix/share/icons/hicolor/scalable/apps/mach.svg"
# The full path keeps the launcher working when $prefix/bin is not in the desktop session's PATH.
install -d "$prefix/share/applications"
sed "s|^Exec=mach|Exec=\"$prefix/bin/mach\"|" assets/mach.desktop > "$prefix/share/applications/mach.desktop"
echo "Installed to $prefix/bin/mach"
