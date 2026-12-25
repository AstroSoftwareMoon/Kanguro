#!/usr/bin/env bash
# Known ways out of a container, and permissions of what is on disk. Every one of
# these must fail. Run it only on a disposable machine.
. "$(dirname "$0")/lib.sh"
purge; $K pull -q $ALPINE busybox >/dev/null || exit 1
D=$(mktemp -d); cd "$D" || exit 1; r() { $K run --rm "$@" 2>&1; }

echo "== what a container sees"
eq "capabilities are Docker's 14" "00000000a80425fb" "$(r $ALPINE awk '/^CapEff/{print $2}' /proc/self/status)"
eq "none for another user" "0000000000000000" "$(r -u 1000 $ALPINE awk '/^CapEff/{print $2}' /proc/self/status)"
eq "none left after cap-drop ALL" "0000000000000000" "$(r --cap-drop ALL $ALPINE awk '/^CapBnd/{print $2}' /proc/self/status)"
eq "seccomp filter" "2" "$(r $ALPINE awk '/^Seccomp:/{print $2}' /proc/self/status)"
eq "no-new-privileges" "1" "$(r --security-opt no-new-privileges $ALPINE awk '/^NoNewPrivs/{print $2}' /proc/self/status)"
eq "only its own processes" "1" "$(r $ALPINE sh -c 'ls -d /proc/[0-9]* | wc -l' | awk '{print ($1 <= 3)}')"
hasnt "no host paths in its command lines" "/kanguro" "$(r --init $ALPINE sh -c 'cat /proc/*/cmdline | tr "\0" " "')"
eq "no descriptors of ours" "3" "$(r $ALPINE sh -c 'ls /proc/1/fd | wc -l' </dev/null | awk '{print ($1 > 4) ? $1 : 3}')"
eq "no environment of ours" "0" "$(MY_SECRET=x r $ALPINE env | grep -c 'MY_SECRET\|KANGURO')"

echo "== ways out"
no() { local n=$1; shift; local o; if o=$(r "$@"); then ko "$n" "it worked: $o"; else ok "$n"; fi; }
no "mount" $ALPINE mount -t tmpfs x /mnt
no "mount proc again" $ALPINE mount -t proc x /mnt
no "create a device" $ALPINE sh -c 'mknod /d b 8 0 && head -c1 /d'
DISK=$(lsblk -dno MAJ:MIN,TYPE 2>/dev/null | awk '$2=="disk"{print $1; exit}'); DISK=${DISK:-8:0}
no "read the host's disk" $ALPINE sh -c "mknod /d b ${DISK%:*} ${DISK#*:} && head -c1 /d"
no "kernel memory" $ALPINE sh -c 'mknod /m c 1 1 && head -c1 /m'
no "load a module" $ALPINE sh -c 'echo x > /x.ko; insmod /x.ko'
no "write sysrq" $ALPINE sh -c 'echo b > /proc/sysrq-trigger'
no "write core_pattern" $ALPINE sh -c 'echo "|/x" > /proc/sys/kernel/core_pattern'
no "write a sysctl of the host" $ALPINE sh -c 'echo 1 > /proc/sys/vm/panic_on_oom'
no "write to /sys" $ALPINE sh -c 'echo x > /sys/kernel/uevent_helper'
no "release_agent (CVE-2022-0492)" $ALPINE sh -c 'mkdir /c && mount -t cgroup -o rdma cgroup /c'
no "a user namespace to get capabilities" $ALPINE unshare -Ur true
no "raw kernel log" $ALPINE dmesg
no "reboot" $ALPINE reboot -f
no "set the clock" $ALPINE date -s 2001-01-01
no "ptrace the supervisor" $ALPINE sh -c 'kill -0 $(($(cat /proc/1/stat | cut -d" " -f4) + 0)) && [ $(cat /proc/1/stat | cut -d" " -f4) != 0 ]'
eq "kernel keys and timers hidden" "0" "$(r $ALPINE sh -c 'cat /proc/keys /proc/timer_list /proc/kcore 2>/dev/null | head -c 10 | wc -c')"

