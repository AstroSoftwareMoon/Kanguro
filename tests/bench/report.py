#!/usr/bin/env python3
"""docs/bench.json -> docs/BENCHMARKS.md and the table in README.md. No number is typed by hand."""
import json, os, re
R = os.path.join(os.path.dirname(os.path.abspath(__file__)), "../.."); b = json.load(open(f"{R}/docs/bench.json")); r, m, v = b["results"], b["machine"], b["versions"]
def val(t, e):
    x = r.get(t, {}).get(e)
    if x is None: return None
    return x.get("median_ms", x.get("mib", x.get("mib_per_container", x.get("seconds"))))
def cell(t, e, unit):
    x = val(t, e)
    if x is None: return "–"
    s = r[t][e]; s = f"{x:.0f}" if x >= 10 else f"{x:.1f}" if unit != "s" else f"{x:.2f}"
    best = min(y for y in (val(t, o) for o in r[t]) if y is not None)
    bad = r[t][e].get("failed")
    return (f"**{s} {unit}**" if x == best else f"{s} {unit}") + (f" ({bad} failed)" if bad else "")
ROWS = [("start", "ms", "`start` of a container that exists"), ("run", "ms", "`run --rm alpine true`: create, start, wait, remove"), ("run_no_net", "ms", "The same with `--network none`"), ("exec", "ms", "`exec` in a running container"), ("start_20", "s", "20 containers started at once"),
    ("pull", "ms", "Pull `python:3.12-slim` from a registry on the same machine"), ("build", "ms", "Build, three stages, two of them parallel, no cache"), ("build_cached", "ms", "The same build, all cached"), ("supervisors", "MB", "Memory per running container (supervisor)"), ("idle_memory", "MB", "Memory of the service, no containers")]
E = ["kanguro", "docker", "podman"]
table = "| | Kanguro | Docker | Podman |\n|---|--:|--:|--:|\n" + "\n".join(f"| {n} | " + " | ".join(cell(t, e, u) if not (t == "idle_memory" and e == "podman") else "no service" for e in E) + " |" for t, u, n in ROWS if t in r)
rt = "| | Kanguro (libcontainer) | crun | runc |\n|---|--:|--:|--:|\n| create + start | " + " | ".join(cell("runtime", e, "ms") for e in ("kanguro", "crun", "runc")) + " |"
names = {"docker": "Docker", "podman": "Podman"}
lost = [f"{n.split(':')[0].replace('`', '')}: {names[e]} {cell(t, e, u).replace('*', '')}, Kanguro {cell(t, 'kanguro', u).replace('*', '')}" for t, u, n in ROWS if t in r for e in names
    if val(t, e) is not None and val(t, e) < val(t, "kanguro") * 0.95 and not (t == "idle_memory" and e == "podman")]
lost.append("Memory of the service: Podman has no service at all")
runs = r["run"]["kanguro"]["runs"]
goals = [("Warm start under 100 ms", val("start", "kanguro") < 100, f"{val('start', 'kanguro'):.0f} ms to start one that exists. Creating it, starting it, waiting for it and removing it (`run --rm`) takes {val('run', 'kanguro'):.0f} ms"), ("Idle service under 30 MB", val("idle_memory", "kanguro") < 30, f"{val('idle_memory', 'kanguro'):.1f} MB"), ("Binary under 20 MB", val("binary", "kanguro") < 20, f"{val('binary', 'kanguro'):.1f} MB")]
open(f"{R}/docs/BENCHMARKS.md", "w").write(f"""# Benchmarks

Written by `tests/bench/report.py` from [`bench.json`](bench.json), which `tests/bench/run.py` measured on {m['date']}.
The best of each row is in bold.

{table}

### The runtime alone
Same bundle, same machine, no seccomp profile. crun is missing where the machine mixes both versions of cgroups: it refuses to
run there. runc joins two more cgroup hierarchies than Kanguro on such a machine, which explains part of the difference.

{rt}

### Goals of the project
""" + "\n".join(f"- {'✅' if ok else '❌'} {n}: {d}" for n, ok, d in goals) + f"""

## Where Kanguro loses
{chr(10).join('- ' + x for x in lost)}

## Machine and versions
- {m['cpu']}, {m['memory_gib']} GiB of memory. **A cloud virtual machine**: compare columns, not absolute numbers.
- {m['system']}, kernel {m['kernel']}, cgroups {m['cgroups']}, {m['filesystem']}
{chr(10).join(f'- {k}: {x}' for k, x in v.items())}

## Method
- Medians of {runs} runs ({r['pull']['kanguro']['runs']} for pulls, {r['build']['kanguro']['runs']} for builds). Minimum and maximum are in the JSON.
- All engines pull the same images from the same local registry, so the speed of the internet does not count.
- Docker builds with BuildKit, its default. Podman runs as root, and with runc where crun refuses to run.
- Memory is PSS: shared pages are divided between the processes that share them. Docker's counts `dockerd` and `containerd`,
  and both services were measured a few seconds after starting (`run.py --docker-idle` after restarting Docker). After running these benchmarks
  Docker used {r['idle_memory']['docker'].get('after_the_benchmarks_mib', '?')} MB; Kanguro's commands do not go through its service, so it stays as it was.
- One machine on one day, with cgroup v1. Network throughput was not measured.

## Repeat it
```bash
cargo build --release
sudo DOCKER_HOST=unix:///var/run/docker.sock python3 tests/bench/run.py > docs/bench.json
python3 tests/bench/report.py
```
""")
s = open(f"{R}/README.md").read()
short = "| Same machine, same images | Kanguro | Docker | Podman |\n|---|--:|--:|--:|\n" + "\n".join(f"| {n} | " + " | ".join(cell(t, e, u) if not (t == "idle_memory" and e == "podman") else "no service" for e in E) + " |" for t, u, n in [("run", "ms", "Run a container and remove it"), ("exec", "ms", "`exec` in a running one"), ("pull", "ms", "Pull `python:3.12-slim`, local registry"), ("build", "ms", "Build with three stages, no cache"), ("idle_memory", "MB", "Memory of the service at rest")])
s = re.sub(r"<!-- bench -->.*<!-- /bench -->", lambda _: f"<!-- bench -->\n{short}\n\nMedians on one virtual machine. Method, versions and the rest, including what Kanguro loses: [docs/BENCHMARKS.md](docs/BENCHMARKS.md).\n<!-- /bench -->", s, flags=re.S)
open(f"{R}/README.md", "w").write(s); print(table)
