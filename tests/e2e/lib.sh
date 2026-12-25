# Shared helpers for the end-to-end suites. Every suite uses its own data and
# runtime directories, so it never touches a real installation.
set -u
K=${KANGURO_BIN:-$(cd "$(dirname "${BASH_SOURCE[0]}")/../.." && pwd)/target/debug/kanguro}
ALPINE=${ALPINE:-alpine}
SUITE=$(basename "$0" .sh)
if [ -z "${KANGURO_ROOT:-}" ]; then
  export KANGURO_ROOT=${TMPDIR:-/tmp}/kanguro-e2e-$SUITE KANGURO_RUN=/run/kanguro-e2e-$SUITE
fi
export NO_COLOR=1 KANGURO_LANG=en
pass=0; fail=0
ok() { pass=$((pass + 1)); echo "  ok   $1"; }
ko() { fail=$((fail + 1)); echo "  FAIL $1"; [ -n "${2:-}" ] && printf '       %s\n' "$2"; }
# eq <name> <expected> <actual>
eq() { if [ "$2" = "$3" ]; then ok "$1"; else ko "$1" "expected [$2] got [$3]"; fi; }
# has <name> <needle> <haystack>
has() { case "$3" in *"$2"*) ok "$1" ;; *) ko "$1" "missing [$2] in [$(printf %s "$3" | head -c 400)]" ;; esac; }
hasnt() { case "$3" in *"$2"*) ko "$1" "unexpected [$2]" ;; *) ok "$1" ;; esac; }
# until_ok <seconds> cmd...
until_ok() { local n=$(($1 * 10)); shift; while [ $n -gt 0 ]; do "$@" >/dev/null 2>&1 && return 0; sleep 0.1; n=$((n - 1)); done; return 1; }
# Supervisors that panicked, noted before their containers disappear.
panics() { grep -l "panicked at" "$KANGURO_ROOT"/containers/*/shim.log 2>/dev/null | wc -l; }
PANICS=0
purge() { PANICS=$((PANICS + $(panics))); $K ps -aq 2>/dev/null | xargs -r "$K" rm -fv >/dev/null 2>&1; }
finish() {
  purge; eq "no supervisor panicked" 0 "$PANICS"
  # Nothing may be left behind: processes, mounts, namespaces, cgroups.
  sleep 0.3
  eq "no supervisor left" "" "$(pgrep -f "__shim" | while read -r p; do tr '\0' '\n' <"/proc/$p/environ" 2>/dev/null | grep -qx "KANGURO_RUN=$KANGURO_RUN" && echo "$p"; done)"
  eq "no mount left" "0" "$(grep -c "$KANGURO_ROOT\|$KANGURO_RUN" /proc/self/mountinfo)"
  eq "no cgroup left" "" "$(find /sys/fs/cgroup -maxdepth 3 -type d -path '*kanguro/*' ! -name _shims 2>/dev/null | head -3)"
  eq "no veth left" "0" "$(ip -br link | grep -c '^veth.*kanguro0')"
  echo "$SUITE: $pass passed, $fail failed"
  [ $fail -eq 0 ]
}
