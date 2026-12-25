#!/usr/bin/env bash
# Install the built binary in a VM like a user would: install.sh <vm>
set -euo pipefail
cd "$(dirname "$0")/../.."; vm=${1:-main}; V=tests/vm/vm.sh
$V ssh "$vm" 'rm -rf /opt/kg/packaging; mkdir -p /opt/kg'
$V push "$vm" "${KANGURO_BIN:-target/debug/kanguro}" /opt/kg/kanguro
$V push "$vm" packaging /opt/kg/
$V push "$vm" tests/e2e /opt/kg/
if [ -n "${VM_PROXY:-}" ]; then $V ssh "$vm" "mkdir -p /etc/systemd/system/kanguro.service.d; printf '[Service]\nEnvironment=https_proxy=$VM_PROXY\n' > /etc/systemd/system/kanguro.service.d/proxy.conf; grep -q https_proxy /etc/environment || echo https_proxy=$VM_PROXY >> /etc/environment"; fi
$V ssh "$vm" 'cd /opt/kg && sh packaging/install.sh --binary ./kanguro'
