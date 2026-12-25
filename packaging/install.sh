#!/bin/sh
# Kanguro installer. Never touches Docker, its data or its configuration.
#   install.sh [--binary FILE] [--no-start]
set -eu
REPO=AstroSoftwareMoon/Kanguro
BIN= START=1
while [ $# -gt 0 ]; do case "$1" in
  --binary) BIN=$2; shift 2 ;;
  --no-start) START=0; shift ;;
  *) echo "unknown option $1" >&2; exit 2 ;;
esac; done
[ "$(id -u)" = 0 ] || { echo "Run as root (sudo). For rootless use, copy the binary to ~/.local/bin instead." >&2; exit 1; }
[ "$(uname -s)" = Linux ] || { echo "This installer is for Linux." >&2; exit 1; }
HERE=$(cd "$(dirname "$0")" 2>/dev/null && pwd || echo /nonexistent)
TMP=$(mktemp -d); trap 'rm -rf "$TMP"' EXIT
if [ -z "$BIN" ]; then
  case "$(uname -m)" in x86_64) A=x86_64 ;; aarch64 | arm64) A=aarch64 ;; *) echo "unsupported architecture $(uname -m)" >&2; exit 1 ;; esac
  URL=${KANGURO_URL:-https://github.com/$REPO/releases/latest/download}
  echo "Downloading Kanguro for $A"
  curl -fsSL -o "$TMP/k.tar.gz" "$URL/kanguro-linux-$A.tar.gz"
  curl -fsSL -o "$TMP/SHA256SUMS" "$URL/SHA256SUMS"
  want=$(awk -v f="kanguro-linux-$A.tar.gz" '$2 == f || $2 == "*" f {print $1}' "$TMP/SHA256SUMS")
  got=$(sha256sum "$TMP/k.tar.gz" | cut -d' ' -f1)
  [ -n "$want" ] && [ "$want" = "$got" ] || { echo "Checksum mismatch: the download is damaged or was altered. Nothing was installed." >&2; exit 1; }
  tar xzf "$TMP/k.tar.gz" -C "$TMP"; BIN=$TMP/kanguro HERE=$TMP
fi
"$BIN" version >/dev/null 2>&1 || "$BIN" --version >/dev/null || { echo "The binary does not run on this machine." >&2; exit 1; }
missing=
command -v nft >/dev/null || missing="$missing nftables"
command -v iptables >/dev/null || missing="$missing iptables"
if [ -n "$missing" ] && command -v apt-get >/dev/null; then apt-get install -y $missing; missing=; fi
[ -z "$missing" ] || { echo "Install these first:$missing" >&2; exit 1; }
# Replace by rename: a running daemon and running containers keep the old file.
install -m 755 "$BIN" /usr/bin/.kanguro.new && mv -f /usr/bin/.kanguro.new /usr/bin/kanguro
if [ -d /run/systemd/system ]; then
  for u in kanguro.socket kanguro.service kanguro-containers.service; do install -m 644 "$HERE/systemd/$u" "/etc/systemd/system/$u"; done
  systemctl daemon-reload
  if [ $START = 1 ]; then
    systemctl enable --quiet kanguro.socket kanguro.service kanguro-containers.service
    systemctl start kanguro.socket kanguro-containers.service; systemctl restart kanguro.service
  fi
fi
# Ubuntu 23.10+ blocks unprivileged user namespaces unless a profile allows them.
if [ -d /etc/apparmor.d ] && [ -e /proc/sys/kernel/apparmor_restrict_unprivileged_userns ]; then
  install -m 644 "$HERE/apparmor/kanguro" /etc/apparmor.d/kanguro && apparmor_parser -r /etc/apparmor.d/kanguro 2>/dev/null || true
fi
mkdir -p /usr/share/bash-completion/completions /usr/share/zsh/vendor-completions /usr/share/fish/vendor_completions.d
kanguro completion bash > /usr/share/bash-completion/completions/kanguro
kanguro completion zsh > /usr/share/zsh/vendor-completions/_kanguro
kanguro completion fish > /usr/share/fish/vendor_completions.d/kanguro.fish
echo "Kanguro is installed. Try: kanguro run --rm alpine echo hello"
command -v docker >/dev/null && echo "Docker found: 'kanguro switch --dry-run' shows how to move your containers. Nothing changes until you confirm." || true
