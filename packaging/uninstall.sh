#!/bin/sh
# Remove Kanguro. Data is kept unless you confirm its deletion.
#   uninstall.sh [--delete-data]
set -eu
[ "$(id -u)" = 0 ] || { echo "Run as root (sudo)." >&2; exit 1; }
if [ "${1:-}" = --delete-data ]; then
  printf 'This deletes every image, container and VOLUME in /var/lib/kanguro. Type "delete" to confirm: '
  read -r a; [ "$a" = delete ] || { echo "Nothing was done."; exit 1; }
fi
if command -v kanguro >/dev/null; then kanguro __shutdown || true; fi
if [ -d /run/systemd/system ]; then
  systemctl disable --now --quiet kanguro.service kanguro.socket kanguro-containers.service 2>/dev/null || true
fi
# Last, or the service would put its firewall rules back.
if command -v kanguro >/dev/null; then kanguro __teardown || true; fi
rm -f /etc/systemd/system/kanguro.socket /etc/systemd/system/kanguro.service /etc/systemd/system/kanguro-containers.service
[ -d /run/systemd/system ] && systemctl daemon-reload
[ -f /etc/apparmor.d/kanguro ] && { apparmor_parser -R /etc/apparmor.d/kanguro 2>/dev/null || true; rm -f /etc/apparmor.d/kanguro; }
rm -f /usr/bin/kanguro /usr/share/bash-completion/completions/kanguro /usr/share/zsh/vendor-completions/_kanguro /usr/share/fish/vendor_completions.d/kanguro.fish
rm -rf /run/kanguro
if [ "${1:-}" = --delete-data ]; then rm -rf /var/lib/kanguro; echo "Kanguro and its data were removed."; else echo "Kanguro was removed. Your data is still in /var/lib/kanguro."; fi
