# Benchmarks

Written by `tests/bench/report.py` from [`bench.json`](bench.json), which `tests/bench/run.py` measured on 2026-12-25.
The best of each row is in bold.

| | Kanguro | Docker | Podman |
|---|--:|--:|--:|
| `start` of a container that exists | **66 ms** | 152 ms | 190 ms |
| `run --rm alpine true`: create, start, wait, remove | **101 ms** | 309 ms | 528 ms |
| The same with `--network none` | **68 ms** | 219 ms | 304 ms |
| `exec` in a running container | **20 ms** | 99 ms | 182 ms |
| 20 containers started at once | **0.26 s** | 0.97 s | 2.16 s |
| Pull `python:3.12-slim` from a registry on the same machine | **568 ms** | 1316 ms | 1522 ms |
| Build, three stages, two of them parallel, no cache | **895 ms** | 1790 ms | 3949 ms |
| The same build, all cached | **14 ms** | 369 ms | 618 ms |
| Memory per running container (supervisor) | 1.8 MB | 4.5 MB | **0.4 MB** |
| Memory of the service, no containers | 10 MB | 146 MB | no service |

### The runtime alone
Same bundle, same machine, no seccomp profile. crun is missing where the machine mixes both versions of cgroups: it refuses to
run there. runc joins two more cgroup hierarchies than Kanguro on such a machine, which explains part of the difference.

| | Kanguro (libcontainer) | crun | runc |
|---|--:|--:|--:|
| create + start | **12 ms** | – | 42 ms |

### Goals of the project
- ✅ Warm start under 100 ms: 66 ms to start one that exists. Creating it, starting it, waiting for it and removing it (`run --rm`) takes 101 ms
- ✅ Idle service under 30 MB: 10.4 MB
- ✅ Binary under 20 MB: 14.4 MB

## Where Kanguro loses
- Memory per running container (supervisor): Podman 0.4 MB, Kanguro 1.8 MB
- Memory of the service: Podman has no service at all

## Machine and versions
- Intel(R) Xeon(R) Processor @ 2.10GHz, 4 threads, 15.7 GiB of memory. **A cloud virtual machine**: compare columns, not absolute numbers.
- Ubuntu 24.04.5 LTS, kernel 6.18.44-fc-v5705, cgroups v1/hybrid, ext4
- kanguro: kanguro 0.1.0
- docker: 29.10.2
- podman: podman version 4.9.3 with runc
- crun: crun version 1.14.1
- runc: runc version 1.5.3

## Method
- Medians of 20 runs (5 for pulls, 3 for builds). Minimum and maximum are in the JSON.
- All engines pull the same images from the same local registry, so the speed of the internet does not count.
- Docker builds with BuildKit, its default. Podman runs as root, and with runc where crun refuses to run.
- Memory is PSS: shared pages are divided between the processes that share them. Docker's counts `dockerd` and `containerd`,
  and both services were measured a few seconds after starting (`run.py --docker-idle` after restarting Docker). After running these benchmarks
  Docker used 291.5 MB; Kanguro's commands do not go through its service, so it stays as it was.
- One machine on one day, with cgroup v1. Network throughput was not measured.

## Repeat it
```bash
cargo build --release
sudo DOCKER_HOST=unix:///var/run/docker.sock python3 tests/bench/run.py > docs/bench.json
python3 tests/bench/report.py
```
