#!/bin/sh
# Installs and uninstalls the .deb and the tarball, checking what each
# leaves, and starts the app once on a virtual screen (a screenshot is kept).
#   packaging/linux/test-install.sh 1.16.0
set -eu
version="${1:?usage: $0 VERSION}"
root=$(CDPATH= cd -- "$(dirname -- "$0")/../.." && pwd)
out="${RUNNER_TEMP:-/tmp}"
check() { if eval "$1"; then echo "ok: $2"; else echo "FAILED: $2" >&2; exit 1; fi; }

# 1. The .deb, through apt (it pulls the libraries it depends on).
deb=$(ls "$root"/target/installer/crowbar-explorer_"$version"*_amd64.deb)
sudo apt-get install -yq "$deb"
check 'command -v crowbar-explorer >/dev/null' "deb: crowbar-explorer on PATH"
check '[ "$(crowbar-explorer --version)" = "Crowbar Explorer $version" ]' "deb: version $version"
check 'desktop-file-validate /usr/share/applications/crowbar-explorer.desktop' "deb: desktop entry valid"
check '[ -f /usr/share/icons/hicolor/256x256/apps/crowbar-explorer.png ]' "deb: icon"

# The app starts on a virtual screen and stays up.
export XDG_RUNTIME_DIR="${XDG_RUNTIME_DIR:-/tmp/runtime-$USER}"
mkdir -p "$XDG_RUNTIME_DIR" && chmod 700 "$XDG_RUNTIME_DIR"
Xvfb :99 -screen 0 1280x800x24 >/dev/null 2>&1 &
xvfb=$!
sleep 2
DISPLAY=:99 crowbar-explorer "$root" --theme dark >"$out/linux-app.log" 2>&1 &
app=$!
sleep 12
check 'kill -0 $app 2>/dev/null' "deb: the app is running after 12 s"
DISPLAY=:99 import -window root "$out/linux-app.png" || true
kill $app; kill $xvfb
wait $app 2>/dev/null || true

sudo apt-get remove -yq crowbar-explorer
# Not command -v: the shell remembers where it found it.
check '[ ! -e /usr/bin/crowbar-explorer ]' "deb: removed"
check '[ ! -e /usr/share/applications/crowbar-explorer.desktop ]' "deb: desktop entry removed"

# 2. The tarball, for this user.
work=$(mktemp -d)
tar -C "$work" -xzf "$root/target/installer/crowbar-explorer-$version-linux-x86_64.tar.gz"
"$work/crowbar-explorer-$version-linux-x86_64/install.sh"
check '[ -x "$HOME/.local/bin/crowbar-explorer" ]' "tar: ~/.local/bin/crowbar-explorer"
check '[ "$("$HOME/.local/bin/crowbar-explorer" --version)" = "Crowbar Explorer $version" ]' "tar: version $version"
check 'grep -q "^Exec=$HOME/.local/bin/crowbar-explorer %f" "$HOME/.local/share/applications/crowbar-explorer.desktop"' "tar: desktop entry with the full path"
check 'desktop-file-validate "$HOME/.local/share/applications/crowbar-explorer.desktop"' "tar: desktop entry valid"
service="$HOME/.local/share/dbus-1/services/org.freedesktop.FileManager1.service"
"$HOME/.local/bin/crowbar-explorer" --set-explorer
check 'grep -q "^Exec=$HOME/.local/bin/crowbar-explorer --file-manager" "$service"' "tar: --set-explorer writes the service file"
mkdir -p "$HOME/.local/share/crowbar-explorer" && touch "$HOME/.local/share/crowbar-explorer/settings.txt"
"$HOME/.local/bin/crowbar-explorer-uninstall"
check '[ ! -e "$HOME/.local/bin/crowbar-explorer" ] && [ ! -e "$HOME/.local/bin/crowbar-explorer-uninstall" ]' "tar: program removed"
check '[ ! -e "$HOME/.local/lib/crowbar-explorer" ] && [ ! -e "$HOME/.local/share/applications/crowbar-explorer.desktop" ]' "tar: the rest removed"
check '[ -e "$HOME/.local/share/crowbar-explorer/settings.txt" ]' "tar: settings kept"
check '[ ! -e "$service" ]' "tar: the service file removed"

# 3. The tarball for everyone, then uninstalled with --purge.
sudo "$work/crowbar-explorer-$version-linux-x86_64/install.sh" --system
check '[ -x /usr/local/bin/crowbar-explorer ]' "tar --system: /usr/local/bin/crowbar-explorer"
sudo /usr/local/bin/crowbar-explorer-uninstall
check '[ ! -e /usr/local/bin/crowbar-explorer ] && [ ! -e /usr/local/lib/crowbar-explorer ]' "tar --system: removed"
"$work/crowbar-explorer-$version-linux-x86_64/install.sh"
mkdir -p "$HOME/.cache/crowbar-explorer/thumbs"
"$HOME/.local/bin/crowbar-explorer-uninstall" --purge
check '[ ! -e "$HOME/.local/share/crowbar-explorer" ]' "tar --purge: settings removed"
check '[ ! -e "$HOME/.cache/crowbar-explorer" ]' "tar --purge: cache removed"

# 4. Into a folder given from here, with a space in its name.
cd "$work"
"crowbar-explorer-$version-linux-x86_64/install.sh" --prefix "my apps"
entry="$work/my apps/share/applications/crowbar-explorer.desktop"
check 'grep -qF "Exec=\"$work/my apps/bin/crowbar-explorer\" %f" "$entry"' "tar --prefix: desktop entry with the whole path"
check 'desktop-file-validate "$entry"' "tar --prefix: desktop entry valid"
"my apps/bin/crowbar-explorer-uninstall"
check '[ ! -e "my apps/bin/crowbar-explorer" ] && [ ! -e "$entry" ]' "tar --prefix: removed"
cd "$root"
rm -rf "$work"
echo "All install checks passed"
