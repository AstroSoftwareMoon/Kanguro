#!/usr/bin/env bash
# Lifecycle, stdio, exec, logs, limits and files.
. "$(dirname "$0")/lib.sh"
D=$(mktemp -d); purge
$K pull -q $ALPINE >/dev/null || exit 1

echo "== run and exit codes"
eq "output" "hello" "$($K run --rm $ALPINE echo hello)"
$K run --rm $ALPINE sh -c 'exit 7'; eq "exit code" 7 $?
$K run --rm --init $ALPINE sh -c 'kill -9 $$'; eq "signal exit code" 137 $?
$K run --rm $ALPINE nonexistent >/dev/null 2>&1; eq "command not found is 127" 127 $?
$K run --rm $ALPINE /etc/passwd >/dev/null 2>&1; eq "not executable is 126" 126 $?
$K run --rm no/such-image-xyz true >/dev/null 2>&1; eq "engine error is 125" 125 $?
eq "stderr is separate" "err" "$($K run --rm $ALPINE sh -c 'echo out; echo err >&2' 2>&1 >/dev/null)"
eq "stdin" "HOP" "$(echo hop | $K run --rm -i $ALPINE tr a-z A-Z)"
eq "large output is complete" "5000000" "$($K run --rm $ALPINE sh -c 'head -c 5000000 /dev/zero' | wc -c)"
eq "large input is complete" "5000000" "$(head -c 5000000 /dev/zero | $K run --rm -i $ALPINE wc -c)"
eq "env, workdir, user" "v /tmp 1000 50" "$($K run --rm -e X=v -w /tmp -u 1000:50 $ALPINE sh -c 'echo $X $PWD $(id -u) $(id -g)')"
eq "entrypoint" "a b" "$($K run --rm --entrypoint echo $ALPINE a b)"
eq "hostname" "box" "$($K run --rm -h box $ALPINE hostname)"

