#!/bin/sh
# Packs target/release/crowbar with install.sh and uninstall.sh:
#   packaging/linux/make-tarball.sh 1.15.0
# Output: target/installer/crowbar-explorer-<version>-linux-x86_64.tar.gz
set -eu
version="${1:?usage: $0 VERSION}"
root=$(CDPATH= cd -- "$(dirname -- "$0")/../.." && pwd)
name="crowbar-explorer-$version-linux-x86_64"
stage="$root/target/installer/$name"
rm -rf "$stage"
mkdir -p "$stage"
install -m 755 "$root/target/release/crowbar" "$stage/crowbar-explorer"
install -m 755 "$root/packaging/linux/install.sh" "$root/packaging/linux/uninstall.sh" "$stage/"
install -m 644 "$root/packaging/linux/crowbar-explorer.desktop" "$stage/"
install -m 644 "$root/assets/icon-256.png" "$stage/crowbar-explorer.png"
install -m 644 "$root/assets/icon.svg" "$stage/crowbar-explorer.svg"
install -m 644 "$root/LICENSE" "$stage/LICENSE"
install -m 644 "$root/assets/material-icons/LICENSE" "$stage/LICENSE-material-icons"
install -m 644 "$root/assets/fonts/LICENSE-fluent-system-icons.txt" "$stage/LICENSE-fluent-system-icons"
install -m 644 "$root/packaging/linux/LICENSE-unrar.txt" "$stage/LICENSE-unrar"
echo "$version" > "$stage/VERSION"
tar -C "$root/target/installer" -czf "$root/target/installer/$name.tar.gz" "$name"
rm -rf "$stage"
echo "$root/target/installer/$name.tar.gz"
