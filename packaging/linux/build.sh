#!/usr/bin/env bash
# Native Debian/Ubuntu build, after:
# cargo build --locked --release --manifest-path desktop/Cargo.toml
set -euo pipefail
cd "$(dirname "$0")/../.."
umask 022

binary=desktop/target/release/airhand
version=$(awk -F '"' '/^version[[:space:]]*=/ {print $2; exit}' desktop/Cargo.toml)
if [[ ! "$version" =~ ^[0-9]+\.[0-9]+\.[0-9]+(-rc\.[0-9]+)?$ ]]; then
  echo "Invalid desktop version: $version" >&2
  exit 1
fi
# dpkg sorts ~rc.N before the final version. Keep the GitHub filename in SemVer.
deb_version=${version/-rc./~rc.}
native=$(dpkg --print-architecture)
machine=$(LC_ALL=C readelf -h "$binary" | awk '/Machine:/ {print $NF}')
case "$native:$machine" in
  amd64:X86-64) arch=x64 ;;
  arm64:AArch64) arch=arm64 ;;
  *) echo "Unsupported or mismatched architecture: $native / $machine" >&2; exit 1 ;;
esac

mkdir -p dist
stage=$(mktemp -d dist/.airhand-linux.XXXXXXXX)
trap 'rm -rf "$stage"' EXIT
pkg="$stage/debian/airhand"
install -Dm644 packaging/linux/control "$stage/debian/control"
install -Dm755 packaging/linux/prerm "$pkg/DEBIAN/prerm"
install -Dm755 "$binary" "$pkg/usr/bin/airhand"
install -Dm755 packaging/linux/airhand-headless.sh "$pkg/usr/bin/airhand-headless"
# Wayland looks for <app_id>.desktop; the final "desktop" in the ID is part of its name.
app_id=app.airhand.desktop
install -Dm644 packaging/linux/airhand.desktop "$pkg/usr/share/applications/$app_id.desktop"
icons="$pkg/usr/share/icons/hicolor"
for size in 32x32 64x64 128x128 256x256 512x512; do
  install -Dm644 "assets/icons/$size.png" "$icons/$size/apps/airhand.png"
done
install -Dm644 LICENSE "$pkg/usr/share/doc/airhand/copyright"
install -m644 assets/licenses/*.txt "$pkg/usr/share/doc/airhand/"

name="Airhand_${version}_linux-${arch}.deb"
(
  cd "$stage"
  printf 'airhand (%s) unstable; urgency=medium\n\n  * Release %s.\n\n -- Airhand contributors <sqlpxc@users.noreply.github.com>  %s\n' \
    "$deb_version" "$version" "$(date -R)" > debian/changelog
  # control adds runtime-loaded plugins, portals and helpers not in DT_NEEDED.
  dpkg-shlibdeps debian/airhand/usr/bin/airhand
  dpkg-gencontrol -pairhand -Pdebian/airhand
  dpkg-deb --root-owner-group --build debian/airhand "$name"
  dpkg-deb --info "$name"
)
mv "$stage/$name" dist/
printf 'Built dist/%s\n' "$name"
