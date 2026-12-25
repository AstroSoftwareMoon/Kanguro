#!/usr/bin/env python3
"""Reproducible benchmarks: Kanguro next to Docker, Podman, crun and runc.

  sudo DOCKER_HOST=unix:///... tests/bench/run.py [--runs 20] > docs/bench.json

Run it on an otherwise idle machine. Engines that are not installed are skipped. The same
images are used for all of them, from a registry on this machine, so the network of the
day does not count. Prints JSON; tests/bench/report.py turns it into docs/BENCHMARKS.md.
"""
import argparse, json, os, platform, shutil, statistics, subprocess, sys, tempfile, time

HERE = os.path.dirname(os.path.abspath(__file__))
p = argparse.ArgumentParser(); p.add_argument("--runs", type=int, default=20); p.add_argument("--only", default=""); p.add_argument("--docker-idle", action="store_true", help="only print the memory of a Docker that was just restarted"); a = p.parse_args()
K = os.environ.get("KANGURO_BIN", os.path.join(HERE, "../../target/release/kanguro"))
os.environ["KANGURO_ROOT"] = os.environ.get("BENCH_ROOT", "/var/tmp/kanguro-bench"); os.environ["KANGURO_RUN"] = "/run/kanguro-bench"
os.environ["KANGURO_INSECURE_REGISTRIES"] = "127.0.0.1:15001"
REG = "127.0.0.1:15001"; T = tempfile.mkdtemp(prefix="bench-", dir="/var/tmp")
log = lambda *x: print(*x, file=sys.stderr, flush=True)
def sh(c, check=True, **k):
    r = subprocess.run(c, shell=isinstance(c, str), text=True, capture_output=True, **k)
    if check and r.returncode: raise RuntimeError(f"{c}: {r.stdout}{r.stderr}")
    return r.stdout.strip()
def timed(c, n=None, before=None):
    v = []
    for _ in range(n or a.runs):
        if before: before()
        t = time.perf_counter(); sh(c); v.append((time.perf_counter() - t) * 1000)
    return {"median_ms": round(statistics.median(v), 1), "min_ms": round(min(v), 1), "max_ms": round(max(v), 1), "runs": len(v)}
def pss(pids):
    n = 0
    for p in pids:
        try: n += sum(int(l.split()[1]) for l in open(f"/proc/{p}/smaps_rollup") if l.startswith("Pss:"))
        except OSError: pass
    return round(n / 1024, 1)
if a.docker_idle: print(json.dumps({"mib": pss(sh(["pgrep", "-x", "dockerd|containerd"]).split())})); sys.exit()
def pids(pat): return [x for x in sh(["pgrep", "-f", pat], check=False).split() if int(x) != os.getpid()]

engines = {"kanguro": [K], "docker": ["docker"], "podman": ["podman"]}
# crun, Podman's default, refuses hosts that mix both versions of cgroups.
if not os.path.exists("/sys/fs/cgroup/cgroup.controllers") and shutil.which("runc"): engines["podman"] = ["podman", "--runtime", "runc"]
usable = {}
for n, c in engines.items():
    if a.only and n not in a.only.split(","): continue
    if shutil.which(c[0]) and subprocess.run(c + ["version"], capture_output=True).returncode == 0: usable[n] = c
log("engines:", list(usable))
out = {"machine": {}, "versions": {}, "results": {}}
cpu = next((l.split(":")[1].strip() for l in open("/proc/cpuinfo") if l.startswith("model name")), platform.machine())
out["machine"] = {"cpu": f"{cpu}, {os.cpu_count()} threads", "memory_gib": round(os.sysconf("SC_PAGE_SIZE") * os.sysconf("SC_PHYS_PAGES") / 2**30, 1), "kernel": platform.release(),
    "system": next((l.split('"')[1] for l in open("/etc/os-release") if l.startswith("PRETTY_NAME")), ""), "cgroups": "v2" if os.path.exists("/sys/fs/cgroup/cgroup.controllers") else "v1/hybrid", "filesystem": sh(["findmnt", "-no", "FSTYPE", "-T", "/var/tmp"]), "date": time.strftime("%Y-%m-%d")}
out["versions"] = {"kanguro": sh([K, "--version"]), **({"docker": sh(["docker", "version", "-f", "{{.Server.Version}}"])} if "docker" in usable else {}), **({"podman": sh(["podman", "--version"]) + (" with runc" if len(engines["podman"]) > 1 else "")} if "podman" in usable else {}),
    **{r: sh([r, "--version"]).splitlines()[0] for r in ("crun", "runc") if shutil.which(r)}}
R = out["results"]
def put(test, engine, v): R.setdefault(test, {})[engine] = v; log(f"{test:<14}{engine:<9}", v)
TLS = {"podman": ["--tls-verify=false"]}

# A registry of this machine, with a small image and a real one.
sh([K, "rm", "-f", "bench-reg"], check=False); sh([K, "run", "-d", "--name", "bench-reg", "-p", f"{REG}:5000", "registry:2"]); time.sleep(2)
for i in ("alpine", "python:3.12-slim"):
    sh([K, "pull", "-q", i]); sh([K, "tag", i, f"{REG}/{i}"]); sh([K, "push", "-q", f"{REG}/{i}"])
SMALL, BIG = f"{REG}/alpine", f"{REG}/python:3.12-slim"

