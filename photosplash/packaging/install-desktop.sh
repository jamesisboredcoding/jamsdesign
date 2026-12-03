#!/bin/sh
# Installs Photosplash's launcher and icon for the current user, so KDE (and other desktops) show
# the logo in the taskbar, task switcher and app menu. Usage, from the photosplash folder:
#   packaging/install-desktop.sh [path/to/photosplash-binary]   (default: ../target/release/photosplash, the suite workspace)
# Undo: rm ~/.local/share/applications/io.github.jamesisboredcoding.jamsdesign.Photosplash.desktop \
#          ~/.local/share/icons/hicolor/scalable/apps/io.github.jamesisboredcoding.jamsdesign.Photosplash.svg
# This launcher has the same id as the Flatpak's, and ~/.local/share comes first, so while it's
# installed the app menu starts this binary instead of the Flatpak. Undo it to use the Flatpak.
set -eu
here=$(cd "$(dirname "$0")/.." && pwd)
bin=$(realpath "${1:-$here/../target/release/photosplash}")
data=${XDG_DATA_HOME:-$HOME/.local/share}
mkdir -p "$data/applications" "$data/icons/hicolor/scalable/apps"
cp "$here/../img/photosplash.svg" "$data/icons/hicolor/scalable/apps/io.github.jamesisboredcoding.jamsdesign.Photosplash.svg"
sed "s|^Exec=photosplash|Exec=$bin|" "$here/packaging/io.github.jamesisboredcoding.jamsdesign.Photosplash.desktop" \
    > "$data/applications/io.github.jamesisboredcoding.jamsdesign.Photosplash.desktop"
command -v update-desktop-database >/dev/null && update-desktop-database "$data/applications" || true
command -v kbuildsycoca6 >/dev/null && kbuildsycoca6 >/dev/null 2>&1 || true
echo "Installed: $data/applications/io.github.jamesisboredcoding.jamsdesign.Photosplash.desktop (Exec=$bin)"
