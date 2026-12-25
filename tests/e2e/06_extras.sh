#!/usr/bin/env bash
# why, hop, pouch, update (with a real registry), slim, doctor, ui, resume.
. "$(dirname "$0")/lib.sh"
purge; $K volume ls -q | xargs -r "$K" volume rm >/dev/null 2>&1; $K pull -q $ALPINE busybox redis:alpine >/dev/null || exit 1
D=$(mktemp -d); cd "$D" || exit 1

echo "== why"
w() { $K run -d --name bad "$@" >/dev/null 2>&1; $K wait bad >/dev/null 2>&1; $K why bad; $K rm -f bad >/dev/null; }
has "missing command" "does not contain that program" "$(w $ALPINE nope)"
has "log pattern" "another service that was not listening" "$(w $ALPINE sh -c 'echo Error: connect ECONNREFUSED 127.0.0.1:27017; exit 1')"
has "eula" "EULA" "$(w $ALPINE sh -c 'echo You need to agree to the EULA in order to run the server; exit 0')"
has "normal end" "finished normally" "$(w $ALPINE true)"
mkdir own; has "folder of another user" "belongs to user 0" "$(w -u 1234 -v "$D/own:/data" $ALPINE sh -c 'touch /data/x')"
$K run -d --name good $ALPINE sleep 100 >/dev/null; has "healthy one" "nothing looks wrong" "$($K why good)"
eq "in Spanish" 0 "$(KANGURO_LANG=es $K why good | grep -q 'En marcha\|está en marcha'; echo $?)"

echo "== hop"
mkdir site; echo '<h1>hop</h1>' > site/index.html
O=$($K hop site --yes --port 18300 2>&1); has "static site" "static website" "$O"; eq "it answers" "<h1>hop</h1>" "$(curl -s -m 3 http://127.0.0.1:18300 || curl -s -m 3 "http://$($K port site 80)")"
mkdir unknown; $K hop unknown --yes 2>&1 | grep -q "could not tell"; eq "unknown project" 0 $?
has "node template" "npm" "$(mkdir n; echo '{"scripts":{"start":"x"}}' > n/package.json; $K hop n --print)"

echo "== pouch"
mkdir shop; cat > shop/compose.yaml <<'X'
services:
  db: {image: 'redis:alpine', command: redis-server --appendonly yes, volumes: ['d:/data']}
  web: {image: busybox, command: sh -c 'mkdir -p /w; echo pouch > /w/index.html; exec httpd -f -p 80 -h /w', depends_on: [db], environment: {K: v}, stop_grace_period: 1s}
volumes: {d: }
X
(cd shop && $K compose up -d >/dev/null 2>&1); until_ok 5 $K exec shop-db-1 redis-cli ping; $K exec shop-db-1 redis-cli set joey inside >/dev/null
$K pouch save shop -o s.pouch >/dev/null 2>&1; eq "save" 0 $?; eq "private file" 600 "$(stat -c %a s.pouch)"; until_ok 5 $K exec shop-db-1 redis-cli ping; eq "service continues" "inside" "$($K exec shop-db-1 redis-cli get joey)"
has "inspect" "match their hashes" "$($K pouch inspect s.pouch)"
$K pouch restore s.pouch >/dev/null 2>&1; eq "does not overwrite" 1 $?
(cd shop && $K compose down -v >/dev/null 2>&1); $K pouch restore s.pouch >/dev/null 2>&1; eq "restore" 0 $?
until_ok 5 $K exec shop-db-1 redis-cli ping; eq "data is back" "inside" "$($K exec shop-db-1 redis-cli get joey)"; eq "and names resolve" "PONG" "$($K exec shop-web-1 sh -c 'echo PING | nc -w 1 db 6379' | tr -d '+\r')"
cp s.pouch broken.pouch; printf 'X' | dd of=broken.pouch bs=1 seek=$(($(stat -c %s s.pouch) / 2)) conv=notrunc 2>/dev/null; O=$($K pouch inspect broken.pouch 2>&1); has "damage is detected" "does not match its hash" "$O"

