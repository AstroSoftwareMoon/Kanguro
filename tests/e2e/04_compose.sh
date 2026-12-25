#!/usr/bin/env bash
# Compose projects.
. "$(dirname "$0")/lib.sh"
purge; $K rmi shop-app >/dev/null 2>&1; $K pull -q $ALPINE busybox >/dev/null || exit 1
D=$(mktemp -d); mkdir -p "$D/shop/site" "$D/shop/app"; cd "$D/shop" || exit 1; C="$K compose"
echo hello-site > site/index.html; echo topsecret > token.txt
printf 'FROM alpine\nCOPY msg /msg\nCMD ["sh","-c","cat /msg; sleep 1000"]\n' > app/Dockerfile; echo v1 > app/msg
echo 'PORT=18200' > .env
cat > compose.yaml <<'X'
services:
  db:
    image: alpine
    command: sh -c "sleep 0.7; touch /ready; exec sleep 1000"
    healthcheck: {test: "test -f /ready", interval: 200ms, retries: 20}
    volumes: [data:/data]
    environment: {MODE: "${MODE:-prod}"}
  init:
    image: alpine
    command: sh -c 'echo migrated > /data/m'
    volumes: [data:/data]
    depends_on: {db: {condition: service_healthy}}
  web:
    image: busybox
    command: httpd -f -p 80 -h /site
    ports: ["${PORT}:80"]
    volumes: ["./site:/site:ro"]
    depends_on: {init: {condition: service_completed_successfully}}
    secrets: [tok]
    configs: [{source: conf, target: /etc/conf}]
    deploy: {resources: {limits: {memory: 64M}}}
    networks: {default: {aliases: [www]}}
  app:
    build: ./app
    depends_on: [web]
    init: true
  side:
    image: alpine
    command: sleep 1000
    network_mode: service:web
    depends_on: [web]
  tool: {image: alpine, profiles: [tools], command: echo tool}
volumes: {data: }
secrets: {tok: {file: token.txt}}
configs: {conf: {content: "port=${PORT}\n"}}
X
echo "== up"
O=$($C up -d 2>&1); eq "exit code" 0 $?; has "started" "Container shop-web-1" "$O"
eq "running services" "app db side web" "$($C ps --services | xargs)"
eq "dependency order" "migrated" "$($C exec -T db cat /data/m)"
until_ok 5 curl -sf -m 1 http://127.0.0.1:18200; eq "published port" "hello-site" "$(curl -s -m 2 http://127.0.0.1:18200)"
eq "service name and alias" "hello-site hello-site" "$($C exec -T app wget -qO- http://web) $($C exec -T app wget -qO- http://www)"
eq "network_mode service" "hello-site" "$($C exec -T side wget -qO- http://127.0.0.1)"
eq "secret and config" "topsecret port=18200" "$($C exec -T web cat /run/secrets/tok) $($C exec -T web cat /etc/conf)"
eq "built image" "v1" "$($C logs --no-log-prefix app)"
has "log prefix" "shop-app-1 " "$($C logs app)"
eq "docker's labels" "shop web 1" "$($K inspect -f '{{index .Config.Labels "com.docker.compose.project"}} {{index .Config.Labels "com.docker.compose.service"}} {{index .Config.Labels "com.docker.compose.container-number"}}' shop-web-1)"
eq "memory limit" "67108864" "$($K inspect -f '{{.HostConfig.Memory}}' shop-web-1)"

