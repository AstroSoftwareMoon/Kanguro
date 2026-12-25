#!/usr/bin/env bash
# Networks, DNS by name, published ports, isolation and shared namespaces.
. "$(dirname "$0")/lib.sh"
purge; $K network prune -f >/dev/null
WEB=${WEB:-busybox}
$K pull -q $ALPINE $WEB >/dev/null || exit 1
R0=$(iptables -S 2>/dev/null | grep -v KANGURO | sort | md5sum)
www() { $K run -d --name "$1" "${@:2}" $WEB sh -c "mkdir -p /w; echo i-am-$1 > /w/index.html; exec httpd -f -p 8080 -h /w" >/dev/null; }

echo "== names and isolation"
$K network create front >/dev/null; $K network create --subnet 10.123.0.0/24 back >/dev/null
www app --network front --network-alias web; www dbs --network back --ip 10.123.0.50
eq "static address" "10.123.0.50" "$($K inspect -f '{{.NetworkSettings.Networks.back.IPAddress}}' dbs)"
$K run -d --name cli --network front $ALPINE sleep 1000 >/dev/null
get() { $K exec "$1" wget -qO- -T 2 "$2" 2>/dev/null; }
until_ok 5 sh -c "$K exec cli wget -qO- http://app:8080"
eq "resolve by container name" "i-am-app" "$(get cli http://app:8080)"
eq "resolve by alias" "i-am-app" "$(get cli http://web:8080)"
eq "resolve name.network" "i-am-app" "$(get cli http://app.front:8080)"
eq "other network is not resolvable" "" "$(get cli http://dbs:8080)"
eq "other network is not reachable" "" "$(get cli http://10.123.0.50:8080)"
$K network connect --alias db back cli; eq "connect live" "i-am-dbs" "$(get cli http://db:8080 || get cli http://dbs:8080)"
$K network disconnect back cli; eq "disconnect live" "" "$(get cli http://10.123.0.50:8080)"
$K network rm front >/dev/null 2>&1; eq "network in use" 1 $?
$K network create --subnet 10.123.0.0/16 dup >/dev/null 2>&1; eq "overlapping subnet rejected" 1 $?
$K restart -t 0 app >/dev/null; until_ok 5 sh -c "$K exec cli wget -qO- http://app:8080"; eq "name follows a restart" "i-am-app" "$(get cli http://app:8080)"

echo "== default bridge"
www pub -p 18080:8080 -p 0.0.0.0:18081:8080
until_ok 5 curl -sf -m 1 http://127.0.0.1:18080
eq "published on loopback" "i-am-pub" "$(curl -s -m 3 http://127.0.0.1:18080)"
IP=$(ip -4 -o addr show scope global | grep -v 'kg-\|kanguro\|docker\|br-' | awk '{sub("/.*","",$4); print $4; exit}')
eq "default publish is loopback only" "" "$(curl -s -m 2 "http://$IP:18080")"
eq "explicit 0.0.0.0 is reachable" "i-am-pub" "$(curl -s -m 3 "http://$IP:18081")"
eq "from another container through the host" "i-am-pub" "$(get cli "http://$IP:18081")"
$K run -d --name clash -p 18080:80 $ALPINE sleep 9 2>&1 | grep -q "already allocated"; eq "port conflict is explained" 0 $?
has "port" "127.0.0.1:18080" "$($K port pub 8080)"
DIP=$($K inspect -f '{{.NetworkSettings.IPAddress}}' pub)
eq "random port" "i-am-rnd" "$(www rnd -p 8080; until_ok 5 curl -sf -m 1 "http://$($K port rnd 8080)"; curl -s -m 3 "http://$($K port rnd 8080)")"

echo "== udp"
$K run -d --name udp -p 0.0.0.0:19132:19132/udp $ALPINE sh -c 'while :; do echo pong | nc -u -l -p 19132 -w 1; done' >/dev/null; sleep 0.5
eq "udp through loopback" "pong" "$(echo ping | timeout 3 nc -u -w1 127.0.0.1 19132)"
sleep 1.2; eq "udp through DNAT" "pong" "$(echo ping | timeout 3 nc -u -w1 "$IP" 19132)"

echo "== host, none and shared"
eq "host network" "$(hostname)" "$($K run --rm --network host $ALPINE hostname)"
eq "none has only loopback" "1" "$($K run --rm --network none $ALPINE sh -c 'ls /sys/class/net | wc -l')"
$K run -d --name vpn --cap-add NET_ADMIN --device /dev/net/tun --network front $WEB sh -c 'mkdir -p /w; echo via-vpn > /w/index.html; httpd -f -p 8080 -h /w' >/dev/null
$K run -d --name torrent --network container:vpn $ALPINE sleep 1000 >/dev/null
until_ok 5 sh -c "$K exec torrent wget -qO- http://127.0.0.1:8080"
eq "shared namespace" "via-vpn" "$(get torrent http://127.0.0.1:8080)"
$K exec vpn test -c /dev/net/tun; eq "tun device" 0 $?
$K stop -t 0 vpn >/dev/null
$K exec torrent wget -qO- -T 1 "http://$IP:18081" >/dev/null 2>&1; [ $? -ne 0 ]; eq "no traffic leaks when the VPN is down" 0 $?
$K start vpn >/dev/null; until_ok 5 sh -c "$K exec torrent wget -qO- http://127.0.0.1:8080"
eq "recovers without restarting the client" "i-am-pub" "$(get torrent "http://$IP:18081")"
$K network create --internal lab >/dev/null
$K run --rm --network lab $ALPINE wget -qO- -T 1 "http://$IP:18081" >/dev/null 2>&1; [ $? -ne 0 ]; eq "internal network has no way out" 0 $?
eq "sysctl" "1" "$($K run --rm --sysctl net.ipv4.ip_forward=1 $ALPINE cat /proc/sys/net/ipv4/ip_forward)"

echo "== another program touches the firewall"
C0=$(nft list table inet kanguro 2>/dev/null | grep -c .); $K run --rm $ALPINE true
nft delete table inet kanguro; $K run --rm $ALPINE true; [ "$(nft list table inet kanguro 2>/dev/null | grep -c .)" -ge "$C0" ]; eq "rules come back with the next container" 0 $?
iptables -D FORWARD -j KANGURO-FORWARD; $K run --rm $ALPINE true; iptables -C FORWARD -j KANGURO-FORWARD 2>/dev/null; eq "and so does the FORWARD jump" 0 $?

echo "== many at once"
for i in $(seq 1 20); do $K run -d --name m$i --network front $ALPINE sleep 1000 >/dev/null & done; wait
eq "20 parallel starts" 20 "$($K ps -q --filter name=^m | wc -l)"
eq "all addresses differ" 20 "$(for i in $(seq 1 20); do $K inspect -f '{{.NetworkSettings.Networks.front.IPAddress}}' m$i; done | sort -u | wc -l)"
purge
for n in front back lab; do $K network rm $n >/dev/null; done
eq "bridges removed" "" "$(ip -br link | grep '^kg-')"
R1=$(iptables -S 2>/dev/null | grep -v KANGURO | sort | md5sum)
eq "foreign firewall rules untouched" "$R0" "$R1"
finish