for n, c in usable.items():
    # Nothing may keep the layers alive: neither another image nor the build cache.
    def drop():
        for i in ("bench-b", "python:3.12-slim", BIG): sh(c + ["rmi", "-f", i], check=False)
        sh(c + ["image", "prune", "-f"]); sh(c + (["builder", "prune", "-af"] if n != "podman" else ["system", "prune", "-f"]), check=False)
        assert subprocess.run(c + ["image", "inspect", BIG], capture_output=True).returncode, "still there"
    sh(c + ["pull", "-q"] + TLS.get(n, []) + [SMALL]); drop()
    put("pull", n, timed(c + ["pull", "-q"] + TLS.get(n, []) + [BIG], max(3, a.runs // 4), drop))
    sh(c + ["run", "--rm", SMALL, "true"])
    put("run", n, timed(c + ["run", "--rm", SMALL, "true"]))
    sh(c + ["rm", "-f", "bench-s"], check=False); sh(c + ["create", "--name", "bench-s", SMALL, "sleep", "1000"])
    put("start", n, timed(c + ["start", "bench-s"], before=lambda: sh(c + ["stop", "-t", "0", "bench-s"]))); sh(c + ["rm", "-f", "bench-s"])
    put("run_no_net", n, timed(c + ["run", "--rm", "--network", "none", SMALL, "true"]))
    sh(c + ["rm", "-f", "bench-x"], check=False); sh(c + ["run", "-d", "--name", "bench-x", SMALL, "sleep", "1000"])
    put("exec", n, timed(c + ["exec", "bench-x", "true"]))
    sh(c + ["rm", "-f"] + (["-t", "0"] if n == "podman" else []) + ["bench-x"])
    # 20 containers started at once.
    names = [f"bench-{i}" for i in range(20)]
    t = time.perf_counter(); ps = [subprocess.Popen(c + ["run", "-d", "--name", x, SMALL, "sleep", "1000"], stdout=subprocess.DEVNULL, stderr=subprocess.PIPE) for x in names]
    bad = sum(q.wait() != 0 for q in ps); put("start_20", n, {"seconds": round(time.perf_counter() - t, 2), "failed": bad})
    time.sleep(2)
    per = {"kanguro": lambda: pids("__shim"), "docker": lambda: pids("containerd-shim-runc-v2"), "podman": lambda: pids("conmon .*--api-version")}[n]()
    put("supervisors", n, {"mib_per_container": round(pss(per) / 20, 2)})
    sh(c + ["rm", "-f"] + (["-t", "0"] if n == "podman" else []) + names)
    d = f"{T}/{n}"; os.makedirs(d); open(d + "/Dockerfile", "w").write(f"FROM {BIG} AS a\nRUN python -c 'open(\"/a\",\"w\").write(\"x\"*50000000)'\nFROM {BIG} AS b\nRUN python -c 'open(\"/b\",\"w\").write(\"y\"*50000000)'\nFROM {BIG}\nCOPY --from=a /a /a\nCOPY --from=b /b /b\nRUN python -m compileall -q /usr/local/lib/python3.12/json\n")
    b = c + ["build", "-q", "--no-cache", "-t", "bench-b", d]
    put("build", n, timed(b, max(3, a.runs // 6))); sh(c + ["build", "-q", "-t", "bench-b", d]); put("build_cached", n, timed(c + ["build", "-q", "-t", "bench-b", d], 5))

# Memory of the services, with no containers.
if "kanguro" in usable:
    sh([K, "rm", "-f", "bench-reg"]); q = subprocess.Popen([K, "daemon"], stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL); time.sleep(3)
    sh(["curl", "-sf", "--unix-socket", "/run/kanguro-bench/kanguro.sock", "http://x/containers/json"]); time.sleep(1)
    put("idle_memory", "kanguro", {"mib": pss([q.pid])}); q.terminate(); q.wait()
if "docker" in usable:
    d = [x for x in sh(["pgrep", "-x", "dockerd|containerd"], check=False).split()]; put("idle_memory", "docker", {"mib": pss(d)})
if "podman" in usable: put("idle_memory", "podman", {"mib": 0.0})
put("binary", "kanguro", {"mib": round(os.path.getsize(K) / 2**20, 1)})

# The runtime alone, with the same bundle.
b = f"{T}/bundle"; os.makedirs(b + "/rootfs"); sh(f"{K} pull -q alpine; id=$({K} create alpine) && {K} export $id | tar x -C {b}/rootfs 2>/dev/null; {K} rm $id")
tool = "runc" if shutil.which("runc") else "crun"; sh([tool, "spec"], cwd=b); s = json.load(open(b + "/config.json")); s["process"].update(terminal=False, args=["/bin/busybox", "true"]); s["ociVersion"] = "1.0.2"; s["root"]["readonly"] = True; json.dump(s, open(b + "/config.json", "w"))
for n, c in (("kanguro", [K, "oci"]), ("crun", ["crun"]), ("runc", ["runc"])):
    if n != "kanguro" and not shutil.which(n): continue
    v = []
    for i in range(a.runs):
        x = f"bench-r{i}"; t = time.perf_counter()
        if i == 0 and subprocess.run(c + ["create", "--bundle", b, "bench-try"], stdin=subprocess.DEVNULL, stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL).returncode:
            log(n, "does not run here"); break
        if i == 0: sh(c + ["delete", "--force", "bench-try"], check=False); t = time.perf_counter()
        subprocess.run(c + ["create", "--bundle", b, x], stdin=subprocess.DEVNULL, stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL, check=True)
        subprocess.run(c + ["start", x], check=True, capture_output=True); v.append((time.perf_counter() - t) * 1000)
        for _ in range(200):
            if '"stopped"' in sh(c + ["state", x], check=False).replace(" ", ""): break
            time.sleep(0.005)
        sh(c + ["delete", "--force", x], check=False)
    if v: put("runtime", n, {"median_ms": round(statistics.median(v), 1), "min_ms": round(min(v), 1), "max_ms": round(max(v), 1), "runs": len(v)})
print(json.dumps(out, indent=1)); shutil.rmtree(T, ignore_errors=True)
