#!/usr/bin/env bash
# Move a varied Docker installation to Kanguro and back. Needs a Docker that may
# be used for tests: set DOCKER_HOST (unix://...) or run it in the test VM.
. "$(dirname "$0")/lib.sh"
purge; docker info >/dev/null 2>&1 || { echo "no Docker available"; exit 1; }
dk() { docker "$@"; }
dk ps -aq | xargs -r docker rm -fv >/dev/null 2>&1; dk volume prune -af >/dev/null 2>&1; dk network prune -f >/dev/null 2>&1
$K volume ls -q | xargs -r "$K" volume rm >/dev/null 2>&1; $K network prune -f >/dev/null; rm -rf "$KANGURO_ROOT/switch"
W=$(mktemp -d); mkdir -p "$W/shop/site" "$W/media"; echo hello > "$W/shop/site/index.html"; echo movie > "$W/media/film.mkv"
for i in alpine busybox redis:alpine; do dk image inspect $i >/dev/null 2>&1 || dk pull -q $i >/dev/null; done
P=${PORT_BASE:-28000}

echo "== a varied server"
cat > "$W/shop/compose.yaml" <<X
services:
  cache: {image: 'redis:alpine', command: redis-server --appendonly yes, volumes: ['cache:/data'], restart: always, healthcheck: {test: redis-cli ping, interval: 1s}}
  web:
    image: busybox
    command: httpd -f -p 80 -h /site
    volumes: ['./site:/site:ro']
    ports: ['$((P+1)):80']
    restart: unless-stopped
    stop_grace_period: 1s
    depends_on: [cache]
    environment: {API_PASSWORD: super-secret-value}
volumes: {cache: }
X
(cd "$W/shop" && dk compose -p shop up -d >/dev/null 2>&1)
cp -r "$W/shop" "$W/lost"; sed -i "s/$((P+1))/$((P+2))/" "$W/lost/compose.yaml"; (cd "$W/lost" && dk compose -p lost up -d >/dev/null 2>&1; rm compose.yaml)
dk network create --subnet 172.30.50.0/24 fixed >/dev/null
dk run -d --stop-timeout 1 --name static --network fixed --ip 172.30.50.77 --hostname keepme --label team=x --cap-add NET_ADMIN --memory 100m --user 1000:1000 --group-add 44 -p 127.0.0.1:$((P+3)):8000 -v "$W/media:/media:ro" busybox httpd -f -p 8000 -h /media >/dev/null
dk run -d --stop-timeout 1 --name inner --restart always busybox sh -c 'mkdir -p /var/w; [ -f /var/w/index.html ] || echo v1 > /var/w/index.html; exec httpd -f -p 80 -h /var/w' >/dev/null
sleep 0.5; dk exec inner sh -c 'echo edited-inside > /var/w/index.html; rm /etc/shadow; chown 7:7 /var/w'
dk run -d --stop-timeout 1 --name anon redis:alpine >/dev/null
dk run -d --stop-timeout 1 --name vpn --device /dev/net/tun --cap-add NET_ADMIN busybox httpd -f -p 99 -h /etc >/dev/null
dk run -d --stop-timeout 1 --name torrent --network container:vpn busybox sleep 100000 >/dev/null
dk create --name stopped --restart no -v olddata:/d alpine cat /d/f >/dev/null; dk run --rm -v olddata:/d alpine sh -c 'echo old > /d/f'
dk run -d --rm --stop-timeout 1 --name temporary alpine sleep 100000 >/dev/null
# Works in Docker and fails anywhere else.
dk run -d --stop-timeout 1 --name onlydocker --restart always -v odata:/o busybox sh -c 'grep -q kanguro /proc/self/mountinfo && { echo I refuse to run here; exit 7; }; exec httpd -f -p 81 -h /etc' >/dev/null
until_ok 20 sh -c "docker compose -p shop -f '$W/shop/compose.yaml' exec -T cache redis-cli set k before-switch | grep -q OK"
dk exec anon redis-cli set a anonymous-data >/dev/null; dk exec anon redis-cli save >/dev/null
VOL=$(dk inspect -f '{{range .Mounts}}{{.Name}}{{end}}' anon)
snap() { for v in $(docker volume ls -q | sort); do echo "$v $(cd "$(docker volume inspect -f '{{.Mountpoint}}' "$v")" && find . -type f | sort | xargs -r sha256sum | sha256sum)"; done; }

