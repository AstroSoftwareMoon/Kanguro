#!/usr/bin/env bash
# Build .deb and .rpm without extra tools beyond dpkg-deb and rpmbuild.
#   deb-rpm.sh <binary> <version> <x86_64|aarch64> <output folder>
set -euo pipefail
BIN=$(realpath "$1"); VERSION=$2; ARCH=$3; OUT=$(mkdir -p "$4" && realpath "$4"); HERE=$(cd "$(dirname "$0")" && pwd)
case $ARCH in x86_64) DEB=amd64 ;; aarch64) DEB=arm64 ;; *) echo "unknown architecture $ARCH" >&2; exit 1 ;; esac
export SOURCE_DATE_EPOCH=${SOURCE_DATE_EPOCH:-$(git -C "$HERE" log -1 --format=%ct 2>/dev/null || date +%s)}
T=$(mktemp -d); trap 'rm -rf "$T"' EXIT; R=$T/root
install -Dm755 "$BIN" "$R/usr/bin/kanguro"
for u in kanguro.socket kanguro.service kanguro-containers.service; do install -Dm644 "$HERE/systemd/$u" "$R/usr/lib/systemd/system/$u"; done
install -Dm644 "$HERE/apparmor/kanguro" "$R/etc/apparmor.d/kanguro"
if "$BIN" --version >/dev/null 2>&1; then  # not when packaging for another processor
  mkdir -p "$R/usr/share/bash-completion/completions" "$R/usr/share/zsh/vendor-completions" "$R/usr/share/fish/vendor_completions.d"
  "$BIN" completion bash > "$R/usr/share/bash-completion/completions/kanguro"
  "$BIN" completion zsh > "$R/usr/share/zsh/vendor-completions/_kanguro"
  "$BIN" completion fish > "$R/usr/share/fish/vendor_completions.d/kanguro.fish"
fi
for f in LICENSE NOTICE README.md SECURITY.md CHANGELOG.md; do [ -f "$HERE/../$f" ] && install -Dm644 "$HERE/../$f" "$R/usr/share/doc/kanguro/$f"; done

# Scripts shared by both formats. Data in /var/lib/kanguro is never deleted here.
POSTINST='if [ -d /run/systemd/system ]; then
  systemctl daemon-reload
  systemctl enable --quiet kanguro.socket kanguro.service kanguro-containers.service || true
  systemctl start kanguro.socket kanguro-containers.service || true
  systemctl restart kanguro.service || true
fi
if [ -e /proc/sys/kernel/apparmor_restrict_unprivileged_userns ] && command -v apparmor_parser >/dev/null; then apparmor_parser -r /etc/apparmor.d/kanguro 2>/dev/null || true; fi'
PRERM='if [ -d /run/systemd/system ]; then systemctl disable --now kanguro.socket kanguro.service kanguro-containers.service || true; fi
kanguro __teardown || true
echo "Containers were stopped. Images, volumes and settings stay in /var/lib/kanguro and /etc/kanguro."'

D=$T/deb; cp -a "$R" "$D"; mkdir -p "$D/DEBIAN"
cat > "$D/DEBIAN/control" <<X
Package: kanguro
Version: $VERSION
Architecture: $DEB
Maintainer: Kanguro contributors <noreply@github.com>
Section: admin
Priority: optional
Homepage: https://github.com/AstroSoftwareMoon/Kanguro
Installed-Size: $(du -sk "$R" | cut -f1)
Depends: libc6 (>= 2.35), libseccomp2 (>= 2.5), iptables, nftables
Recommends: ca-certificates, passt, uidmap, apparmor
Description: Container engine: your apps, in a pouch
 Runs, builds and manages OCI containers. Compatible with Docker's command
 line, API and Compose files, and moves existing Docker installations over with
 one command and a way back. Does not replace or modify Docker.
X
echo /etc/apparmor.d/kanguro > "$D/DEBIAN/conffiles"
printf '#!/bin/sh\nset -e\n[ "$1" = configure ] || exit 0\n%s\n' "$POSTINST" > "$D/DEBIAN/postinst"
printf '#!/bin/sh\nset -e\n[ "$1" = remove ] || exit 0\n%s\n' "$PRERM" > "$D/DEBIAN/prerm"
printf '#!/bin/sh\nset -e\n[ -d /run/systemd/system ] && systemctl daemon-reload || true\n' > "$D/DEBIAN/postrm"
chmod 755 "$D/DEBIAN/postinst" "$D/DEBIAN/prerm" "$D/DEBIAN/postrm"
dpkg-deb --root-owner-group -Zxz --build "$D" "$OUT/kanguro_${VERSION}_$DEB.deb"

command -v rpmbuild >/dev/null || { echo "rpmbuild not found: .rpm skipped" >&2; exit 0; }
cat > "$T/kanguro.spec" <<X
Name: kanguro
Version: ${VERSION//-/\~}
Release: 1
Summary: Container engine: your apps, in a pouch
License: Apache-2.0
URL: https://github.com/AstroSoftwareMoon/Kanguro
AutoReqProv: no
Requires: glibc >= 2.35, libseccomp >= 2.5, iptables, nftables
Recommends: ca-certificates, passt, shadow-utils
%global __os_install_post %{nil}
%global debug_package %{nil}
%description
Runs, builds and manages OCI containers. Compatible with Docker's command line,
API and Compose files, and moves existing Docker installations over.
%install
cp -a $R/. %{buildroot}/
%post
$POSTINST
%preun
[ "\$1" = 0 ] || exit 0
$PRERM
%files
$(cd "$R" && find . -type f -o -type l | sed 's/^\.//; s/^\/etc/%config(noreplace) \/etc/')
X
rpmbuild -bb --quiet --target "$ARCH" --define "_topdir $T/rpm" --define "_build_id_links none" "$T/kanguro.spec"
find "$T/rpm/RPMS" -name '*.rpm' -exec cp {} "$OUT/" \;
