# Compatibility

What works, what works partly and what does not. ✅ means that somebody ran it: the third column
says how. Tests that anybody can repeat are named; the rest were done by hand and are marked so.

## Clients of Docker's API

| | | How it was checked |
|---|---|---|
| ✅ | Same answers as Docker | `tests/api/compare.py`: 78 requests sent to Kanguro and to Docker 29.10: same status codes, content types, error messages and JSON fields. Swarm, plugins and private fields of the storage are left out on purpose |
| ✅ | `docker` command 29 | By hand: `run`, `exec`, `logs`, `stats`, `cp`, `inspect`, `ps`, interactive input |
| ✅ | `docker compose` v5 | By hand: `up`, `ps`, `logs`, `exec`, `down -v` |
| ✅ | Testcontainers (Node.js) | By hand: networks, aliases, wait strategies, copying files, its cleaner container |
| ✅ | Portainer CE 2.45 | By hand: connecting, listing everything, deploying a stack |
| ✅ | Dev Containers CLI, which VS Code uses | By hand: `up` with an image, `postCreateCommand`, `exec`. The editor itself was not tested |
| ⚠️ | `docker build` with BuildKit, `docker buildx`, `docker compose build` | By hand. Kanguro does not have BuildKit inside, so buildx starts its own BuildKit container and uses it. It works, but the image stays there unless you add `--load`. `DOCKER_BUILDKIT=0` and `kanguro build` need nothing |
| ❌ | Swarm, plugins, `docker trust`, `docker scout` | Not planned |
| ❌ | API over TCP | On purpose. Forward the socket with SSH |

Versions 1.24 to 1.51 of the API are accepted.

## Pterodactyl

Wings was compiled from its current source code and **not modified**.

**With the real Panel 1.15.3** (`tests/ptero/run.py`), in an emulated virtual machine with Ubuntu 24.04. The servers were
created from the Panel **on Docker**, and then the whole machine was moved with `kanguro switch`, the Panel and its
MariaDB included.

| | | |
|---|---|---|
| ✅ | Moving the node | The Panel, its database and 4 servers. In a first attempt Wings took longer than the limit to answer, and everything went back to Docker by itself, as it should |
| ✅ | Vanilla Minecraft 1.21.8, Node.js, Python | Start, stop, console, statistics, and answering on their ports |
| ✅ | Restart, `kill`, limits changed while running, backup, restore, scheduled tasks, reinstallation | From the Panel |
| ✅ | Power cut with servers on | The Panel and the database came back by themselves; Wings started again exactly the servers that were on. Docker started nothing |
| ✅ | Going back to Docker | `kanguro switch rollback --with-data`: the Panel with the data created meanwhile, Wings and the servers, running on Docker again |
| ✅ | Paper 1.21.8 with Geyser and ViaVersion | **Outside Wings**, on a real processor, with Pterodactyl's official Java image and the options Wings uses (read-only root, no new privileges, limits). Java clients over TCP and Bedrock clients over UDP get an answer from the network, from the host and from another container |

**With a minimal Panel** that makes it repeatable (`tests/wings/run.py`, 36 checks): installer containers and their output, attached
console, 20,000 lines at once without stopping the game, restarting Kanguro and Wings with servers on, out of memory
reported as such, crash detection, full disk, backups, reinstallation, SFTP, three servers at once, deletion.

| | |
|---|---|
| ❓ | A Paper server created from the Panel: **not tested** as such. See Paper above |
| ❓ | A Steam egg: **not tested**, its download servers are blocked in the test network |
| ❓ | Transfer between two nodes: **not tested** |
| ⚠️ | 20 servers at once: tested for **12 minutes**, not for 24 hours, with commands to all of them every 5 seconds and a restart every 15. Memory and open files of Kanguro did not grow. It found a real leak (connections of closed statistics streams), which was fixed |

## Moving from Docker

| | | How it was checked |
|---|---|---|
| ✅ | Containers, Compose projects, volumes, networks, fixed addresses, limits, permissions, changes inside containers, and back | `tests/e2e/05_switch.sh`, 56 checks |
| ✅ | Power cut half-way, reboot, continue | `tests/vm/powercut.sh`: the virtual machine is killed during a copy. Each service exists once and all of them answer |
| ✅ | Full disk | Same test: it refuses before stopping anything |
| ✅ | A service that does not work in Kanguro | `05_switch.sh`: goes back to Docker, the others continue |
| ✅ | Both of Docker's image stores | `05_switch.sh` complete with `overlay2` and with containerd's |
| ✅ | Reflinks | Copies are cloned when the file system can. **Tested only on ext4**, which cannot: the code path with Btrfs or XFS was not run |
| ⚠️ | Swarm services, `--rm` containers, volumes of third-party drivers | They stay in Docker, and it says why |

