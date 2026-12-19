#!/bin/bash
set -euo pipefail
arch=$(dpkg --print-architecture)
machine=$(uname -m)
version=$(awk -F'"' '/^version = "/ {print $2;exit}' Cargo.toml)
root=$(mktemp -d)
pkg=$root/package
source_dir=$PWD
out=$PWD/dist
base=$out/proxyspot-linux-$arch
mkdir -p "$out"
install -Dm755 target/release/proxyspot-ui "$pkg/usr/bin/proxyspot"
install -Dm755 target/release/proxyspot-daemon "$pkg/usr/lib/proxyspot/proxyspot-daemon"
strip "$pkg/usr/bin/proxyspot" "$pkg/usr/lib/proxyspot/proxyspot-daemon"
install -Dm644 packaging/linux/proxyspot.service "$pkg/usr/lib/systemd/system/proxyspot.service"
install -Dm644 packaging/linux/proxyspot.desktop "$pkg/usr/share/applications/proxyspot.desktop"
install -Dm644 packaging/linux/proxyspot.svg "$pkg/usr/share/icons/hicolor/scalable/apps/proxyspot.svg"
file "$pkg/usr/bin/proxyspot"
ldd "$pkg/usr/bin/proxyspot" >"$root/libs"
if grep 'not found' "$root/libs"; then exit 1; fi
cp -a "$pkg" "$root/AppDir"
mkdir "$pkg/DEBIAN"
cat >"$pkg/DEBIAN/control" <<EOF
Package: proxyspot
Version: $version
Architecture: $arch
Maintainer: ProxySpot Contributors <P4TR1CKDEV@users.noreply.github.com>
Section: net
Priority: optional
Depends: systemd, network-manager, iw, nftables, iproute2, dnsmasq-base, libgtk-3-0, libayatana-appindicator3-1, libxdo3, libgl1, libegl1, libxkbcommon0, libxkbcommon-x11-0, libc6 (>= 2.36), adduser
Description: ProxySpot Wi-Fi proxy sharing desktop and service
EOF
cat >"$pkg/DEBIAN/postinst" <<'EOF'
#!/bin/sh
set -e
getent group proxyspot >/dev/null || addgroup --system proxyspot
if [ -d /run/systemd/system ]; then
  systemctl daemon-reload
  systemctl enable proxyspot.service
  systemctl restart proxyspot.service
fi
echo 'Grant access with sudo usermod -aG proxyspot USERNAME and log in again.'
EOF
cat >"$pkg/DEBIAN/prerm" <<'EOF'
#!/bin/sh
set -e
if [ "$1" = remove ] && [ -d /run/systemd/system ]; then
  systemctl disable --now proxyspot.service
fi
EOF
chmod 755 "$pkg/DEBIAN/postinst" "$pkg/DEBIAN/prerm"
dpkg-deb --root-owner-group --build "$pkg" "$base.deb"
dpkg-deb -f "$base.deb" Architecture Version
cat >"$root/proxyspot.spec" <<EOF
Name: proxyspot
Version: $version
Release: 1
Summary: ProxySpot Wi-Fi proxy sharing desktop and service
License: MIT
Requires: NetworkManager-wifi, iw, nftables, iproute, dnsmasq, systemd, gtk3, libxdo, libappindicator-gtk3, libglvnd-glx, libglvnd-egl, libxkbcommon, libxkbcommon-x11
Requires(pre): shadow-utils
%description
Share a proxy over Wi-Fi with ProxySpot.
%install
mkdir -p %{buildroot}
cp -a "$pkg/usr" %{buildroot}/
%pre
getent group proxyspot >/dev/null || groupadd --system proxyspot
%post
systemctl daemon-reload
systemctl enable proxyspot.service
systemctl restart proxyspot.service
echo 'Grant access with sudo usermod -aG proxyspot USERNAME and log in again.'
%preun
if [ "\$1" -eq 0 ]; then systemctl disable --now proxyspot.service; fi
%files
/usr/bin/proxyspot
/usr/lib/proxyspot
/usr/lib/systemd/system/proxyspot.service
/usr/share/applications/proxyspot.desktop
/usr/share/icons/hicolor/scalable/apps/proxyspot.svg
EOF
rpmbuild --define "_topdir $root/rpm" --define "_build_id_links none" --define "debug_package %{nil}" -bb "$root/proxyspot.spec"
cp "$root"/rpm/RPMS/*/proxyspot-*.rpm "$base.rpm"
rpm -qp --queryformat '%{ARCH} %{VERSION}\n' "$base.rpm"

cd "$root"
install -m644 "$pkg/usr/share/applications/proxyspot.desktop" AppDir/
install -m644 "$pkg/usr/share/icons/hicolor/scalable/apps/proxyspot.svg" AppDir/
install -m755 "$source_dir/packaging/linux/install-service.sh" AppDir/
cat >AppDir/AppRun <<'EOF'
#!/bin/sh
exec "$APPDIR/usr/bin/proxyspot" "$@"
EOF
chmod 755 AppDir/AppRun
case "$machine" in
 x86_64) hash=617aa77314d57c8b8e4fae9c3f0b35af7b30d5529cb69e98f64f92510ed98a46 ;;
 aarch64) hash=9a72a744d221576c9347ec074243acc5c3c7568896b12714e0e82e9f0bf47900 ;;
 *) exit 1 ;;
esac
curl -fsSL --retry 3 "https://github.com/AppImage/type2-runtime/releases/download/continuous/runtime-$machine" -o runtime
echo "$hash  runtime" | sha256sum -c -
mksquashfs AppDir image.squashfs -noappend -all-root -comp gzip -no-progress
cat runtime image.squashfs >"$base.AppImage"
chmod 755 "$base.AppImage"
"$base.AppImage" --appimage-extract >/dev/null
cmp squashfs-root/usr/bin/proxyspot "$pkg/usr/bin/proxyspot"
cmp squashfs-root/usr/lib/proxyspot/proxyspot-daemon "$pkg/usr/lib/proxyspot/proxyspot-daemon"