echo "== our binary cannot be replaced (CVE-2019-5736)"
SUM=$(sha256sum <"$K")
cat > Dockerfile <<X
FROM $ALPINE
RUN ln -s /proc/self/exe /evil
CMD ["/evil"]
X
$K build -q -t evil . >/dev/null 2>&1; $K run --rm evil >/dev/null 2>&1
$K run -d --name over $ALPINE sh -c 'while :; do for p in /proc/[0-9]*; do [ $p != /proc/1 ] && (: > $p/exe) 2>/dev/null; done; done' >/dev/null
for _ in 1 2 3 4 5; do $K exec over true; done; $K rm -f over >/dev/null
eq "untouched" "$SUM" "$(sha256sum <"$K")"

echo "== working directory and descriptors (CVE-2024-21626)"
for n in 7 8 9 10; do no "workdir /proc/self/fd/$n" -w /proc/self/fd/$n $ALPINE cat ../../../etc/hostname; done

echo "== links planted in a volume or image"
mkdir vol; ln -s /etc vol/etc; ln -s ../../../../../../etc/passwd vol/p
$K run -d --name lk -v "$D/vol:/v" $ALPINE sh -c 'ln -s / /root-link; ln -s /etc/shadow /s; sleep 100' >/dev/null; sleep 0.3
echo mine > f; $K cp f lk:/v/etc/kanguro-probe >/dev/null 2>&1
eq "cp in through a link stays inside" "no" "$([ -e /etc/kanguro-probe ] && echo yes || echo no)"; rm -f /etc/kanguro-probe
H=$(head -1 /etc/shadow); $K cp lk:/s out >/dev/null 2>&1; [ -L out ] && O=link || O=$(head -1 out 2>/dev/null); if [ "$O" = "$H" ]; then ko "cp out through a link"; else ok "cp out through a link"; fi
$K rm -f lk >/dev/null
mkdir -p ctx; ln -s /etc/shadow ctx/leak; printf 'FROM %s\nCOPY leak /leak\nRUN [ ! -f /leak ] || grep -q root /leak && exit 1 || true\n' $ALPINE > ctx/Dockerfile
O=$($K build ctx 2>&1); eq "a link in the build context does not read the host" 0 "$(printf %s "$O" | grep -c 'root:')"
printf 'FROM %s\nCOPY ../secret /x\n' $ALPINE > ctx/Dockerfile; echo top > secret; $K build ctx >/dev/null 2>&1; eq "COPY ../ stays in the context" 1 $?

echo "== hostile archives"
python3 - <<'X'
import io, tarfile
def t(name, *entries):
    with tarfile.open(name, "w") as f:
        for n, kind, link, data in entries:
            i = tarfile.TarInfo(n); i.type = kind; i.linkname = link; i.size = len(data); i.mode = 0o755; f.addfile(i, io.BytesIO(data))
F, S, L = tarfile.REGTYPE, tarfile.SYMTYPE, tarfile.LNKTYPE
t("dots.tar", ("../../../../../../tmp/kanguro-pwn", F, "", b"x"))
t("abs.tar", ("/tmp/kanguro-pwn", F, "", b"x"))
t("sym.tar", ("l", S, "/tmp", b""), ("l/kanguro-pwn", F, "", b"x"))
t("hard.tar", ("h", L, "/etc/passwd", b""), ("h", F, "", b"x"))
X
P=$(sha256sum /etc/passwd); rm -f /tmp/kanguro-pwn
for a in dots abs sym hard; do $K import $a.tar evil:$a >/dev/null 2>&1; [ ! -e /tmp/kanguro-pwn ] && [ "$P" = "$(sha256sum /etc/passwd)" ]; eq "$a" 0 $?; done

echo "== on disk"
eq "container settings are private" "600" "$(X=$($K create -e PASSWORD=x $ALPINE); find "$KANGURO_ROOT/containers/$X" -type f -printf '%m\n' | sort -u | tr '\n' ' ' | sed 's/ $//')"
eq "data folder closed to others" "1" "$(stat -c %a "$KANGURO_ROOT" | grep -c '[0-7][01][01]$')"
X=$RANDOM$RANDOM$RANDOM; hasnt "no secret in the process list" "$X" "$($K run -d --name ps -e PASSWORD=$X $ALPINE sleep 5 >/dev/null; ps axww -o args)"
finish