## Media servers

`tests/media/run.py`, 29 checks with real images: set up on Docker, moved, checked, moved back.

| | |
|---|---|
| ✅ | Jellyfin: users, library, favourites and progress, software transcoding, noticing new files, read-only library, discovery on the host network |
| ✅ | aMule: identity, keys, half-finished downloads, TCP and UDP ports, open files limit, web interface kept on loopback |
| ✅ | qBittorrent and Sonarr (LinuxServer): `PUID`, `PGID`, `UMASK`, `TZ`, s6-overlay, hard links |
| ✅ | Containers behind a VPN container: shared network, `/dev/net/tun`, no traffic when it falls |
| ❓ | Hardware transcoding (Intel, AMD, NVIDIA): **not tested**, no graphics card available. CDI files are read and covered by a unit test |
| ❓ | High ID and Kad on the real network: **not tested**, no route to it |
| ❓ | Transmission, Radarr, Prowlarr, Bazarr, Jellyseerr: **not run** |

## Containers

| | | |
|---|---|---|
| ✅ | OCI runtime | Conformance suite of `opencontainers/runtime-tools` on the same machine: Kanguro passes 24 tests and runc 19; 11 are skipped by both. The remaining failures depend on the machine (cgroup v1 mixed with v2) and are the same as runc's, except `delete_only_create_resources`, which only runc passes. `tests/conformance/runtime.sh` |
| ✅ | Limits, changed while running | cgroup v2. On v1 they are set at the start only |
| ✅ | Rootless | By hand on Ubuntu 24.04: networks, names, ports, limits, volumes, builds |
| ✅ | AppArmor, seccomp, known escapes | `tests/e2e/07_security.sh`, 46 checks |
| ✅ | 100 containers at once, killed daemon, killed supervisor, network cut during a pull | `tests/e2e/08_stress.sh` |
| ⚠️ | IPv6 | Implemented; the kernel of the main test machine has none, so only the virtual machines exercised it |
| ❌ | SELinux | Labels are accepted and ignored |
| ❌ | Checkpoint and restore, `--userns` remapping for the root daemon | |

## Images and builds

| | | |
|---|---|---|
| ✅ | Docker Hub and a private registry (`registry:2`) | Pull, push, resuming, corrupt downloads: `tests/e2e/06_extras.sh` |
| ✅ | GHCR | Pulls of Pterodactyl's official images. Pushing to it was not tested |
| ❓ | OCI distribution conformance | The official suite tests registries, and Kanguro is a client: it does not apply |
| ✅ | Dockerfiles | Stages in parallel, `ARG`, heredocs, `COPY --from/--chown/--chmod`, `RUN --mount` (cache, secret, bind, tmpfs), `.dockerignore`, `ONBUILD`, `HEALTHCHECK`, `SHELL`: `tests/e2e/03_build.sh`. Also built: Pterodactyl's own Java image, unmodified |
| ❌ | Multi-platform builds in one command, `RUN --mount=type=ssh`, `# syntax=` frontends, cache import and export | They fail with a message that says so |

## Compose

`tests/e2e/04_compose.sh`, 39 checks: profiles, `.env`, `extends`, `include`, `depends_on` with conditions,
health checks, replicas, secrets, configs, `watch`, `config`. Not supported: `deploy` options of Swarm, `credential_spec`, models and providers.

## Systems

| | | |
|---|---|---|
| ✅ | Ubuntu 24.04, x86-64 | By every suite here, in a virtual machine and on GitHub's runners |
| ✅ | Ubuntu 22.04, x86-64 | Every end-to-end suite, and moving the machine's Docker and back, on GitHub's runners. Containers, networks and security also with its original kernel, 5.15, on the official cloud image (`tests/vm/stock.sh`) |
| ❓ | Debian 12 and 13, Linux Mint 21 and 22 | The release binary starts on Debian's system libraries. **Not tested as a host**. Mint is based on the Ubuntu versions above |
| ✅ | Ubuntu 24.04, ARM64 | All the end-to-end suites, and moving the Docker of the machine and back, on GitHub's runners |
| ⚠️ | Windows | On a real Windows machine in continuous integration, `kanguro.exe` passes its tests with a simulated WSL, and the installer installs it, runs it and removes it. The Linux side was tested in a container. **Nobody has started a container from Windows yet** |
| ❓ | macOS | Experimental. It compiles and its tests pass on a real Mac in continuous integration, with a simulated machine. **Nobody has started a container from macOS yet** |

## Installing

`tests/vm/installer.sh`, in a virtual machine with Docker: an altered download is refused, install through a pipe,
uninstall keeping the data, `.deb` install, upgrade without stopping containers, removal without leftovers, Docker untouched.
The `.rpm` is built and inspected, and was not installed anywhere.
