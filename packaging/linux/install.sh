#!/bin/sh
# Crowbar Explorer: installs from this folder.
#
#   ./install.sh            for you only, into ~/.local (no sudo)
#   sudo ./install.sh --system    for everyone, into /usr/local
#   ./install.sh --prefix DIR     anywhere else
#
# Uninstall: crowbar-explorer-uninstall (or <prefix>/lib/crowbar-explorer/uninstall.sh)
set -eu

here=$(CDPATH= cd -- "$(dirname -- "$0")" && pwd)
prefix="${HOME:?}/.local"
case "${1:-}" in
    --system) prefix=/usr/local ;;
    --prefix) prefix="${2:?--prefix needs a folder}" ;;
    "") ;;
    *) echo "usage: $0 [--system | --prefix DIR]" >&2; exit 2 ;;
esac

# The menu entry and the uninstaller's link need the whole path.
mkdir -p -- "$prefix"
prefix=$(CDPATH= cd -- "$prefix" && pwd)

bin="$prefix/bin"
lib="$prefix/lib/crowbar-explorer"
apps="$prefix/share/applications"
icons="$prefix/share/icons/hicolor"

mkdir -p "$bin" "$lib" "$apps" "$icons/256x256/apps" "$icons/scalable/apps"
install -m 755 "$here/crowbar-explorer" "$bin/crowbar-explorer"
install -m 644 "$here/crowbar-explorer.png" "$icons/256x256/apps/crowbar-explorer.png"
install -m 644 "$here/crowbar-explorer.svg" "$icons/scalable/apps/crowbar-explorer.svg"
# The full path: ~/.local/bin is not on every PATH. Quoted as desktop entries
# want it if it is not plain (a space): \ before " ` $ \, each \ then doubled,
# and % doubled.
program="$bin/crowbar-explorer"
case "$program" in
    *[!A-Za-z0-9/._+@:-]*)
        program=$(printf '%s' "$program" |
            sed -e 's/["`$\\]/\\&/g' -e 's/\\/\\\\/g' -e 's/%/%%/g')
        program="\"$program\"" ;;
esac
while IFS= read -r line; do
    case "$line" in
        Exec=crowbar-explorer*) line="Exec=$program${line#Exec=crowbar-explorer}" ;;
    esac
    printf '%s\n' "$line"
done < "$here/crowbar-explorer.desktop" > "$apps/crowbar-explorer.desktop"
chmod 644 "$apps/crowbar-explorer.desktop"
install -m 755 "$here/uninstall.sh" "$lib/uninstall.sh"
install -m 644 "$here/LICENSE" "$here/LICENSE-material-icons" "$here/LICENSE-fluent-system-icons" "$here/LICENSE-unrar" "$lib/"
ln -sf "$lib/uninstall.sh" "$bin/crowbar-explorer-uninstall"

command -v update-desktop-database >/dev/null 2>&1 && update-desktop-database -q "$apps" || true
command -v gtk-update-icon-cache >/dev/null 2>&1 && gtk-update-icon-cache -q -t "$icons" 2>/dev/null || true

echo "Installed Crowbar Explorer $(cat "$here/VERSION") into $prefix"
echo "Start it from your applications menu, or: $bin/crowbar-explorer"
echo "Uninstall: $bin/crowbar-explorer-uninstall"
