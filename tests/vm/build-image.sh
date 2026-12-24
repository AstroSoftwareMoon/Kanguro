#!/usr/bin/env bash
# Build a disposable QEMU disk for the end-to-end tests: Ubuntu + systemd +
# cgroup v2 + a stock Docker. Nothing here touches the host's own Docker.
#
#   VM_DIR=/path/to/workdir tests/vm/build-image.sh
#
# Needs root (loop mount + chroot), qemu-img and an Ubuntu cloud image, which is
# downloaded when missing.
set -euo pipefail
VM_DIR=${VM_DIR:?set VM_DIR to a scratch directory}
RELEASE=${RELEASE:-noble}
IMG_URL=${IMG_URL:-https://cloud-images.ubuntu.com/minimal/releases/noble/release/ubuntu-24.04-minimal-cloudimg-amd64.img}
SRC="$VM_DIR/$(basename "$IMG_URL")"
RAW="$VM_DIR/base.raw"
MNT="$VM_DIR/mnt"
EXTRA_PKGS=${EXTRA_PKGS:-}

mkdir -p "$VM_DIR" "$MNT"
[ -f "$SRC" ] || curl -fsSL -o "$SRC" "$IMG_URL"
[ -f "$VM_DIR/id" ] || ssh-keygen -q -t ed25519 -N '' -f "$VM_DIR/id"

qemu-img convert -O raw "$SRC" "$RAW"
truncate -s "${DISK_SIZE:-24G}" "$RAW"
LOOP=$(losetup --find --show --partscan "$RAW")
cleanup() {
  for m in dev/pts dev proc sys boot; do umount -l "$MNT/$m" 2>/dev/null || true; done
  umount "$MNT" 2>/dev/null || true
  losetup -d "$LOOP" 2>/dev/null || true
}
trap cleanup EXIT
growpart "$LOOP" 1 || sgdisk -e -d 1 -n 1:0:0 "$LOOP" || true
partprobe "$LOOP" || true
sleep 1
PART="${LOOP}p1"
if [ ! -b "$PART" ]; then # no udev in containers: create the nodes by hand
  for p in /sys/block/"$(basename "$LOOP")"/"$(basename "$LOOP")"p*; do
    IFS=: read -r maj min < "$p/dev"; mknod "/dev/$(basename "$p")" b "$maj" "$min" || true
  done
fi
e2fsck -fy "$PART" >/dev/null 2>&1 || true
resize2fs "$PART"
mount "$PART" "$MNT"
BOOT=$(ls "${LOOP}"p16 "${LOOP}"p13 2>/dev/null | head -1 || true)
[ -n "$BOOT" ] && mount "$BOOT" "$MNT/boot" || true

mount -t proc proc "$MNT/proc"; mount -t sysfs sys "$MNT/sys"; mount --bind /dev "$MNT/dev"; mount --bind /dev/pts "$MNT/dev/pts"
rm -f "$MNT/etc/resolv.conf"; cp /etc/resolv.conf "$MNT/etc/resolv.conf"
if [ -n "${EXTRA_CA:-}" ]; then cp "$EXTRA_CA" "$MNT/usr/local/share/ca-certificates/extra.crt"; fi
if [ -n "${APT_CONF:-}" ]; then cp "$APT_CONF" "$MNT/etc/apt/apt.conf.d/99-test"; fi

chroot "$MNT" /usr/bin/env -i PATH=/usr/sbin:/usr/bin:/sbin:/bin HOME=/root DEBIAN_FRONTEND=noninteractive \
  ${https_proxy:+https_proxy=$https_proxy} bash -euxc "
  apt-get update -qq
  printf '#!/bin/sh\nexit 101\n' > /usr/sbin/policy-rc.d; chmod +x /usr/sbin/policy-rc.d
  apt-get install -y -qq --no-install-recommends linux-image-virtual openssh-server iproute2 iptables nftables docker.io docker-compose-v2 \
     curl jq python3 ca-certificates apparmor uidmap passt socat netcat-openbsd dnsutils conntrack strace dbus-user-session $EXTRA_PKGS
  update-ca-certificates
  rm -f /usr/sbin/policy-rc.d
  mkdir -p /root/.ssh; echo '$(cat "$VM_DIR/id.pub")' > /root/.ssh/authorized_keys; chmod 600 /root/.ssh/authorized_keys
  touch /etc/cloud/cloud-init.disabled
  systemctl enable ssh; systemctl disable snapd.service snapd.socket apt-daily.timer apt-daily-upgrade.timer unattended-upgrades 2>/dev/null || true
  printf '[Match]\nName=en* eth*\n[Network]\nDHCP=yes\n' > /etc/systemd/network/10-all.network
  systemctl enable systemd-networkd; ssh-keygen -A
  echo kanguro-vm > /etc/hostname
  useradd -m -s /bin/bash dev || true
  mkdir -p /home/dev/.ssh; cp /root/.ssh/authorized_keys /home/dev/.ssh/; chown -R dev:dev /home/dev/.ssh
  ls -1 /boot
"
ln -sf /run/systemd/resolve/stub-resolv.conf "$MNT/etc/resolv.conf"
# Ubuntu kernels have virtio-blk and ext4 built in, so no initramfs is needed.
cp "$(ls "$MNT"/boot/vmlinuz-* | sort -V | tail -1)" "$VM_DIR/vmlinuz"
echo "image ready: $RAW"