echo "== scan and dry run change nothing"
B=$(dk ps -a --format '{{.Names}} {{.State}}' | sort)
S1=$($K scan 2>&1); has "scan sees Docker" "shop-web-1" "$S1"
D=$($K switch --dry-run 2>&1); has "plan" "Will move" "$D"; has "explains what stays" "started with --rm" "$D"; has "missing Compose file" "lost" "$D"
hasnt "no secrets on screen" "super-secret-value" "$D$S1"; $K switch --dry-run --json | grep -q super-secret-value; eq "no secrets in JSON" 1 $?
eq "Docker untouched" "$B" "$(dk ps -a --format '{{.Names}} {{.State}}' | sort)"; eq "Kanguro empty" "" "$($K ps -aq)"

echo "== switch"
O=$($K switch --yes --verify --patience 30 2>&1); RC=$?; echo "$O" | tail -4 | sed 's/^/       /'
H0=$(snap); eq "one failure is reported" 1 $RC
has "failed service returns to Docker" "onlydocker" "$O"; eq "and runs there" "running" "$(dk inspect -f '{{.State.Status}}' onlydocker)"
eq "with its restart policy" "always" "$(dk inspect -f '{{.HostConfig.RestartPolicy.Name}}' onlydocker)"
eq "--rm container left alone" "running" "$(dk inspect -f '{{.State.Status}}' temporary)"
eq "moved and running" "anon inner lost-cache-1 lost-web-1 shop-cache-1 shop-web-1 static torrent vpn" "$($K ps --format '{{.Names}}' | sort | xargs)"
eq "stopped stays stopped" "created" "$($K inspect -f '{{.State.Status}}' stopped)"
eq "never in both places" "" "$(comm -12 <($K ps --format '{{.Names}}' | sort) <(dk ps --format '{{.Names}}' | sort))"
eq "originals will not start by themselves" "no" "$(dk inspect -f '{{.HostConfig.RestartPolicy.Name}}' shop-cache-1)"
eq "web answers" "hello" "$(curl -s -m 3 http://127.0.0.1:$((P+1)))"
eq "database content" "before-switch" "$($K exec shop-cache-1 redis-cli get k)"
eq "service names resolve" "PONG" "$($K exec shop-web-1 sh -c 'echo PING | nc -w 1 cache 6379' | tr -d '+\r')"
eq "anonymous volume" "anonymous-data" "$($K exec anon redis-cli get a)"; has "same volume name" "$VOL" "$($K volume ls -q)"
eq "changes inside the container" "edited-inside 7:7 gone" "$($K exec inner sh -c 'echo $(cat /var/w/index.html) $(stat -c %u:%g /var/w) $(test -e /etc/shadow || echo gone)')"
has "and a warning about them" "changed inside the container" "$O"
eq "fixed address, hostname, user, groups" "172.30.50.77 keepme 1000 1000 44" "$($K inspect -f '{{.NetworkSettings.Networks.fixed.IPAddress}}' static) $($K exec static sh -c 'echo $(hostname) $(id -u) $(id -G)')"
eq "limits, label, capability, port" "104857600 x NET_ADMIN 127.0.0.1:$((P+3))" "$($K inspect -f '{{.HostConfig.Memory}} {{.Config.Labels.team}} {{join .HostConfig.CapAdd ","}}' static | sed 's/CAP_//') $($K port static 8000)"
eq "host folder in place, read-only" "movie" "$(curl -s -m 3 http://127.0.0.1:$((P+3))/film.mkv)"
eq "shared network namespace" 0 "$($K exec torrent wget -qO- http://127.0.0.1:99/passwd >/dev/null; echo $?)"
eq "stopped container's data" "old" "$($K start -a stopped)"
eq "same image" "$(dk inspect -f '{{.Config.Image}}' static)" "$($K inspect -f '{{.Config.Image}}' static)"
eq "policy preserved" "always unless-stopped" "$($K inspect -f '{{.HostConfig.RestartPolicy.Name}}' shop-cache-1) $($K inspect -f '{{.HostConfig.RestartPolicy.Name}}' shop-web-1)"
ID=$($K inspect -f '{{.Id}}' shop-web-1); (cd "$W/shop" && $K compose -p shop up -d >/dev/null 2>&1); eq "compose adopts the project" "$ID" "$($K inspect -f '{{.Id}}' shop-web-1)"
F=$KANGURO_ROOT/switch/compose/lost/compose.yaml; [ -f "$F" ]; eq "equivalent Compose file" 0 $?; eq "it is private" 600 "$(stat -c %a "$F")"; $K compose -f "$F" config -q; eq "and valid" 0 $?
grep -rq super-secret-value "$KANGURO_ROOT/switch/report.json" "$KANGURO_ROOT/switch/journal.json"; eq "no secrets in the report" 1 $?
$K switch cleanup </dev/null 2>&1 | grep -q "7 days"; eq "cleanup waits" 0 $?
has "status" "in Kanguro" "$($K switch status)"

