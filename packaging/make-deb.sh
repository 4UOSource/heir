#!/bin/sh
# Wraps a static binary into a .deb: make-deb.sh BINARY [OUTPUT_DIR]
set -eu
binary=$1
out=${2:-dist}
root=$(dirname "$0")/..
version=$(sed -n 's/^version = "\(.*\)"/\1/p' "$root/Cargo.toml" | head -1)
arch=$(dpkg --print-architecture)
pkg=$(mktemp -d)
trap 'rm -rf "$pkg"' EXIT
chmod 755 "$pkg"

install -D -m 755 "$binary" "$pkg/usr/bin/heir"
install -d -m 700 "$pkg/etc/heir"
install -m 600 "$root/heir.example.toml" "$pkg/etc/heir/heir.toml"
install -d "$pkg/usr/lib/systemd/system" "$pkg/usr/share/doc/heir" "$pkg/DEBIAN"
sed 's|/usr/local/bin|/usr/bin|' "$root/heir.service" > "$pkg/usr/lib/systemd/system/heir.service"
install -m 644 "$root/README.md" "$root/heir.example.toml" "$pkg/usr/share/doc/heir/"
cat > "$pkg/usr/share/doc/heir/copyright" <<EOF
heir, https://github.com/partilian/heir
Copyright (C) 2026 partilian
License: GPL-2.0-or-later, see /usr/share/common-licenses/GPL-2
EOF
chmod 644 "$pkg/usr/lib/systemd/system/heir.service" "$pkg/usr/share/doc/heir/copyright"

cat > "$pkg/DEBIAN/control" <<EOF
Package: heir
Version: $version-1
Architecture: $arch
Maintainer: partilian <339555751+partilian@users.noreply.github.com>
Section: net
Priority: optional
Homepage: https://github.com/partilian/heir
Description: Keeps a virtual IP on a healthy node, and can explain why
 heir keeps a virtual IP address on a healthy Linux node. When the node that
 holds the address fails, another one takes it over. It speaks VRRP versions 2
 and 3 and works next to keepalived.
EOF
echo /etc/heir/heir.toml > "$pkg/DEBIAN/conffiles"
# The service is neither enabled nor started: it needs a configuration first.
# An upgrade does not restart it: that would move the addresses.
cat > "$pkg/DEBIAN/postinst" <<'EOF'
#!/bin/sh
set -e
if [ -d /run/systemd/system ]; then systemctl daemon-reload; fi
EOF
cat > "$pkg/DEBIAN/prerm" <<'EOF'
#!/bin/sh
set -e
if [ "$1" = remove ] && [ -d /run/systemd/system ]; then systemctl disable --now heir.service || true; fi
EOF
cp "$pkg/DEBIAN/postinst" "$pkg/DEBIAN/postrm"
chmod 755 "$pkg/DEBIAN/postinst" "$pkg/DEBIAN/prerm" "$pkg/DEBIAN/postrm"

mkdir -p "$out"
dpkg-deb --root-owner-group --build "$pkg" "$out/heir_$version-1_$arch.deb"
