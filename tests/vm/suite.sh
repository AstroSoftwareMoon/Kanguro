#!/usr/bin/env bash
# Copy the binary and run end-to-end suites inside the VM: suite.sh <vm> <suite>...
set -euo pipefail
cd "$(dirname "$0")/../.."; vm=$1; shift
BIN=${KANGURO_BIN:-target/debug/kanguro}
V=tests/vm/vm.sh
$V ssh "$vm" 'mkdir -p /opt/kg/bin'
$V push "$vm" "$BIN" /opt/kg/bin/kanguro.new; $V ssh "$vm" 'mv -f /opt/kg/bin/kanguro.new /opt/kg/bin/kanguro'
$V push "$vm" tests/e2e /opt/kg/
for s in "$@"; do $V ssh "$vm" "cd /opt/kg && ${VM_ENV:-} KANGURO_BIN=/opt/kg/bin/kanguro bash e2e/$s.sh"; done