echo "== reconcile"
A=$($K inspect -f '{{.Id}}' shop-db-1); W=$($K inspect -f '{{.Id}}' shop-web-1)
$C up -d >/dev/null 2>&1; eq "nothing changes twice" "$A $W" "$($K inspect -f '{{.Id}}' shop-db-1) $($K inspect -f '{{.Id}}' shop-web-1)"
sed -i 's/PORT=18200/PORT=18201/' .env; $C up -d >/dev/null 2>&1
eq "only the changed service is recreated" "$A" "$($K inspect -f '{{.Id}}' shop-db-1)"
until_ok 5 curl -sf -m 1 http://127.0.0.1:18201; eq "new port" "hello-site" "$(curl -s -m 2 http://127.0.0.1:18201)"
echo v2 > app/msg; $C up -d --build app >/dev/null 2>&1; until_ok 5 sh -c "$C logs --no-log-prefix app | grep -q v2"; eq "rebuild" "v2" "$($C logs --no-log-prefix app)"
$C up -d --scale db=3 db >/dev/null 2>&1; eq "scale up" 3 "$($C ps -q db | wc -l)"
$C up -d --scale db=1 db >/dev/null 2>&1; eq "scale down" 1 "$($C ps -q db | wc -l)"
MODE=test $C config --format json | jq -r .services.db.environment.MODE | grep -qx test; eq "config with environment" 0 $?
eq "run one-off" "hi" "$($C run --rm -T db echo hi 2>/dev/null)"
eq "profile" "tool" "$($C --profile tools run --rm -T tool 2>/dev/null)"
eq "real docker compose agrees" "app db side web" "$(command -v docker >/dev/null && docker compose config --services 2>/dev/null | sort | xargs | sed 's/init //')"
$C restart -t 0 web >/dev/null 2>&1; until_ok 5 curl -sf -m 1 http://127.0.0.1:18201; eq "restart" "hello-site" "$(curl -s -m 2 http://127.0.0.1:18201)"
$C stop -t 0 >/dev/null 2>&1; eq "stop" "" "$($C ps -q)"; $C start >/dev/null 2>&1; eq "start" "app db side web" "$($C ps --services | xargs)"

echo "== watch"
cat > w.yaml <<'X'
services:
  s: {image: alpine, command: sleep 1000, develop: {watch: [{action: sync, path: ./site, target: /srv}]}}
X
$C -p wat -f w.yaml watch > w.log 2>&1 & WP=$!; until_ok 8 grep -q Watch w.log; sleep 0.5; echo changed > site/new.html
until_ok 8 $C -p wat -f w.yaml exec -T s test -f /srv/new.html; eq "file synced" "changed" "$($C -p wat -f w.yaml exec -T s cat /srv/new.html)"
kill $WP 2>/dev/null; wait $WP 2>/dev/null; $C -p wat -f w.yaml down -t 0 >/dev/null 2>&1

echo "== foreground and failure"
printf 'services:\n  a: {image: alpine, command: sh -c "echo one; exit 3"}\n' > f.yaml
O=$($C -p fg -f f.yaml up --abort-on-container-exit --exit-code-from a 2>&1); eq "exit code of the service" 3 $?; has "output" "one" "$O"; $C -p fg -f f.yaml down >/dev/null 2>&1
printf 'services:\n  a: {image: alpine, command: sleep 100, healthcheck: {test: "false", interval: 100ms, retries: 1}}\n  b: {image: alpine, depends_on: {a: {condition: service_healthy}}}\n' > h.yaml
O=$($C -p un -f h.yaml up -d 2>&1); eq "unhealthy dependency fails" 1 $?; has "and is explained" "is unhealthy" "$O"; $C -p un -f h.yaml down -t 0 >/dev/null 2>&1

echo "== down"
$C down -t 0 >/dev/null 2>&1; eq "containers gone" "" "$($K ps -aq)"
$K network inspect shop_default >/dev/null 2>&1; eq "network gone" 1 $?
$K volume inspect shop_data >/dev/null 2>&1; eq "volumes are kept" 0 $?
$C down -v >/dev/null 2>&1; $K volume inspect shop_data >/dev/null 2>&1; eq "unless asked" 1 $?
[ ! -e "$KANGURO_ROOT/compose/shop" ]; eq "inline configs cleaned" 0 $?
cd /; rm -rf "$D"
finish
