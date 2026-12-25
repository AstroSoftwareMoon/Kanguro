#!/usr/bin/env bash
# OCI runtime conformance with opencontainers/runtime-tools, next to another runtime
# on the same machine: many tests depend on the host (cgroup v1 files, for example).
#   runtime.sh <runtime-tools checkout, built with `make runtimetest validation-executables`> [runc]
# Needs root. Prints "<kanguro> <other> <test>" for every test.
set -u
TOOLS=$(realpath "$1"); OTHER=${2:-runc}; K=${KANGURO_BIN:-$(cd "$(dirname "$0")/../.." && pwd)/target/release/kanguro}
T=$(mktemp -d); trap 'rm -rf "$T"' EXIT
printf '#!/bin/sh\nexec %s oci "$@"\n' "$K" > "$T/kanguro"; chmod +x "$T/kanguro"
one() {
  cd "$TOOLS" || exit 1
  for t in validation/*/*.t; do
    o=$(RUNTIME=$1 timeout 20 "$t" 2>&1); rc=$?
    ok=$(grep -c '^ok' <<<"$o"); bad=$(grep -c '^not ok' <<<"$o"); skip=$(grep -ci '# skip' <<<"$o")
    if [ $rc = 124 ]; then r=TIMEOUT; elif [ "$bad" -gt 0 ] || [ $rc != 0 ]; then r=FAIL; elif [ "$ok" = 0 ] || [ "$skip" -ge "$ok" ]; then r=SKIP; else r=PASS; fi
    printf '%-7s %s\n' "$r" "$(basename "$t" .t)"
  done | sort -k2 >"$2"
}
one "$T/kanguro" "$T/a" & one "$(command -v "$OTHER")" "$T/b" & wait
paste -d' ' <(cut -c1-7 "$T/a") "$T/b"
for f in a b; do echo "$([ $f = a ] && echo kanguro || echo "$OTHER"): $(cut -c1-7 "$T/$f" | sort | uniq -c | tr -s ' \n' ' ')"; done
