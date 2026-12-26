#!/bin/sh
# Runs inside a Fedora container, as root: installs and removes the .rpm
# and the tarball, and starts the app once on a virtual screen.
#   docker run --rm -v "$PWD:/src:ro" -v "$OUT:/out" fedora:latest \
#       sh /src/packaging/linux/test-fedora.sh 1.15.0
set -eu
version="${1:?usage: $0 VERSION}"
src=/src
out=/out
check() { if eval "$1"; then echo "ok: $2"; else echo "FAILED: $2" >&2; exit 1; fi; }

# What a desktop has and the test needs: a virtual screen, software GPU
# drivers, a screenshot tool.
dnf install -yq desktop-file-utils xorg-x11-server-Xvfb mesa-vulkan-drivers \
    mesa-dri-drivers ImageMagick procps-ng tar gzip findutils >/dev/null

# 1. The .rpm, through dnf (it pulls what the package requires).
rpm=$(ls "$src"/target/installer/crowbar-explorer-"$version"-*.x86_64.rpm)
dnf install -yq "$rpm"
check 'command -v crowbar-explorer >/dev/null' "rpm: crowbar-explorer on PATH"
check '[ "$(crowbar-explorer --version)" = "Crowbar Explorer $version" ]' "rpm: version $version"
check 'desktop-file-validate /usr/share/applications/crowbar-explorer.desktop' "rpm: desktop entry valid"
check '[ -f /usr/share/icons/hicolor/256x256/apps/crowbar-explorer.png ]' "rpm: icon"
check '[ -f /usr/share/licenses/crowbar-explorer/LICENSE ]' "rpm: license"
check 'rpm -q --requires crowbar-explorer | grep -q xdg-utils' "rpm: requires xdg-utils"
check 'rpm -q --requires crowbar-explorer | grep -q "libstdc++"' "rpm: requires libstdc++"

export XDG_RUNTIME_DIR=/tmp/runtime-root
mkdir -p "$XDG_RUNTIME_DIR" && chmod 700 "$XDG_RUNTIME_DIR"
Xvfb :99 -screen 0 1280x800x24 >/dev/null 2>&1 &
xvfb=$!
sleep 2
DISPLAY=:99 crowbar-explorer /usr --theme dark >"$out/fedora-app.log" 2>&1 &
app=$!
sleep 12
check 'kill -0 $app 2>/dev/null' "rpm: the app is running after 12 s"
DISPLAY=:99 import -window root "$out/fedora-app.png" || true
kill $app
wait $app 2>/dev/null || true

# Thumbnails: pictures made here, shown in the grid; they go to the
# desktop's shared cache too (128 px for the grid's medium icons), and
# Crowbar's own cache is kept. (EXIF rotation is a unit test: ImageMagick
# writes no EXIF into the pictures it makes.)
pics=/tmp/pictures
mkdir -p "$pics"
im=magick; command -v magick >/dev/null || im=convert
$im -size 1200x800 plasma:fractal "$pics/plasma.jpg"
$im -size 800x800 radial-gradient:orange-none "$pics/glow.png"
$im -size 450x900 gradient:navy-gold "$pics/tall.jpg"
$im -size 640x480 pattern:checkerboard "$pics/checks.gif"
$im -size 640x480 gradient:teal-white "$pics/fade.webp" || echo "no WebP writer: skipped"
$im logo: "$pics/logo.bmp"
# One changed in the last second or two is not shared: it may change again.
touch -d "1 minute ago" "$pics"/*
DISPLAY=:99 crowbar-explorer "$pics" --grid --theme dark >"$out/fedora-grid.log" 2>&1 &
app=$!
sleep 10
check 'kill -0 $app 2>/dev/null' "rpm: the grid is running after 10 s"
DISPLAY=:99 import -window root "$out/fedora-grid.png" || true
kill $app
wait $app 2>/dev/null || true
shared=$(find "$HOME/.cache/thumbnails" -name '*.png' 2>/dev/null | wc -l)
check '[ "$shared" -ge 4 ]' "thumbnails: $shared written to the shared cache"
check '[ -d "$HOME/.cache/crowbar-explorer/thumbs" ]' "thumbnails: Crowbar's own cache in ~/.cache"
kill $xvfb

dnf remove -yq crowbar-explorer
check '[ ! -e /usr/bin/crowbar-explorer ]' "rpm: removed"
check '[ ! -e /usr/share/applications/crowbar-explorer.desktop ]' "rpm: desktop entry removed"

# 2. The tarball, for everyone, on Fedora.
work=$(mktemp -d)
tar -C "$work" -xzf "$src/target/installer/crowbar-explorer-$version-linux-x86_64.tar.gz"
"$work/crowbar-explorer-$version-linux-x86_64/install.sh" --system
check '[ "$(/usr/local/bin/crowbar-explorer --version)" = "Crowbar Explorer $version" ]' "tar --system: runs, version $version"
/usr/local/bin/crowbar-explorer-uninstall
check '[ ! -e /usr/local/bin/crowbar-explorer ] && [ ! -e /usr/local/lib/crowbar-explorer ]' "tar --system: removed"
echo "All Fedora install checks passed"
