#!/usr/bin/env bash
# Run the end-to-end suites on a stock cloud image, with the distribution's own kernel and
# packages (Debian, Ubuntu, ...): stock.sh <image.qcow2> <port> [suite...]
# KANGURO_BIN is the binary to test. Uses KVM if there is one.
set -euo pipefail
IMG=$(realpath "$1") PORT=$2; shift 2; BIN=$(realpath "${KANGURO_BIN:?}"); E2E=$(cd "$(dirname "$0")/../e2e" && pwd); D=$(dirname "$IMG")
[ -f "$D/key" ] || ssh-keygen -q -t ed25519 -N '' -f "$D/key"
SSH=(ssh -q -i "$D/key" -p "$PORT" -o StrictHostKeyChecking=no -o UserKnownHostsFile=/dev/null -o ConnectTimeout=5 root@127.0.0.1)
if ! "${SSH[@]}" true 2>/dev/null; then
  printf '#cloud-config\ndisable_root: false\nssh_authorized_keys: ["%s"]\nusers: [{name: root, ssh_authorized_keys: ["%s"]}]\n' "$(cat "$D/key.pub")" "$(cat "$D/key.pub")" > "$D/user-data"
  printf 'instance-id: kg1\nlocal-hostname: stock\n' > "$D/meta-data"; cloud-localds "$D/seed.iso" "$D/user-data" "$D/meta-data"
  [ -f "$D/disk.qcow2" ] || qemu-img create -q -f qcow2 -b "$IMG" -F qcow2 "$D/disk.qcow2" 16G
  accel=tcg,thread=multi; cpu=max; [ -w /dev/kvm ] && { accel=kvm; cpu=host; }
  qemu-system-x86_64 -name stock -machine q35 -accel "$accel" -cpu "$cpu" -smp 4 -m 4096 -drive "file=$D/disk.qcow2,if=virtio,cache=unsafe" -drive "file=$D/seed.iso,if=virtio,format=raw" \
    -netdev "user,id=n0,hostfwd=tcp:127.0.0.1:$PORT-:22" -device virtio-net-pci,netdev=n0 -device virtio-rng-pci -display none -serial "file:$D/console.log" -pidfile "$D/pid" -daemonize
  for _ in $(seq "${VM_WAIT:-40}"); do "${SSH[@]}" true 2>/dev/null && break; sleep 2; done
fi
"${SSH[@]}" 'mkdir -p /opt/kg; . /etc/os-release; echo "$PRETTY_NAME, kernel $(uname -r), $(nft --version 2>&1), cgroup $(stat -fc %T /sys/fs/cgroup), apparmor $(cat /sys/module/apparmor/parameters/enabled 2>/dev/null)"'
tar -C "$E2E" -cf - . | "${SSH[@]}" 'mkdir -p /opt/kg/e2e && tar -C /opt/kg/e2e -xf -'; "${SSH[@]}" 'cat > /opt/kg/k.new && chmod +x /opt/kg/k.new && mv /opt/kg/k.new /opt/kg/kanguro' < "$BIN"
for s in "$@"; do "${SSH[@]}" "cd /opt/kg && ${VM_ENV:-} KANGURO_BIN=/opt/kg/kanguro bash e2e/$s.sh" 2>&1 | grep -E 'FAIL|expected|missing|passed' || true; done
