#!/usr/bin/env bash
# Dockerfile builds: stages, cache, secrets, mounts, ignore files, errors.
. "$(dirname "$0")/lib.sh"
purge; $K builder prune -f >/dev/null; $K pull -q $ALPINE >/dev/null || exit 1
D=$(mktemp -d); cd "$D" || exit 1; b() { $K build -t t1 "$@" 2>&1; }

echo "== basics and cache"
mkdir app; echo one > app/a; echo two > app/b; echo '#!/bin/sh' > run.sh; chmod 755 run.sh; echo junk > x.log
printf '*.log\nnode_modules\n' > .dockerignore
cat > Dockerfile <<'X'
ARG BASE=alpine
FROM ${BASE} AS base
ARG WHO=world
ENV GREETING="hello $WHO" EMPTY=
WORKDIR /srv/app
COPY app/ ./
COPY --chown=1000:50 --chmod=600 run.sh /usr/local/bin/
COPY . /ctx/
RUN echo built > out && ls /ctx
LABEL a.b="c d"
EXPOSE 80 443/udp
VOLUME /data
USER 1000
HEALTHCHECK --interval=5s CMD true
CMD ["sh", "-c", "cat a out; echo $GREETING"]
X
O=$(b --build-arg WHO=kanguro .); has "build" "Built t1:latest" "$O"; hasnt "ignored file" "x.log" "$O"
eq "result" "one built hello kanguro" "$($K run --rm t1 | xargs)"
eq "config" "/srv/app 1000 c d 443/udp,80/tcp" "$($K inspect -f '{{.Config.WorkingDir}} {{.Config.User}} {{index .Config.Labels "a.b"}}' t1) $($K inspect -f '{{json .Config.ExposedPorts}}' t1 | jq -r 'keys|join(",")')"
eq "chown and chmod" "1000:50 600" "$($K run --rm -u 0 t1 stat -c '%u:%g %a' /usr/local/bin/run.sh)"
O=$(b --build-arg WHO=kanguro .); eq "fully cached" 5 "$(echo "$O" | grep -c 'Using cache')"
echo changed > app/a; O=$(b --build-arg WHO=kanguro .); eq "cache stops at the change" 1 "$(echo "$O" | grep -c 'Using cache')"
eq "rebuilt" "changed" "$($K run --rm t1 cat a)"
touch app/a; O=$(b --build-arg WHO=kanguro .); eq "only content matters, not dates" 5 "$(echo "$O" | grep -c 'Using cache')"

echo "== stages"
cat > multi <<'X'
FROM alpine AS one
RUN sleep 2; echo 1 > /r
FROM alpine AS two
RUN sleep 2; echo 2 > /r
FROM alpine AS unused
RUN exit 1
FROM scratch
COPY --from=one /r /one
COPY --from=two /r /two
COPY --from=alpine /etc/alpine-release /rel
X
s=$(date +%s%N); O=$(b --no-cache -f multi .); ms=$(( ($(date +%s%N) - s) / 1000000 )); has "multi-stage" "Built" "$O"
[ $ms -lt "${PAR_MS:-3800}" ]; eq "independent stages run in parallel (${ms} ms)" 0 $?
$K create --name fs t1 x >/dev/null; eq "from scratch" "1 2" "$($K cp fs:/one - | tar xO) $($K cp fs:/two - | tar xO)"
O=$(b -f multi --target one .); has "target" "Built" "$O"

echo "== secrets and mounts"
SEC=$(mktemp); echo s3cr3t-value > "$SEC"; cat > sec <<'X'
FROM alpine
RUN --mount=type=secret,id=tok cat /run/secrets/tok | sha256sum > /sum
RUN --mount=type=cache,target=/c sh -c 'echo x >> /c/f; wc -l < /c/f > /n'
RUN --mount=type=bind,source=app,target=/m cp /m/b /b
RUN --mount=type=tmpfs,target=/t mount | grep -q ' /t type tmpfs'
RUN test ! -e /run/secrets && test ! -e /c && test ! -e /m
X
O=$(b --no-cache -f sec --secret "id=tok,src=$SEC" .); has "secret build" "Built" "$O"
eq "secret was readable" "$(sha256sum < "$SEC" | cut -d' ' -f1)" "$($K run --rm t1 cut -d' ' -f1 /sum)"
$K history --no-trunc t1 | grep -c s3cr3t | grep -qx 0; eq "secret not in history" 0 $?
grep -rl s3cr3t-value "$KANGURO_ROOT" "$KANGURO_RUN" 2>/dev/null | wc -l | grep -qx 0; eq "secret not on disk" 0 $?
b --no-cache -f sec --secret "id=tok,src=$SEC" . >/dev/null; eq "cache mount persists" 2 "$($K run --rm t1 cat /n)"
rm "$SEC"

echo "== heredocs, ADD, onbuild"
tar czf pack.tgz -C app b
cat > here <<'X'
FROM alpine
ENV N=7
RUN <<EOF
set -e
echo "n is $N" > /h
EOF
COPY <<EOF <<"RAW" /etc/conf/
val=$N
EOF
val=$N
RAW
ADD pack.tgz /un/
ONBUILD RUN echo trig > /trig
SHELL ["/bin/ash", "-c"]
RUN echo "$0" > /sh
X
O=$(b -f here .); has "build" "Built" "$O"
eq "heredocs" "n is 7 val=7 val=\$N two" "$($K run --rm t1 cat /h /etc/conf/EOF /etc/conf/RAW /un/b | xargs)"
printf 'FROM t1\n' | $K build -t t2 - >/dev/null 2>&1; eq "onbuild and stdin" "trig" "$($K run --rm t2 cat /trig)"

echo "== mistakes are explained"
e() { printf "$1" > bad; b -f bad .; }
has "failed command" "returned a non-zero code: 3" "$(e 'FROM alpine\nRUN echo why; exit 3')"
has "missing file" "not found" "$(e 'FROM alpine\nCOPY nope /')"
has "ignored file" ".dockerignore" "$(e 'FROM alpine\nCOPY x.log /')"
has "unknown instruction" "line 2: unknown instruction: RUNN" "$(e 'FROM alpine\nRUNN x')"
has "outside the context" "not found" "$(e 'FROM alpine\nCOPY ../../etc/passwd /')"
has "ssh mounts" "not supported" "$(e 'FROM alpine\nRUN --mount=type=ssh true')"
eq "no build container left" "fs" "$($K ps -a --format '{{.Names}}')"
cd /; rm -rf "$D"
finish