echo "== lifecycle"
ID=$($K run -d --name web $ALPINE sh -c 'trap "echo bye; exit 5" TERM; echo ready; while :; do sleep 0.1; done')
eq "full id" 64 ${#ID}
until_ok 5 sh -c "$K logs web | grep -q ready"; eq "logs" "ready" "$($K logs web)"
has "ps" "web" "$($K ps --format '{{.Names}} {{.State}}')"
$K run -d --name web $ALPINE true 2>&1 | grep -q "already in use"; eq "duplicate name rejected" 0 $?
$K rm web >/dev/null 2>&1; eq "cannot remove running" 1 $?
$K pause web >/dev/null; eq "paused" "paused" "$($K inspect -f '{{.State.Status}}' web)"
$K unpause web >/dev/null; eq "unpaused" "running" "$($K inspect -f '{{.State.Status}}' web)"
$K stop web >/dev/null; eq "graceful stop runs the trap" "exited 5" "$($K inspect -f '{{.State.Status}} {{.State.ExitCode}}' web)"
has "trap output logged" "bye" "$($K logs web)"
$K start web >/dev/null; until_ok 5 sh -c "$K logs web | grep -c ready | grep -q 2"; eq "start again keeps logs" 2 "$($K logs web | grep -c ready)"
$K restart -t 1 web >/dev/null; eq "restart" "running" "$($K inspect -f '{{.State.Status}}' web)"
$K rename web web2; eq "rename" "/web2" "$($K inspect -f '{{.Name}}' "$ID")"
$K kill web2 >/dev/null; eq "wait returns the code" 137 "$($K wait web2)"
$K rm web2 >/dev/null; $K inspect web2 >/dev/null 2>&1; eq "removed" 1 $?
$K run -d --name t0 $ALPINE sh -c 'trap "" TERM; while :; do sleep 1; done' >/dev/null
s=$(date +%s); $K stop -t 1 t0 >/dev/null; e=$(( $(date +%s) - s )); [ $e -le 3 ]; eq "stop timeout then kill (${e}s)" 0 $?

echo "== restart policies"
$K run -d --name flaky --restart on-failure:2 $ALPINE sh -c 'echo try; exit 1' >/dev/null
until_ok 10 sh -c "[ \$($K inspect -f '{{.State.Status}}' flaky) = exited ]"
eq "on-failure:2 runs three times" "3 2" "$($K logs flaky | grep -c try) $($K inspect -f '{{.RestartCount}}' flaky)"
$K run -d --name always --restart always $ALPINE sleep 0.2 >/dev/null
until_ok 10 sh -c "[ \$($K inspect -f '{{.RestartCount}}' always) -ge 2 ]"; eq "always restarts" 0 $?
$K stop always >/dev/null; sleep 0.5; eq "stop wins over always" "exited" "$($K inspect -f '{{.State.Status}}' always)"

echo "== exec and tty"
$K run -d --name box --init $ALPINE sleep 1000 >/dev/null
eq "exec" "in" "$($K exec box echo in)"
$K exec box sh -c 'exit 9'; eq "exec exit code" 9 $?
eq "exec stdin" "abc" "$(echo abc | $K exec -i box cat)"
eq "exec user and env" "33 q" "$($K exec -u 33 -e Q=q box sh -c 'echo $(id -u) $Q')"
$K exec box nope >/dev/null 2>&1; eq "exec not found" 127 $?
printf '#!/no/such\n' > "$D/noint"; printf '\177ELFjunk' > "$D/arch"; chmod 755 "$D/noint" "$D/arch"
eq "missing interpreter is explained" "exec /p: no such file or directory" "$($K run --rm -v "$D/noint:/p" $ALPINE /p 2>&1)"
eq "wrong processor is explained" "exec /p: exec format error" "$($K run --rm --init -v "$D/arch:/p" $ALPINE /p 2>&1)"
eq "exec leaves the command's own options alone" "-p x --root y -d --pid-file z -f" "$($K exec box echo -p x --root y -d --pid-file z -f)"
eq "tty" "/dev/pts/0 24 80" "$(script -qec "stty rows 24 cols 80; $K run --rm -it $ALPINE sh -c 'tty; stty size'" /dev/null | tr -d '\r\000' | sed 's/\^@//g' | xargs)"
for i in $(seq 15); do $K exec box nope >/dev/null 2>&1; done; sleep 0.3; eq "failed execs leave no zombies" "0" "$($K exec box ps -o stat | grep -c Z)"
eq "init is pid 1 and reaps" "0" "$($K exec box sh -c '(sleep 0.05 &) ; sleep 0.3; ps -o stat | grep -c Z')"
$K exec -d box sh -c 'echo later > /tmp/f'; sleep 0.3; eq "detached exec" "later" "$($K exec box cat /tmp/f)"
has "top" "sleep 1000" "$($K top box)"

eq "init hides host paths" "kanguro-init" "$($K exec box sh -c 'tr -d "\\0" < /proc/1/cmdline')"

echo "== files"
echo data > "$D/f"; mkdir "$D/dir"; echo x > "$D/dir/x"
$K cp "$D/f" box:/tmp/copied >/dev/null; eq "cp in" "data" "$($K exec box cat /tmp/copied)"
$K cp "$D/dir" box:/opt >/dev/null; eq "cp folder in" "x" "$($K exec box cat /opt/dir/x)"
$K cp box:/etc/hostname "$D/h" >/dev/null; eq "cp out" "$($K exec box hostname)" "$(cat "$D/h")"
$K cp box:/opt/dir "$D/out" >/dev/null; eq "cp folder out" "x" "$(cat "$D/out/x")"
has "diff" "A /opt/dir/x" "$($K diff box)"
$K exec box ln -s /etc /tmp/link; $K cp box:/tmp/link/passwd "$D/p" >/dev/null; has "cp follows links inside" "root:" "$(cat "$D/p")"
$K exec box ln -s ../../../../../../../.. /tmp/up; $K cp "$D/f" box:/tmp/up/escaped >/dev/null 2>&1; [ ! -e /escaped ]; eq "cp cannot escape" 0 $?
$K commit box snap:1 >/dev/null; eq "commit" "data" "$($K run --rm snap:1 cat /tmp/copied)"
$K export box | tar t | grep -q '^opt/dir/x$'; eq "export" 0 $?
$K save snap:1 -o "$D/s.tar"; $K rmi snap:1 >/dev/null; $K load -q -i "$D/s.tar" >/dev/null; eq "save and load" "data" "$($K run --rm snap:1 cat /tmp/copied)"
printf "FROM $ALPINE\nRUN rm -rf /etc/apk && mkdir /etc/apk && echo n > /etc/apk/new\n" | $K build -q -t opq:1 - >/dev/null 2>&1; $K save opq:1 -o "$D/o.tar"; $K rmi opq:1 >/dev/null; $K system prune -af >/dev/null; $K load -q -i "$D/o.tar" >/dev/null
eq "a folder replaced in a layer hides the old one after load" "new" "$($K run --rm opq:1 ls /etc/apk)"
$K export box | $K import - flat:1 >/dev/null; eq "import" "x" "$($K run --rm flat:1 cat /opt/dir/x)"

echo "== volumes"
$K run --rm -v data:/d $ALPINE sh -c 'echo keep > /d/f'; eq "named volume" "keep" "$($K run --rm -v data:/d $ALPINE cat /d/f)"
$K run --rm -v data:/d:ro $ALPINE touch /d/x 2>/dev/null; eq "read-only volume" 1 $?
eq "bind mount" "data" "$($K run --rm -v "$D:/m" $ALPINE cat /m/f)"
eq "volume is filled from the image" "1" "$($K run --rm -v etc:/etc/apk $ALPINE sh -c 'ls /etc/apk/repositories | wc -l')"
$K run -d --name user -v data:/d $ALPINE sleep 100 >/dev/null; $K volume rm data >/dev/null 2>&1; eq "volume in use" 1 $?
$K run --rm --mount "type=bind,src=/no/such/dir,dst=/x" $ALPINE true >/dev/null 2>&1; eq "missing bind source fails" 125 $?
has "tmpfs" "size=1024k" "$($K run --rm --tmpfs /t:size=1m,exec $ALPINE mount | grep ' /t ')"
$K run --rm --read-only $ALPINE touch /x 2>/dev/null; eq "read-only rootfs" 1 $?

echo "== health"
$K run -d --name sick --health-cmd 'test -f /ok' --health-interval 300ms --health-retries 2 $ALPINE sleep 100 >/dev/null
until_ok 5 sh -c "[ \$($K inspect -f '{{.State.Health.Status}}' sick) = unhealthy ]"; eq "unhealthy" 0 $?
$K exec sick touch /ok; until_ok 5 sh -c "[ \$($K inspect -f '{{.State.Health.Status}}' sick) = healthy ]"; eq "healthy" 0 $?

echo "== defaults"
eq "capabilities" "00000000a80425fb" "$($K run --rm $ALPINE sh -c 'grep CapEff /proc/1/status | cut -f2')"
eq "no-new-privileges" "1" "$($K run --rm --security-opt no-new-privileges $ALPINE sh -c 'grep NoNewPrivs /proc/1/status | cut -f2')"
eq "seccomp active" "2" "$($K run --rm $ALPINE sh -c 'grep Seccomp: /proc/1/status | cut -f2')"
$K run --rm $ALPINE sh -c 'mount -t tmpfs x /mnt' 2>/dev/null; eq "mount denied" 1 $?
$K run --rm $ALPINE sh -c 'cat /proc/kcore | head -c 1 | wc -c' 2>/dev/null | grep -qx 0; eq "kcore masked" 0 $?
$K run --rm $ALPINE sh -c 'echo x > /proc/sysrq-trigger' 2>/dev/null; eq "sysrq read-only" 1 $?
rm -rf "$D"
finish