echo "== rollback one service, with new data"
$K exec shop-cache-1 redis-cli set k after-switch >/dev/null; $K exec shop-cache-1 redis-cli save >/dev/null
eq "Docker's volumes are not touched by the moved services" "$H0" "$(snap)"
$K switch rollback shop --yes --with-data >/dev/null 2>&1; eq "rollback" 0 $?
until_ok 10 docker exec shop-cache-1 redis-cli ping; eq "new data went back" "after-switch" "$(dk exec shop-cache-1 redis-cli get k)"
[ -d "$KANGURO_ROOT/switch/docker-volumes-before-rollback/shop_cache" ]; eq "Docker's version was saved" 0 $?
$K inspect shop-web-1 >/dev/null 2>&1; eq "gone from Kanguro" 1 $?
eq "policy restored" "always" "$(dk inspect -f '{{.HostConfig.RestartPolicy.Name}}' shop-cache-1)"; until_ok 5 curl -sf -m 1 http://127.0.0.1:$((P+1)); eq "answers from Docker" "hello" "$(curl -s -m 3 http://127.0.0.1:$((P+1)))"

echo "== interrupted in the middle"
$K switch --yes --only shop >/dev/null 2>&1 & SP=$!; until_ok 20 sh -c "grep -q '\"phase\":\"moving\"' $KANGURO_ROOT/switch/journal.json"; sleep 0.${CUT:-4}; kill -9 $SP 2>/dev/null; wait $SP 2>/dev/null
$K switch --yes --only shop > "$W/again" 2>&1; eq "running it again settles and moves it" 0 $?
eq "in one place only" "" "$(comm -12 <($K ps --format '{{.Names}}' | sort) <(dk ps --format '{{.Names}}' | sort))"
eq "data intact" "after-switch" "$($K exec shop-cache-1 redis-cli get k)"

echo "== full rollback"
$K switch rollback --yes >/dev/null 2>&1; eq "rollback" 0 $?
eq "everything as it was" "$B" "$(dk ps -a --format '{{.Names}} {{.State}}' | sort)"
until_ok 5 curl -sf -m 1 http://127.0.0.1:$((P+3))/film.mkv; eq "answers from Docker" "movie" "$(curl -s -m 3 http://127.0.0.1:$((P+3))/film.mkv)"
eq "nothing left in Kanguro" "" "$($K ps -aq)"
dk ps -aq | xargs -r docker rm -fv >/dev/null 2>&1; dk volume prune -af >/dev/null 2>&1; dk network prune -f >/dev/null 2>&1; rm -rf "$W"
$K network prune -f > /dev/null
finish
