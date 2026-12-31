#!/bin/bash
# Builds dist/nearo_<version>_<architecture>.deb. See BUILD-LINUX.md.
set -euo pipefail

cd "$(dirname "$(readlink -f "$0")")"
root=$PWD
version=$(sed -n 's/^version = "\(.*\)"/\1/p' linux/Cargo.toml | head -1)
needed_rust=$(sed -n 's/^rust-version = "\(.*\)"/\1/p' linux/Cargo.toml)
architecture=$(dpkg --print-architecture)
output="$root/dist/nearo_${version}_${architecture}.deb"

fail() { echo "build-deb.sh: $*" >&2; exit 1; }

# 1. Check the tools before a long build.
missing=()
for package in build-essential pkg-config dpkg-dev libwebkit2gtk-4.1-dev libayatana-appindicator3-dev libssl-dev; do
    dpkg -s "$package" 2>/dev/null | grep -q '^Status: .* installed$' || missing+=("$package")
done
[ ${#missing[@]} -eq 0 ] || fail "install these first: sudo apt install ${missing[*]}"
command -v cargo >/dev/null || fail "Rust $needed_rust or newer is needed; BUILD-LINUX.md shows how to install it"
rust=$(cargo --version | cut -d' ' -f2)
[ "$(printf '%s\n' "$needed_rust" "$rust" | sort -V | head -1)" = "$needed_rust" ] || fail "Rust $needed_rust or newer is needed, this is $rust"

# 2. Compile.
target=${CARGO_TARGET_DIR:-$root/linux/target}
(cd linux && CARGO_TARGET_DIR="$target" cargo build --release --locked)

# 3. Lay out the package.
stage="$target/deb/nearo"
[ ! -e "$stage" ] || rm -r "$stage"
install -Dm755 "$target/release/nearo" "$stage/usr/bin/nearo"
strip --strip-all --remove-section=.comment "$stage/usr/bin/nearo"
install -Dm644 linux/packaging/nearo.desktop "$stage/usr/share/applications/nearo.desktop"
for size in 16 32 48 64 128 256 512; do
    install -Dm644 "linux/icons/$size.png" "$stage/usr/share/icons/hicolor/${size}x${size}/apps/nearo.png"
done
install -Dm644 linux/packaging/nautilus-nearo.py "$stage/usr/share/nautilus-python/extensions/nearo.py"
install -Dm644 linux/packaging/copyright "$stage/usr/share/doc/nearo/copyright"
install -d "$stage/usr/share/man/man1"
gzip -9nc linux/packaging/nearo.1 > "$stage/usr/share/man/man1/nearo.1.gz"
gzip -9nc linux/packaging/changelog > "$stage/usr/share/doc/nearo/changelog.gz"
install -Dm755 linux/packaging/postinst "$stage/DEBIAN/postinst"
install -Dm755 linux/packaging/prerm "$stage/DEBIAN/prerm"
install -Dm755 linux/packaging/postrm "$stage/DEBIAN/postrm"

# 4. Ask dpkg which packages provide the libraries the program links to.
work="$target/deb/work"
mkdir -p "$work/debian"
echo "Source: nearo" > "$work/debian/control"
libraries=$(cd "$work" && dpkg-shlibdeps -O "$stage/usr/bin/nearo" 2>/dev/null | sed -n 's/^shlibs:Depends=//p')
[ -n "$libraries" ] || fail "dpkg-shlibdeps found no libraries"

# The tray library is loaded while running, so dpkg-shlibdeps can't see it.
cat > "$stage/DEBIAN/control" <<CONTROL
Package: nearo
Version: $version
Architecture: $architecture
Maintainer: shuyaib21 <shuyaib21@users.noreply.github.com>
Installed-Size: $(du -sk --exclude=DEBIAN "$stage" | cut -f1)
Depends: $libraries, libayatana-appindicator3-1, xdg-utils
Recommends: sshfs, pulseaudio-utils, libnotify-bin, python3-nautilus
Suggests: bluez-obexd
Section: net
Priority: optional
Homepage: https://github.com/shuyaib21/nearo
Description: connect your Android phone to your desktop
 Nearo brings your Android phone's notifications, messages, calls, photos and
 files to this computer, and shares files and the clipboard both ways. Your
 phone can also work as a trackpad, keyboard and presentation remote.
 .
 It works with the free KDE Connect app for Android and connects directly over
 your own network, without accounts or servers.
CONTROL
(cd "$stage" && find usr -type f -print0 | sort -z | xargs -0 md5sum > DEBIAN/md5sums)

# 5. Build it.
mkdir -p dist
dpkg-deb --root-owner-group -Zxz --build "$stage" "$output" >/dev/null
echo "Built ${output#"$root"/} ($(du -h "$output" | cut -f1))"
echo "Install it with: sudo apt install ./${output#"$root"/}"
