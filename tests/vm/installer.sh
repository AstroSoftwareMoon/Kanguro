#!/usr/bin/env bash
# Installer, .deb, upgrade and removal, inside a disposable VM. U is a web server with the
# files of a release: install.sh, uninstall.sh, the tarball, the .deb, SHA256SUMS and alpine.tar.
set -u; U=${U:-http://10.0.2.2:8099}; export no_proxy=10.0.2.2 KANGURO_LANG=en NO_COLOR=1
t() { if eval "$2"; then echo "  ok   $1"; else echo "  FAIL $1"; fi; }
cd /tmp; rm -f x.*; D=$(docker ps -aq | sort | md5sum); S1=$(sha256sum /etc/docker/daemon.json 2>/dev/null)
/usr/bin/kanguro __shutdown 2>/dev/null; bash -c "curl -fsSL $U/uninstall.sh | sh" >/dev/null 2>&1
curl -fsSL $U/install.sh -o x.sh; mkdir -p bad; sed 's/^./0/' <(curl -fsS $U/SHA256SUMS) > bad/SHA256SUMS; curl -fsS $U/kanguro-linux-x86_64.tar.gz -o bad/kanguro-linux-x86_64.tar.gz; (cd bad; python3 -m http.server 8111 >/dev/null 2>&1 & echo $! > /tmp/hp); sleep 1.5
KANGURO_URL=http://127.0.0.1:8111 sh x.sh > bad.out 2>&1; t "an altered download is refused" "[ $? != 0 ] && grep -q 'Nothing was installed' bad.out && ! command -v kanguro >/dev/null"; kill $(cat /tmp/hp)
curl -fsSL $U/install.sh | KANGURO_URL=$U sh > x.out 2>&1; t "installs from a pipe, checksum verified" "[ $? = 0 ] && command -v kanguro >/dev/null"; tail -2 x.out
t "service is running" "systemctl is-active -q kanguro && kanguro ps >/dev/null"
kanguro volume create keepme >/dev/null; echo data > /var/lib/kanguro/volumes/keepme/_data/f
curl -fsS $U/alpine.tar | kanguro load -q >/dev/null
t "runs a container" "[ \"\$(kanguro run --rm alpine echo hello)\" = hello ]"
curl -fsSL $U/uninstall.sh -o u.sh; sh u.sh > u.out 2>&1; t "uninstalls" "[ ! -e /usr/bin/kanguro ] && ! systemctl is-active -q kanguro"; t "and keeps the data" "[ -f /var/lib/kanguro/volumes/keepme/_data/f ]"; t "no firewall table left" "! nft list table inet kanguro >/dev/null 2>&1"; t "no bridge left" "! ip link show kanguro0 >/dev/null 2>&1"
curl -fsS $U/kanguro_0.1.0_amd64.deb -o x.deb; dpkg -i x.deb > d.out 2>&1; t "installs the .deb" "systemctl is-active -q kanguro"; t "data from before is there" "kanguro volume ls -q | grep -q keepme"
kanguro rm -f live >/dev/null 2>&1; kanguro run -d --name live alpine sleep 1000 >/dev/null; P=$(kanguro inspect -f '{{.State.Pid}}' live); dpkg -i x.deb > d2.out 2>&1; t "upgrading does not stop containers" "[ $P -gt 1 ] && kill -0 $P"
dpkg -r kanguro > r.out 2>&1; t "removing the .deb stops them and keeps the data" "! kill -0 $P 2>/dev/null && [ -f /var/lib/kanguro/volumes/keepme/_data/f ]"; tail -1 r.out
t "and leaves no bridge or rules" "! ip link show kanguro0 >/dev/null 2>&1 && ! nft list table inet kanguro >/dev/null 2>&1"
t "Docker untouched" "[ \"$D\" = \"\$(docker ps -aq | sort | md5sum)\" ] && systemctl is-active -q docker && [ \"$S1\" = \"\$(sha256sum /etc/docker/daemon.json 2>/dev/null)\" ]"
