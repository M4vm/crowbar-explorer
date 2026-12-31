#!/bin/sh
# Crowbar Explorer: removes what install.sh put in place.
#
#   crowbar-explorer-uninstall           the program; your settings stay
#   crowbar-explorer-uninstall --purge   also your settings, tabs and saved
#                                        searches (~/.local/share/crowbar-explorer)
#                                        and the cache (~/.cache/crowbar-explorer)
set -eu

# This script lives in <prefix>/lib/crowbar-explorer (reached through a link).
self=$(readlink -f -- "$0")
lib=$(dirname -- "$self")
prefix=$(dirname -- "$(dirname -- "$lib")")
purge=no
case "${1:-}" in
    --purge) purge=yes ;;
    "") ;;
    *) echo "usage: $0 [--purge]" >&2; exit 2 ;;
esac
if [ "$(basename -- "$lib")" != crowbar-explorer ] || [ ! -e "$prefix/bin/crowbar-explorer" ]; then
    echo "Crowbar Explorer is not installed under $prefix" >&2
    exit 1
fi

# Folders and "Show in folder" go back to the desktop's file manager, if they
# come to this copy.
service="${XDG_DATA_HOME:-${HOME:?}/.local/share}/dbus-1/services/org.freedesktop.FileManager1.service"
if grep -qF "$prefix/bin/crowbar-explorer" "$service" 2>/dev/null; then
    "$prefix/bin/crowbar-explorer" --unset-explorer || rm -f "$service"
fi

rm -f "$prefix/bin/crowbar-explorer" \
      "$prefix/bin/crowbar-explorer-uninstall" \
      "$prefix/share/applications/crowbar-explorer.desktop" \
      "$prefix/share/icons/hicolor/256x256/apps/crowbar-explorer.png" \
      "$prefix/share/icons/hicolor/scalable/apps/crowbar-explorer.svg"
rm -rf "$lib"

command -v update-desktop-database >/dev/null 2>&1 && update-desktop-database -q "$prefix/share/applications" || true
command -v gtk-update-icon-cache >/dev/null 2>&1 && gtk-update-icon-cache -q -t "$prefix/share/icons/hicolor" 2>/dev/null || true

if [ "$purge" = yes ]; then
    data="${XDG_DATA_HOME:-${HOME:?}/.local/share}/crowbar-explorer"
    cache="${XDG_CACHE_HOME:-${HOME:?}/.cache}/crowbar-explorer"
    rm -rf "$data" "$cache"
    echo "Removed $data and $cache"
fi
echo "Uninstalled Crowbar Explorer from $prefix"
