#!/usr/bin/env bash
# Pull the plug in the middle of a switch and check that, after booting, every
# service runs in exactly one engine. powercut.sh <vm>
set -uo pipefail
cd "$(dirname "$0")/../.."; vm=${1:-mig}; V="tests/vm/vm.sh"; r() { $V ssh "$vm" "$@"; }
fail=0; check() { if [ "$2" = "$3" ]; then echo "  ok   $1"; else echo "  FAIL $1: expected [$2] got [$3]"; fail=1; fi; }
r 'docker ps -aq | xargs -r docker rm -fv; docker volume prune -af; kanguro ps -aq | xargs -r kanguro rm -f; rm -rf /var/lib/kanguro/switch' >/dev/null 2>&1
r 'for i in 1 2 3; do docker run -d --stop-timeout 2 --name svc$i --restart always -v vol$i:/data -p $((29000+i)):80 busybox sh -c "[ -f /data/n ] || echo original-$i > /data/n; exec httpd -f -p 80 -h /data" >/dev/null; done; docker exec svc2 sh -c "dd if=/dev/urandom of=/data/big bs=1M count=60 2>/dev/null"; sync; docker ps --format "{{.Names}}" | sort | xargs'
H=$(r 'sha256sum < $(docker volume inspect -f "{{.Mountpoint}}" vol2)/big')
echo "== power cut while moving svc2"
r 'nohup kanguro switch --yes > /root/switch.log 2>&1 & while ! grep -q "\"name\":\"svc2\".*\"phase\":\"moving\"" /var/lib/kanguro/switch/journal.json 2>/dev/null; do sleep 0.05; done; sleep '"${DELAY:-2}"
r 'tail -2 /root/switch.log; kanguro switch status' ; $V kill "$vm"; sleep 1
$V start "$vm"; for _ in $(seq 60); do [ "$(r 'systemctl is-system-running')" = starting ] || break; sleep 2; done
echo "== after booting"
for _ in $(seq 40); do n=$(r '(docker ps --format "{{.Names}}"; kanguro ps --format "{{.Names}}") | sort | xargs'); [ "$n" = "svc1 svc2 svc3" ] && break; sleep 3; done
check "each service runs exactly once" "svc1 svc2 svc3" "$n"
check "all of them answer" "original-1 original-2 original-3" "$(r 'for i in 1 2 3; do curl -s -m 5 127.0.0.1:$((29000+i))/n; done | xargs')"
r 'kanguro switch status; journalctl -b -u kanguro --no-pager | grep -iE "switch|interrupted|Docker" | tail -4'
echo "== finish the switch"
r 'kanguro switch --yes 2>&1 | tail -3'
check "all in Kanguro" "svc1 svc2 svc3" "$(r 'kanguro ps --format "{{.Names}}" | sort | xargs')"
check "none in Docker" "" "$(r 'docker ps --format "{{.Names}}" | xargs')"
check "large file identical" "$H" "$(r 'sha256sum < $(kanguro volume inspect -f "{{.Mountpoint}}" vol2)/big')"
echo "== reboot after switching"
r 'reboot' ; sleep 8; $V wait "$vm"; for _ in $(seq 40); do n=$(r 'kanguro ps --format "{{.Names}}" | sort | xargs'); [ "$n" = "svc1 svc2 svc3" ] && break; sleep 3; done
check "they start in Kanguro only" "svc1 svc2 svc3 /" "$n /$(r 'docker ps --format "{{.Names}}" | xargs')"
echo "== disk full"
r 'kanguro switch rollback --yes >/dev/null 2>&1; kanguro volume rm vol2 >/dev/null 2>&1; F=$(df --output=avail -B1M /var/lib | tail -1); fallocate -l $((F-40))M /var/lib/filler; kanguro switch --yes --only svc2 2>&1 | tail -2; rm -f /var/lib/filler'
check "service stays in Docker" "svc1 svc2 svc3" "$(r 'docker ps --format "{{.Names}}" | sort | xargs')"
[ $fail = 0 ] && echo "powercut: passed" || echo "powercut: FAILED"; exit $fail
