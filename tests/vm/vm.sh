#!/usr/bin/env bash
# Boot / control the test VM built by build-image.sh.
#   vm.sh start [name] | ssh [name] cmd... | push [name] src dst | stop [name] | kill [name] | reset [name]
# Each name is a copy-on-write overlay of base.raw, so tests never dirty the base.
set -euo pipefail
VM_DIR=${VM_DIR:?}; cmd=$1; name=${2:-main}; shift 2 || shift $#
port_of() { echo $(( 22000 + $(printf %s "$1" | cksum | cut -d' ' -f1) % 900 )); }
PORT=$(port_of "$name"); D="$VM_DIR/$name"; mkdir -p "$D"
SSH=(ssh -q -i "$VM_DIR/id" -p "$PORT" -o StrictHostKeyChecking=no -o UserKnownHostsFile=/dev/null -o ConnectTimeout=5 -o ServerAliveInterval=15)
case $cmd in
start)
  [ -f "$D/disk.qcow2" ] || qemu-img create -q -f qcow2 -b "$VM_DIR/base.raw" -F raw "$D/disk.qcow2"
  accel=tcg,thread=multi,tb-size=1024; cpu=max; [ -w /dev/kvm ] && { accel=kvm; cpu=host; }
  qemu-system-x86_64 -name "$name" -machine q35 -accel "$accel" -cpu "$cpu" -smp "${VM_CPUS:-4}" -m "${VM_MEM:-5120}" \
    -kernel "$VM_DIR/vmlinuz" \
    -append "root=/dev/vda1 rw console=ttyS0 quiet apparmor=1 security=apparmor mitigations=off systemd.show_status=0" \
    -drive "file=$D/disk.qcow2,if=virtio,cache=unsafe,discard=unmap" \
    -netdev "user,id=n0,hostfwd=tcp:127.0.0.1:$PORT-:22" -device virtio-net-pci,netdev=n0 \
    -device virtio-rng-pci -display none -serial "file:$D/console.log" -pidfile "$D/pid" -daemonize
  ;;&
start|wait)
  for _ in $(seq 1 "${VM_WAIT:-100}"); do "${SSH[@]}" root@127.0.0.1 true 2>/dev/null && exit 0; sleep 2; done
  echo "VM did not come up; see $D/console.log" >&2; exit 1 ;;
ssh) exec "${SSH[@]}" root@127.0.0.1 "$@" ;;
sshdev) exec "${SSH[@]}" dev@127.0.0.1 "$@" ;;
push) exec scp -q -r -i "$VM_DIR/id" -P "$PORT" -o StrictHostKeyChecking=no -o UserKnownHostsFile=/dev/null "$1" "root@127.0.0.1:$2" ;;
pull) exec scp -q -r -i "$VM_DIR/id" -P "$PORT" -o StrictHostKeyChecking=no -o UserKnownHostsFile=/dev/null "root@127.0.0.1:$1" "$2" ;;
stop) "${SSH[@]}" root@127.0.0.1 poweroff || true; p=$(cat "$D/pid"); for _ in $(seq 60); do kill -0 "$p" 2>/dev/null || exit 0; sleep 1; done; kill "$p" ;;
kill) kill -9 "$(cat "$D/pid")" ;;             # power cut
reset) rm -f "$D/disk.qcow2" ;;
port) echo "$PORT" ;;
esac
