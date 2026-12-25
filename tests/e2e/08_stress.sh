#!/usr/bin/env bash
# Hard cases: many containers at once, killed daemon and supervisor, network cut.
. "$(dirname "$0")/lib.sh"
purge; $K network rm crowd >/dev/null 2>&1; $K pull -q $ALPINE busybox >/dev/null || exit 1; D=$(mktemp -d); cd "$D" || exit 1
N=${CROWD:-100}

echo "== $N containers at once"
$K network create crowd >/dev/null; T=$(date +%s%N)
for i in $(seq "$N"); do $K run -d --name "c$i" --network crowd busybox sh -c "echo up-$i; exec sleep 1000" >/dev/null 2>"err$i" & done; wait
echo "       $(((($(date +%s%N) - T)) / 1000000)) ms"
eq "all running" "$N" "$($K ps -q | wc -l)"; eq "no errors" "" "$(cat err* | head -3)"
eq "addresses are all different" "$N" "$($K ps -q | xargs "$K" inspect -f '{{range .NetworkSettings.Networks}}{{.IPAddress}}{{end}}' | sort -u | wc -l)"
eq "each has its own output" "up-$N" "$($K logs "c$N")"
eq "names resolve" 0 "$($K exec c1 ping -c1 -W2 "c$N" >/dev/null 2>&1; echo $?)"
T=$(date +%s%N); $K ps -q | xargs -P 16 -n 5 "$K" rm -f >/dev/null 2>&1; echo "       removed in $(((($(date +%s%N) - T)) / 1000000)) ms"
eq "all removed" 0 "$($K ps -aq | wc -l)"; $K network rm crowd >/dev/null; eq "network removed" 0 $?

echo "== the daemon dies"
start_daemon() { mkdir -p "$KANGURO_RUN"; "$K" daemon >"$D/daemon.log" 2>&1 & DP=$!; until_ok 10 curl -sf --unix-socket "$KANGURO_RUN/kanguro.sock" http://x/_ping; }
start_daemon; $K run -d --name live -p 127.0.0.1:18400:80 busybox sh -c 'mkdir /w; echo alive > /w/index.html; exec httpd -f -p 80 -h /w' >/dev/null; P=$($K inspect -f '{{.State.Pid}}' live); until_ok 5 curl -sf http://127.0.0.1:18400
curl -sN --unix-socket "$KANGURO_RUN/kanguro.sock" "http://x/containers/live/stats" >/dev/null & CP=$!
kill -9 $DP; wait $DP 2>/dev/null; kill $CP 2>/dev/null; eq "service keeps answering" "alive" "$(curl -s -m 3 http://127.0.0.1:18400)"
start_daemon; eq "same process after it returns" "$P" "$($K inspect -f '{{.State.Pid}}' live)"
$K restart -t 0 live >/dev/null; until_ok 5 curl -sf http://127.0.0.1:18400; eq "and it can manage it" "alive" "$(curl -s -m 3 http://127.0.0.1:18400)"

echo "== clients that hang up during a silent stream"
fds() { ls "/proc/$DP/fd" | wc -l; }
$K run -d --name quiet busybox sleep 1000 >/dev/null; $K create --name never busybox true >/dev/null; sleep 0.5; F=$(fds)
for p in "containers/quiet/logs?follow=1&stdout=1" events "containers/never/stats" "containers/quiet/wait"; do
  m=GET; case $p in *wait) m=POST ;; esac
  for _ in 1 2 3 4 5; do curl -sN -X $m --max-time 1 --unix-socket "$KANGURO_RUN/kanguro.sock" "http://x/$p" >/dev/null & done
done
wait $(jobs -p | grep -v "^$DP$"); $K rm -f quiet never >/dev/null; sleep 1.5; eq "the daemon lets go of them" 1 "$([ "$(fds)" -le $((F + 1)) ] && echo 1 || echo "$F -> $(fds)")"

echo "== the supervisor dies"
$K run -d --name orphan --restart always busybox sh -c 'date +%s%N; exec sleep 1000' >/dev/null; sleep 0.5; C=$($K inspect -f '{{.State.Pid}}' orphan); ID=$($K inspect -f '{{.Id}}' orphan)
kill -9 "$(pgrep -f "__shim $ID" | head -1)"; gone() { case "$(ps -o stat= -p "$C")" in ""|Z*) return 0 ;; *) return 1 ;; esac; }
until_ok 10 gone; eq "its container does not run unattended" 0 $?
until_ok 20 sh -c "[ \"\$($K inspect -f '{{.State.Running}}' orphan)\" = true ]"; eq "the daemon starts it again" "true" "$($K inspect -f '{{.State.Running}}' orphan)"
$K rm -f orphan live >/dev/null; kill $DP; wait $DP 2>/dev/null

echo "== the network is cut in the middle of a pull"
$K run -d --name reg -p 127.0.0.1:15000:5000 registry:2 >/dev/null 2>&1; until_ok 10 curl -sf http://127.0.0.1:15000/v2/
printf 'FROM busybox\nRUN head -c 60000000 /dev/urandom > /big\n' | $K build -q -t localhost:15000/big - >/dev/null; $K push -q localhost:15000/big >/dev/null; $K rmi -f localhost:15000/big >/dev/null; $K system prune -af >/dev/null
$K pull -q localhost:15000/big >/dev/null 2>"$D/cut" & PP=$!; sleep 0.12; $K kill reg >/dev/null; sleep 1; $K start reg >/dev/null; wait $PP; R=$?
until_ok 10 curl -sf http://127.0.0.1:15000/v2/; $K pull -q localhost:15000/big >/dev/null 2>&1; eq "retries or can be repeated (first try: $R)" 0 $?
eq "and the image is whole" 60000000 "$($K run --rm localhost:15000/big stat -c %s /big)"
finish