echo "== registry, update and way back"
$K run -d --name reg -p 127.0.0.1:15000:5000 registry:2 >/dev/null 2>&1; until_ok 10 curl -sf http://127.0.0.1:15000/v2/
I=localhost:15000/app; mk() { printf "FROM busybox\nCMD $1\n" | $K build -q -t $I:1 - >/dev/null 2>&1; $K push -q $I:1; }
mk '["sh","-c","mkdir -p /w; echo one > /w/index.html; exec httpd -f -p 80 -h /w"]'; eq "push" 0 $?
$K run -d --name app -p 127.0.0.1:18301:80 -e MINE=1 -v keep:/k --stop-timeout 1 $I:1 >/dev/null; until_ok 5 curl -sf http://127.0.0.1:18301; ID=$($K inspect -f '{{.Id}}' app)
has "nothing new" "up to date" "$($K update app 2>&1)"; eq "same container" "$ID" "$($K inspect -f '{{.Id}}' app)"
$K tag $I:1 saved:1; mk '["sh","-c","mkdir -p /w; echo two > /w/index.html; exec httpd -f -p 80 -h /w"]'; $K tag saved:1 $I:1
has "check" "newer" "$($K update --check app 2>&1)"
has "update" "app updated" "$($K update app 2>&1)"; until_ok 5 curl -sf http://127.0.0.1:18301; eq "new version runs" "two" "$(curl -s http://127.0.0.1:18301)"
eq "settings kept" "1 keep" "$($K exec app sh -c 'echo $MINE') $($K inspect -f '{{range .Mounts}}{{.Name}}{{end}}' app)"
$K tag $I:1 saved:2; mk '["sh","-c","echo broken; exit 1"]'; $K tag saved:2 $I:1; ID=$($K inspect -f '{{.Id}}' app)
O=$($K update --patience 5 app 2>&1); eq "bad update fails" 1 $?; has "and says so" "back on the previous one" "$O"
until_ok 5 curl -sf http://127.0.0.1:18301; eq "old version answers" "two $ID" "$(curl -s http://127.0.0.1:18301) $($K inspect -f '{{.Id}}' app)"
$K update --memory 64m --restart always app >/dev/null 2>&1; eq "docker update still works" "always" "$($K inspect -f '{{.HostConfig.RestartPolicy.Name}}' app)"
$K rmi -f $I:1 >/dev/null 2>&1

echo "== corrupt and interrupted downloads"
R=$KANGURO_ROOT; $K rm -f app >/dev/null 2>&1; $K rmi saved:1 saved:2 $I:1 >/dev/null 2>&1
mk '["true"]'; $K rmi -f $I:1 >/dev/null 2>&1; $K system prune -af >/dev/null 2>&1
B=$(curl -s -H 'Accept: application/vnd.oci.image.manifest.v1+json' http://127.0.0.1:15000/v2/app/manifests/1 | jq -r '.layers[0].digest' | cut -d: -f2)
curl -s "http://127.0.0.1:15000/v2/app/blobs/sha256:$B" | head -c 100000 > "$R/blobs/partial/$B"; $K pull -q $I:1 >/dev/null 2>&1; eq "resumes a partial download" 0 $?
$K run --rm $I:1; eq "and the result is right" 0 $?; $K rmi -f $I:1 >/dev/null 2>&1; $K system prune -af >/dev/null 2>&1
head -c 100000 /dev/zero > "$R/blobs/partial/$B"; $K pull -q $I:1 >/dev/null 2>&1; eq "recovers from a corrupt one" 0 $?

echo "== slim, doctor, ui"
printf 'FROM alpine\nRUN dd if=/dev/urandom of=/big bs=1M count=8 2>/dev/null\nRUN rm /big\nRUN mkdir -p /var/cache/apk && dd if=/dev/urandom of=/var/cache/apk/x bs=1M count=3 2>/dev/null\n' | $K build -q -t fat - >/dev/null 2>&1
O=$($K slim fat); has "wasted space" "8.39MB  files replaced or deleted" "$O"; has "advice" "apk add --no-cache" "$O"
$K doctor > doc.txt 2>&1; has "doctor" "overlayfs" "$(cat doc.txt)"; $K --json doctor | jq -e 'length > 8' >/dev/null; eq "doctor as JSON" 0 $?
O=$(TERM=xterm timeout 3 script -qec "stty rows 30 cols 110; $K ui" /dev/null < <(sleep 1.5; printf q) | tr -d '\000' | sed 's/\x1b\[[0-9;?]*[a-zA-Z]//g'); has "dashboard" "shop-db-1" "$O"
for s in bash zsh fish powershell; do $K completion $s | grep -q kanguro || ko "completion $s"; done; ok "completions"
cd /; rm -rf "$D"; $K rm -f site good reg >/dev/null 2>&1
finish
