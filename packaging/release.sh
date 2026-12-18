#!/usr/bin/env bash
# Build the x86-64 tarball and Debian package from the same locked executable.
set -euo pipefail
export LC_ALL=C
umask 022
cd "$(dirname "$0")/.."
app=reisland
version=$(sed -n 's/^version = "\(.*\)"/\1/p' Cargo.toml)
test "$(uname -m)" = x86_64
if [[ "$(rustc -V)" != "$(< LICENSES/Rust-version.txt)" ]]; then
    echo "Refresh the notices for the active Rust compiler before packaging." >&2
    exit 1
fi

test "$(rustc -vV | sed -n 's/^host: //p')" = x86_64-unknown-linux-gnu
cargo build --release --locked
binary="${CARGO_TARGET_DIR:-target}/release/$app"
test "$("$binary" --version | awk '{print $NF}')" = "$version"
if ! readelf -d "$binary" | grep -F '[libssl.so.3]' >/dev/null; then
    echo "The Debian and tar releases require an OpenSSL 3 build." >&2
    exit 1
fi
tmp=$(mktemp -d)
trap 'rm -rf -- "$tmp"' EXIT
pkg="$tmp/pkg"
doc="$pkg/usr/share/doc/$app"
mkdir -p "$pkg/DEBIAN" "$doc/LICENSES" "$tmp/tar" dist
install -Dm755 "$binary" "$pkg/usr/bin/$app"
install -m644 README.md LICENSE "$doc/"
install -m644 LICENSES/* "$doc/LICENSES/"
install -m644 LICENSE "$doc/copyright"

cp "$pkg/usr/bin/$app" "$tmp/tar/"
cp -r "$doc"/{README.md,LICENSE,LICENSES} "$tmp/tar/"
tar --sort=name --owner=0 --group=0 --numeric-owner \
    -C "$tmp/tar" -czf dist/linux-x86_64.tar.gz "$app" README.md LICENSE LICENSES

cat > "$pkg/DEBIAN/control" <<EOF
Package: $app
Version: ${version/-/\~}-1
Architecture: amd64
Section: utils
Priority: optional
Maintainer: Andrej "Reko" Revák <169574784+RekoSK@users.noreply.github.com>
Installed-Size: $(du -sk "$pkg/usr" | cut -f1)
Depends: libatk1.0-0t64, libc6 (>= 2.39), libcairo2, libgcc-s1, libgdk-pixbuf-2.0-0, libglib2.0-0t64, libgtk-3-0t64 (>= 3.24), libgtk-layer-shell0 (>= 0.6.0), libpango-1.0-0, libpangocairo-1.0-0, libwayland-client0, libssl3t64 (>= 3.0.0)
Suggests: recircles (>= 2.0.0), janodi, network-manager, bluez
Homepage: https://github.com/RekoSK/ReIsland
Description: workspace indicator and quick settings for Hyprland
 Check the time, switch workspaces and open quick settings from the top
 of the screen. Send and receive files on the local network with LocalSend.
 .
 A Wayland compositor with layer-shell support is required.
EOF
(cd "$pkg" && find usr -type f -print0 | sort -z | xargs -0 md5sum > DEBIAN/md5sums)
dpkg-deb --root-owner-group -Zxz --build "$pkg" dist/linux-amd64.deb
(cd dist && sha256sum linux-amd64.deb linux-x86_64.tar.gz > SHA256SUMS)
